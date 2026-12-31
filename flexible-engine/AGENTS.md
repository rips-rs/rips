# flexible-engine — Universal Life Cycle Engine

Extracted from `actuarial-math` by [ADR-004](../docs/design/adrs/004_flexible_engine_crate.md): the UL month-by-month cycle driver, the reserve recipe framework, the UL TOML file formats, and the assumption resolution that feeds them.

For the full per-feature catalog and historical specs, see [docs/implementation/completed_features.md](../docs/implementation/completed_features.md) and [docs/development/flexible_engine_guide.md](../docs/development/flexible_engine_guide.md).

## The boundary

```
flexible-engine  ──depends on──>  actuarial-math
insurance-core   ──depends on──>  both
rips (bins), demo ──depends on──> both
```

One-way, no cycle, **no facade re-export** — Cargo forbids `actuarial-math` re-exporting a crate that depends on it. If you find yourself wanting `actuarial_math::flexible::X`, the answer is `flexible_engine::X`.

This crate inherits **ADR-002's four invariants unchanged**: database-free, filesystem-light, async-free, parallelism-portable. Rayon is fine; `tokio`, `tokio-postgres`, `deadpool-postgres`, `clickhouse`, and `wgpu` are not allowed as *direct* dependencies (`git2` arrives transitively via `actuarial-math`, which is expected).

### Placement rule

> A type stays in `actuarial-math` if it is **named by non-UL code** and is built only from primitives or other `actuarial-math` types.
> A type belongs here if it encodes **UL product mechanics or the UL TOML file formats**.

If adding something non-UL code will name, place it in `actuarial-math` (`common/`, `scenario/`, etc.) and import it from here.

## Two traps this crate carries

1. **`assumptions` is ambiguous.**
   - `actuarial_math::assumptions::X` (top-level) → `flexible_engine::assumptions::X`
   - `actuarial_math::flexible::assumptions::X` (engine's own) → `flexible_engine::engine_assumptions::X`
   A naive find-and-replace over pre-split names collapses them onto the wrong module.
2. **`insurance-core` dev-dependency is a deliberate cycle.** `tests/lapse_prevention_integration.rs` reads `insurance_core::diagnostics` while `insurance-core` depends on this crate. Never promote it to a `[dependencies]` library entry.

## `assert_matches!`

`flexible-engine/src/lib.rs` carries `#[cfg(test)] #[macro_use] extern crate actuarial_math;` to keep `assert_matches!` in crate-wide test scope. The `#[cfg(test)]` gate is load-bearing so non-test builds stay warning-free under `-D warnings`. Integration tests under `tests/` import `use actuarial_math::assert_matches;` explicitly.

## Module map

`flexible-engine/src/lib.rs` is the re-export hub. Per-module tour: [docs/development/flexible_engine_guide.md](../docs/development/flexible_engine_guide.md).

## Durable domain & engine invariants

- **Negative account value & uncollectable charges**: `PolicyState` retains true negative AV strictly for the AV roll-forward. Every other consumer (death benefit, charges, expenses, loans, reserves, ledger totals) reads `PolicyState::fund()` (floored at zero). Uncollectable charges share one pot (`max(-AV, 0)`), collected first on subsequent premium (`ApplyPremium`) into `MonthlyPeriod.uncollectable_charges_collected` (account `30417545`). Bucketed funds stay non-negative and record any shortfall in `PolicyState.bucket_deficit`.
- **No-lapse guarantees**: `[enhanced_no_lapse_guarantee]` and `[basic_no_lapse_guarantee]` are distinct (the legacy `[no_lapse_guarantee]` name refuses to load). Enhanced NLG engagement goes through `PolicyState::engage_enhanced_nlg`; every negative-AV termination reads `PolicyState::lapse_protected()`. When solving keep-in-force or lapse-prevention top-ups, solve on the zero-premium/base context and **rebuild** `CycleContext` with the added premium so premium load is applied.
- **Partial withdrawals (Option A)**: under `DeathBenefitOption::LevelA`, partial withdrawals reduce face amount **dollar-for-dollar** (`face_reduction = gross_withdrawal`), not proportionally (`steps.rs`).
- **Projected company expenses**: book expenses strictly through `book_projected_expense` (`engine.rs`) using beginning-of-month `inforce` and `calendar_month` — never inline a duplicate block that could drift a month. Per-basis `company_expense = "include" | "exclude"` is enforced in `to_inner_loop_valuation`.
- **Bundle section consumption**: `assumption_bundle::section_statuses(bundle)` is the single source of truth for both unconsumed-section warnings and the Go audit portal's `CONSUMED`/`SCHEMA-ONLY` chips. Do not add a second list in Go or elsewhere; keep predicates aligned with what `engine.rs` actually branches on.
- **Per-contract vs. pool-level units & awkward fixtures (`inforce < 1.0` test gate)**: Expense, commission, and cash-flow calculators must state explicitly whether each driver is per-contract or pool-level (`* bom.inforce`), and every new or modified calculator/valuation path must be tested on an awkward in-force fixture (`inforce < 1.0`, mixed issue ages, prior withdrawals/utilization) rather than at-issue `inforce = 1.0` fixtures alone. Book maturity before maturity-dependent expenses.
- **Single outer-march & batch wiring path**: Share one canonical `PolicyState` / assumption builder across single-policy, override, and `batch.rs` runs rather than constructing parallel setups. Propagate solve errors (never silently default to `$0` premium), ban silent `.ok()`-in-`filter_map` or `.get(...).unwrap_or(0.0)` rate/basis drops in reserve paths (`engine.rs`, `dispatch.rs`, `batch.rs`, `valuation_assumptions.rs`), and fail loudly on unimplemented non-issue valuation stubs.
- **Forward/backward solver & repricing parity**: Any premium-capping step (e.g., GPT cap) must re-run `reprice_for_premium`, and backward solvers (e.g., lapse-prevention top-ups) must carry parity tests against the forward monthly step kernel (`steps.rs`).

## Named cycles and the kernel (`cycle.rs`, `spec/ul-driver`)

- **Load validation**: `product.cycle_steps` (after dropping no-ops via `is_no_op`) must resolve to `NamedCycle::{Ul, Vul, Gul, DeathFirst}`, with `CycleOptions` (`nlg_after_premium`, `loan_after_interest`, `has_withdrawal`). Unknown step sequences are rejected at load (`product_config`), while hand-built test products bypass load validation.
- **Step kernel**: `steps.rs` implements each step once and `execute_step` dispatches to it. `ApplyLapse` and `ApplyMortality` share `actuarial_math::policy_month::conventions::decrement`.
- **Historical context (Policy-Month Driver)**: UL previously ran through `actuarial_math::policy_month::ContractFamily` (S-1 to S-4) but was moved back to its dedicated loop by Amendment A (D-15) due to +4.4% stress overhead and awkward flag-passing through driver stages. Avoid reintroducing per-month stepper flags into `ContractFamily` unless a genuinely different design eliminates that overhead.

## The march (`march.rs`, `spec/ul-march`)

The **march** steps one policy month by month in fixed order (termination → premium → cycle context → steps → projected expense → maturity → collector). Before month 1, `maturity_past_mortality_table` / run checks fail fast if the horizon exceeds the mortality table (`Err` / validation error), so test fixtures must cover the maturity horizon too.

- All four valuation paths and all five outer-march loops (`project_ul*`) run on `march()`. Add a new path via a `March` configuration and collector — not by duplicating the loop.
- `valuation_loops_are_pinned` and `outer_march_loops_are_pinned` (`PIN_PARTS=1`, `at_12_digits` cross-platform tolerance) fingerprint path outputs. Any change that shifts them changes reserves: investigate, record the rationale in `training-data/decisions/<id>.json`, and re-pin deliberately — never silently re-pin to match a code change.
- **`MonthlyPeriod` layout & hot-path cost**: `MonthlyPeriod` size is pinned by compile/unit assertions (`output.rs`, `ul_loan_tests.rs`) — rely on those assertions rather than repeating volatile byte counts in prose docs. Sparse product-specific data belongs in boxed detail structs (`par_wl`, `policy_loan`, `cg_detail`, `snapshot`) rather than inline top-level fields. Collectors borrow `&MonthlyPeriod` (`month`) and move only when `keeps()` is true. `march()` stays `#[inline(always)]` so compile-time `March` flags eliminate unused branches.

## Performance & regression gates

- **Rare-branch hints**: hot-path loops use `std::hint::cold_path()` on `should_trace`/`record_trace` and per-month termination `break`s. Hint only the rare arm, never the common continue-the-march arm.
- **Trace emitter call-site guards**: `execute_step` wraps `self.trace_*(…)` calls in `if self.trace.is_some()` to avoid argument setup overhead on untraced inner-loop runs. Guard any new trace emitter calls at the call site too.
- **When to run the A/B regression benchmarks**: when changing hot-path logic, cycle-context packing, trace gating, `MonthlyPeriod` layout, or module splits affecting `engine.rs`, `engine_trace.rs`, `march.rs`, or `steps.rs`, run and compare against the parent commit:
  - `demo/src/bin/ul_banded_benchmark.rs` — 10K contracts × 600 months, best-of-5, sequential + parallel (expected delta within ±3% noise).
  - `demo/src/bin/policy_id_clone_bench.rs` — trace short-circuit / `String::clone` overhead check.
  - `demo/src/bin/inner_loop_pv_bench.rs` — 500 policies × 600 months `project_inner_loop` speed + numerical reserve parity.
  - `benches/derived_blend_performance.rs` — when touching `derived.rs` (`GoesBlend::eval`).
