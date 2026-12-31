# ADR-002: The actuarial-math / insurance-core Crate Boundary

**Status:** Accepted (codifies the implicit boundary that has held since the actuarial-rs migration)
**Date:** 2026-04-25
**Supersedes:** none
**Related:** ADR-001 (Reserve Recipe Framework — VM-20 Bridge), ADR-004 (extracting `flexible-engine` — subdivides this ADR's pure side; the invariants below are inherited unchanged)

## Context

RIPS has two foundational Rust crates:

- **`actuarial-math`** — pure actuarial calculations (mortality, interest, decrements,
  flexible-product engine, scenarios, recipe framework, valuation methods).
- **`insurance-core`** — accounting, transaction processing, ALM orchestrator,
  database connectivity, asset modeling, distributed reserve dispatcher,
  GPU stochastic compute.

> **Amended 2026-09-04 (ADR-004).** There are now three. The flexible-product
> engine, the recipe framework and the valuation methods left `actuarial-math`
> for the `flexible-engine` crate. `flexible-engine` sits on the pure side of
> the boundary this ADR draws and inherits all four invariants below unchanged;
> everything this ADR says about `actuarial-math` applies to it verbatim. Read
> "`actuarial-math`" below as "the pure layer" wherever the distinction between
> the two pure crates does not matter.
>
> **Amended 2026-11-20 (#320 — documented exceptions).** Three pragmatic
> exceptions currently live in `actuarial-math` and are explicitly acknowledged
> here rather than silently contradicting the invariants below:
> - **`wgpu` / `pollster` / `bytemuck`** — behind the opt-in `gpu` feature flag
>   (`actuarial-math/src/gpu/`), so default CPU builds remain hardware-free and
>   zero-GPU-dependency while the shader and its f64/f32 reference mirrors stay
>   co-located for parity testing.
> - **`git2`** — used by `actuarial-math/src/config.rs` for optional `git://`
>   assumption provenance hashing (read-only local repo inspection; no network
>   or database I/O).
> - **`uuid`** — used purely as an in-memory identifier type (`Uuid`) for trace
>   and catalog records, with no database or storage coupling.

The dependency direction is one-way: `insurance-core` depends on `actuarial-math`;
`actuarial-math` has zero workspace dependencies. Today this boundary holds
implicitly — there is no documented rule. The Phase 7 ADR (Reserve Recipe →
VM-20 Bridge) explicitly recommended a "shim" to preserve the boundary when
the recipe dispatcher needs to call into `insurance-core`'s GPU stochastic
infrastructure for VM-20 SR. That decision raised a fair question: **why
does this boundary exist, and what does it enforce?**

This ADR answers that, so future cross-crate decisions can reference a stable
contract instead of re-litigating it.

## Decision

`actuarial-math` is the **pure calculation layer**. It depends only on
external crates (rayon, serde, statrs, etc.) and never on RIPS workspace
crates. `insurance-core` and everything above it (the engine binaries, demos,
benchmarks, the Go server's data-loading subcommand) may freely depend on
`actuarial-math`. The reverse direction is forbidden.

The four invariants this enforces:

1. **`actuarial-math` is database-free.** No `tokio-postgres`, no
   `deadpool-postgres`, no ClickHouse client, no DB-specific types
   (`Uuid`, connection pools, transactions). Calculations take in-memory
   data and return in-memory data.

2. **`actuarial-math` is filesystem-light.** It reads bare CSV/TOML files
   for mortality tables and rate tables (the test data shape) but does
   not own data-source abstractions, snapshot loading, or production
   data routing. `insurance-core` owns those (`contractsource::Source`,
   `holdings::loader`, etc.).

3. **`actuarial-math` is async-free.** No `tokio` runtime, no async
   functions in public APIs. The AGENTS.md guidance ("minimize async usage,
   keep it at application boundaries") is structurally enforced by this
   crate boundary — async lives above the actuarial-math line.

4. **`actuarial-math` is parallelism-portable, not hardware-bound.**
   Rayon (data-parallel CPU) is allowed because it's a portable abstraction.
   GPU compute (wgpu, CUDA), distributed compute (HTTP workers,
   `RemoteDispatcher`), and accelerator-specific code live in
   `insurance-core`. `actuarial-math` may *describe* a computation that
   could run on GPUs or remote workers (via traits or marker types) but
   may not *implement* the GPU/remote dispatch.

## Why this boundary exists

### Reason 1: actuarial code outlives infrastructure code

Mortality tables, reserve formulas, and projection mechanics evolve on
**regulatory time** (years between major refreshes — 2001 CSO → 2017 CSO
took 16 years). Database engines, async runtimes, and orchestration
frameworks evolve on **technology time** (12–24 month upgrade cycles).
A crate boundary that lets the actuarial code never see infrastructure
churn is worth a lot of architectural complexity. When the codebase
moves from `tokio-postgres` to `sqlx`, or from ClickHouse to DuckDB, or
from Rayon to a different parallelism library, the actuarial-math crate
shouldn't have to recompile.

The migration history bears this out: `actuarial-math` was extracted
intact from the prior `actuarial-rs` project. The infrastructure around
it (database, web UI, distributed workers, GPU compute) has been
substantially rewritten multiple times. The actuarial calculations have
not.

### Reason 2: the calculation layer needs to be testable without infrastructure

Today: `cargo test -p actuarial-math --lib` runs 684 tests and
`cargo test -p flexible-engine --lib` runs 938, both with no database, no
network, no async runtime, no environment configuration. (Before ADR-004 split
the two, this read "~924 tests in <1s" for the single crate; the suite has grown
and the count is now split across two crates. The property being claimed — no
infrastructure needed — is unchanged.)
A regression in the engine's COI calculation or the recipe dispatcher's
Alpha/Beta solver fails the test suite immediately. The same level of
testability would be impossible if the calculation code lived in a
crate that pulled in `tokio-postgres` and the various IO surfaces.

The Phase 0–8 work added 129 net new tests across 10 new modules, all
runnable in this isolated environment. Every load-bearing actuarial
invariant (Phase 2's at-issue zero-reserve, Phase 4's deficiency
arithmetic, Phase 8's segmentation single-segment-equals-whole-policy)
is pinned by tests that exercise the math directly without any
infrastructure scaffolding. That property is structural; if calculations
moved into a crate with database deps, it would degrade over time.

### Reason 3: regulatory audit traceability

Examiners reviewing the engine's reserve calculation are concerned with
*the math*, not the orchestration. A clean separation between "this
crate is the regulated calculation" and "this crate is the operational
infrastructure" makes the audit story easier:

- The per-method recipe library (`data/valuation-methods/library.toml`),
  the dispatcher (`flexible-engine/src/dispatch.rs`), the solver primitives
  (`flexible-engine/src/{commutation,valuation_premium,segmentation}.rs`), and the
  audit-shape `ReserveBreakdown` all live in `actuarial-math`.
- "How is this run scheduled? What database holds the inforce? How does
  the GPU dispatch work?" — those questions live in `insurance-core` and
  above. Examiners reviewing reserve methodology never need to read that
  code to verify a reserve.

### Reason 4: independent versioning + reuse potential

Today `actuarial-math` is a workspace member, not a published crate. But
the boundary leaves the door open: should RIPS ever want to publish the
calculation layer (or a subset of it — the recipe framework would be a
reasonable open-source actuarial library), the boundary makes that a
clean extraction. Coupling calculations to RIPS-specific infrastructure
would foreclose the option.

## Why "using one requires using the other" is *almost* true but matters less than it looks

Your observation is fair: in practice, every production use of
`actuarial-math` happens through a binary that also depends on
`insurance-core` (the `rips-engine` binaries, the demos, the
benchmarks). So the user-facing experience is "you get both". Why
preserve a boundary that no end user actually crosses on its own?

Three reasons the boundary is load-bearing even when both crates always
ship together:

1. **Compile-time isolation enforces the invariants above.** If
   `actuarial-math` could `use insurance_core::db::Pool`, the next
   load-bearing actuarial test would inevitably need a Postgres URL to
   pass. Preserving the no-deps property is what *keeps* the test suite
   < 1s and database-free. It's not about whether someone uses one
   without the other; it's about whether someone can accidentally couple
   them.

2. **The boundary catches design drift early.** Whenever the recipe
   framework needs something from `insurance-core` (the GPU dispatcher,
   for example), the question "do we hoist this into `actuarial-math` or
   add a shim?" forces an explicit design decision. Without the
   boundary, the answer would default to "just import it" — and over a
   few years the calculation layer would absorb infrastructure-shaped
   bloat.

3. **The shim pattern works.** When `actuarial-math` describes work that
   `insurance-core` will execute, the calling convention is: a trait
   defined in `actuarial-math` (`ScenarioDispatcher` or similar)
   implemented in `insurance-core` (`GpuScenarioDispatcher` impl). The
   recipe dispatcher takes `&dyn ScenarioDispatcher`. This is the
   pattern Phase 9–14 will use for VM-20 SR's GPU integration. It costs
   one trait definition + one impl per integration point — small price
   for keeping the directions clean.

## Implications for Phase 9–14 (VM-20)

Per the Phase 7 ADR's bridge analysis and the SET conversation that
preceded this ADR:

- **Aggregation slot, scenario binding, NAER, NPR floor, CTE primitive,
  Stochastic Exclusion Ratio Test, reported reserve rule** — all live in
  `actuarial-math` (they're calculations).
- **GPU per-scenario dispatch shim** — trait in `actuarial-math`, impl in
  `insurance-core`. The recipe dispatcher calls
  `&dyn ScenarioDispatcher` without knowing whether the implementation
  is single-threaded CPU, Rayon-parallel CPU, GPU, or distributed remote.
- **Scenario set registry** — lives in `actuarial-math` (it's just
  config + lookup over scenario data, no IO at lookup time).
- **Inforce loading from PostgreSQL** — stays in `insurance-core` (it's
  database IO).

## Practical guidance for cross-crate decisions

Apply this checklist when deciding which crate a new module belongs in:

1. Does it touch a database, network, or async runtime? → `insurance-core`.
2. Does it own a hardware-specific code path (GPU, accelerator)? → `insurance-core`.
3. Is it a calculation that could be tested with only stdlib types and a
   bit of test data? → `actuarial-math`.
4. Is it a trait describing a capability that *could* be implemented with
   infrastructure? → `actuarial-math` (the trait), `insurance-core` (the
   impl).
5. Is it orchestration that calls multiple actuarial calculations? →
   `insurance-core` (orchestration is infrastructure).

The reserve recipe dispatcher is a borderline case under rule 5 — it's
"orchestration" in a loose sense (calls multiple primitives in
sequence). It lives in `actuarial-math` because (a) it doesn't touch
infrastructure; (b) the orchestration is purely sequential and
data-driven; (c) the test suite exercises it without any infrastructure
scaffolding. The Phase 9 GPU shim is the precise boundary case where
"this orchestration needs a hardware-specific subroutine" → trait in
`actuarial-math`, impl in `insurance-core`.

## Status

**Accepted as the codification of the existing boundary.** Phases 9–14
will implement the VM-20 work under the constraints documented here.
Future ADRs may revisit this boundary if the actuarial layer grows in a
direction that makes the no-infrastructure rule untenable, but that
should be a deliberate, documented decision — not the slow accretion of
infrastructure deps inside `actuarial-math`.

## Cross-references

- Crate-level docs: `actuarial-math/AGENTS.md`, `insurance-core/AGENTS.md`
- Workspace overview: `AGENTS.md` → "Workspace Structure" + "Separation of
  Concerns" sections
- ADR-001: VM-20 bridge — the design that motivated documenting this
  boundary explicitly
