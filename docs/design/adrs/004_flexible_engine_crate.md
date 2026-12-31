# ADR-004: Extracting `flexible-engine` from `actuarial-math`

**Status:** Accepted (implemented by `spec/separate-flexible-crate`, Tasks 0–13)
**Date:** 2026-09-04
**Supersedes:** none
**Related:** ADR-002 (the actuarial-math / insurance-core boundary — this ADR
subdivides its left-hand side), ADR-001 (Reserve Recipe Framework — the
dispatcher and solver primitives named there now live in this crate)

## Context

ADR-002 drew one line: pure calculation on one side, infrastructure on the
other. It held. The problem this ADR addresses is not purity but **proportion**.

At `1f3a4a1`, `actuarial-math` was 89,119 nonempty lines, and 52,133 of them —
**58%** — were `src/flexible/`, the Universal Life cycle engine. The
examiner-facing story for a term or whole-life reader was "open the math crate,"
and that crate was dominated by a UL driver they never need to read. ADR-002's
Reason 3 (regulatory audit traceability) argues that a clean boundary makes the
audit story easier; a single crate where the majority of the code is one
product's driver works against that argument even while honoring its letter.

`flexible/` did not violate any ADR-002 invariant. It is database-free,
async-free, filesystem-light and parallelism-portable. This is a split on the
**size and signal** axis, inside the pure layer.

## Decision

`src/flexible/` becomes the `flexible-engine` crate. The dependency is one-way:

```
flexible-engine   ──depends on──>  actuarial-math
insurance-core    ──depends on──>  both
rips (bins), demo ──depends on──>  both
```

Result: `actuarial-math` 35,678 nonempty lines, `flexible-engine` 54,252.

`flexible-engine` inherits ADR-002's four invariants verbatim — database-free,
filesystem-light, async-free, parallelism-portable. Nothing about the purity
line moves; it now has two crates on its pure side instead of one.

### The placement rule

Every decision followed one test:

> A type stays in `actuarial-math` if it is **named by non-UL code** and is built
> only from primitives or other `actuarial-math` types.
> A type goes to `flexible-engine` if it encodes **UL product mechanics or the UL
> TOML file formats**.

### No facade re-export

`actuarial-math` does **not** re-export `flexible-engine` to keep
`actuarial_math::flexible::X` resolving. This is not a style preference: Cargo
forbids it. A crate cannot re-export a crate that depends on it, so the arrows
had to be inverted *before* anything moved — 42 reverse-import lines across 13
files, eliminated in Phase 1 while the code was still in one crate. Every
downstream call site was then rewritten (`actuarial_math::flexible::X` →
`flexible_engine::X`), ~50 files, in one commit.

The absence of a shim is what makes the boundary real. A facade would have let
the next reverse import compile.

## Why `assumptions/` moved with the engine

This is the non-obvious call, and the earlier plan
(`2026-09-01-separate-flexible-crate-plan.md`) got it backwards. That plan kept
`actuarial-math::assumptions` and pushed only the `to_flexible_assumptions`
bridge down to the engine.

That cannot work. Five of the eight files in `assumptions/` name UL types,
including a **public field**:

```rust
// actuarial-math/src/assumptions/resolved.rs:62, pre-split
pub struct AssembledAssumptions {
    pub discount_derive: Option<crate::flexible::discount_spec::DiscountDeriveParams>,
```

A public field cannot be hidden behind a bridge. `resolver.rs` is worse: it
reads `BasisAssumptions` and `ValuationAssumptionRegistry` — UL TOML shapes —
and calls `basis.discount.as_derive_params()`. It is a UL bundle resolver
wearing a generic name.

The decisive fact was a single grep:

```
$ grep -rn 'crate::assumptions' actuarial-math/src --include='*.rs' \
    | grep -v '^actuarial-math/src/assumptions/'
(no output)
```

**Nothing in `actuarial-math` outside `assumptions/` used it.** It was a leaf
coupled only to `flexible/`. So the whole 973-line module moved, and seven
reverse-import lines — including the public-field knot — disappeared with it, at
the cost of two downstream files and no type surgery at all.

The general lesson: a module's *name* is not evidence of where it belongs. Ask
who calls it. `assumptions/` sounded like shared vocabulary and was in fact UL
machinery; `manifest.rs` sounded like UL machinery and was in fact shared (see
below).

## What was lifted rather than moved

Three types were named by non-UL code and so moved *up* into `actuarial-math`
rather than out with the engine:

| Type | From | To | Why |
|---|---|---|---|
| `ProjectionBasis` | `flexible/types.rs` | `common/` | `trace/` names it; a valuation-basis label, not UL mechanics |
| `AssetClass` | `flexible/types.rs` | `scenario/` | an economic type; belongs beside CIR/AIRG/equity |
| `VulReturnAssumption` | `flexible/assumptions.rs` | `scenario/` | inverted: `scenario` owns the return model, the engine stores it |

`common/manifest.rs` — the audit trust chain — split along a data/parser line
rather than moving. The record types (`RunManifest`, `ManifestInputs`,
`ResolvedBundleRef`, `BundleSourceTag`) are built entirely from `String`,
`BTreeMap`, `usize`, `u64`, `DateTime`, `NaiveDate`; not one UL type appears in
them. Only the functions that *populate* them by parsing product and assumption
TOML know anything about UL, and only those crossed. The audit record keeps
living in the shared crate; the UL readers travel with the engine and hand back
the same primitive structs.

Two consequences worth recording because they are easy to get wrong:

- **`OuterLoopSource` had to be lifted.** `ResolvedBundleRef` carries
  `outer_loop_source: Option<OuterLoopSource>`. Anything a staying record names
  structurally must stay with it.
- **`ResolvedBundleRef::from_registry` could not simply move.** Inherent impls
  must live in the defining crate, so it became a free function in
  `flexible-engine`. `impl From<AssumptionSource> for BundleSourceTag` *could*
  move — the orphan rule allows `impl From<Local> for Foreign`.

## Consequences

**The product registry had to be fixed first.** `product/mod.rs` is polymorphic
over an engine axis that cuts across the split: `term_life` and `whole_life`
bind `FixedProductEngine`, `universal_life` binds `FlexibleProductEngine`. After
the move `actuarial-math` cannot name `UniversalLifeDefinition`, so
`impl Default for ProductLibrary` — production code, the sole product source for
the `rips` binary — could neither stay nor be deleted. `spec/config-driven-product-registry`
was sequenced first to make `config/product_mappings.toml` the single
declaration of which products exist, with each crate registering only the
kinds whose mechanics it owns. Registration travels with the definition, so
`flexible_engine::register_kinds` covers the UL kind and both composition roots
call both.

**R8 is about the manifest, not the dependency tree.** The requirement was
originally worded "acquires no dependency" on `tokio`, `tokio-postgres`,
`deadpool-postgres`, `clickhouse`, `git2` or `wgpu`. That is unsatisfiable:
`actuarial-math` declares `git2` itself for build provenance, so every crate
depending on it inherits `git2` transitively. The property that actually matters
is that this crate does not *reach for* a database, an async runtime or a GPU of
its own — a statement about its `Cargo.toml`, not its tree. Corrected at Task 8.

**One dev-dependency cycle exists deliberately.** `flexible-engine` takes
`insurance-core` as a **dev-dependency** for the cap-binding diagnostic
assertions in `tests/lapse_prevention_integration.rs`, while `insurance-core`
takes `flexible-engine` as a normal dependency. Cargo permits a cycle that runs
through a dev-dependency. It must never be promoted to a library dependency;
the declaration carries a comment saying so.

**Two modules were renamed to break a collision.** `flexible/assumptions.rs` and
the moved top-level `assumptions/` would both have landed at
`flexible_engine::assumptions`. The engine's own file became
`engine_assumptions.rs`. Anyone rewriting a pre-split path must therefore
distinguish two origins that look identical after a naive substitution:
`actuarial_math::assumptions::X` → `flexible_engine::assumptions::X`, but
`actuarial_math::flexible::assumptions::X` → `flexible_engine::engine_assumptions::X`.

**`assert_matches!` needed its scope restored.** It is the one `#[macro_export]`
macro in `actuarial-math` and was in textual scope crate-wide for the code that
moved. `#[cfg(test)] #[macro_use] extern crate actuarial_math;` in
`flexible-engine/src/lib.rs` reproduces exactly that scope for the 42 call sites,
with no call-site churn.

**Test isolation is preserved and sharpened.** ADR-002's Reason 2 argues the
calculation layer must be testable without infrastructure. Post-split,
`cargo test -p actuarial-math --lib` runs 684 tests and
`cargo test -p flexible-engine --lib` runs 938, both with no database, no
network, no async runtime and no environment configuration. A reader auditing
term or whole-life reserving now has a 35,678-line crate to read instead of an
89,119-line one.

**The audit trust chain is unchanged.** `RunManifest` output is byte-identical
across the refactor. That is gate G7 in `spec/separate-flexible-crate` — the one
gate that catches a real regression rather than a compile error — and it is
checked against a baseline captured before Task 1.

## What this ADR does not do

- It does not split `flexible-engine` further (kernel vs recipes vs TOML).
- It does not move `gpu/` or `git/` out of `actuarial-math`. `flexible/` had
  zero references to either; that is a separate question.
- It does not unify `flexible::AssetClass` with
  `insurance-core::alm::holdings::AssetClass`. They are different types with
  different meanings and zero variant overlap; both stay.
- It does not merge the fixed and flexible engines.
- It changes no behavior. This was a move, not a redesign.

## Cross-references

- Spec: `spec/separate-flexible-crate/{scope,requirements,design,tasks}.md`
- Gate fixtures and baselines: `tests/golden/README-crate-split.md`
- Crate docs: `flexible-engine/AGENTS.md`, `actuarial-math/AGENTS.md`
- ADR-002: the purity invariants this crate inherits unchanged

Documentation predating 2026-09-04 — `CHANGELOG.md`, completed `spec/*`
directories — names pre-split paths (`actuarial-math/src/flexible/…`). Those are
dated records and read as of their date; they were deliberately not rewritten.
