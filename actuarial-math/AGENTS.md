# actuarial-math — Pure Calculation Layer

No database dependencies. Pure actuarial calculation layer.

For the full per-feature catalog (ESG curve construction, GOES-faithful CIR, VM-20 prescribed scenarios, equity regimes, stochastic credit, risk-neutral scaffold, formula catalog) see [docs/implementation/completed_features.md](../docs/implementation/completed_features.md) and [docs/verification/goes_verification_report.md](../docs/verification/goes_verification_report.md).

## Scope after the flexible-engine split (ADR-004)

The Universal Life cycle engine — `flexible/`, `assumptions/`, and `product/universal_life.rs` — lives in **`flexible-engine`**, which depends on `actuarial-math`. The dependency is one-way with no facade re-export: `actuarial-math` must never name a `flexible_engine` type.

Apply the placement rule from [ADR-004](../docs/design/adrs/004_flexible_engine_crate.md):

> A type stays in `actuarial-math` if it is **named by non-UL code** and is built only from primitives or other `actuarial-math` types.
> A type belongs in `flexible-engine` if it encodes **UL product mechanics or the UL TOML file formats**.

ADR-002's four purity invariants (database-free, filesystem-light, async-free, parallelism-portable) bind both crates.

## Policy-month driver rule (ADR-005)

A non-UL product that steps a policy monthly implements `policy_month::ContractFamily` and runs through `policy_month::step_month` rather than writing a bespoke month loop:

- Import `monthly_rate`, `annual_lapse`, `INFORCE_FLOOR`, and `decrement` from `policy_month::conventions` (never copy them).
- Reuse composable components (`policy_month::fund`, `policy_month::dividend`, `policy_month::deposit`) and adaptors (`Loaned<F>` over `Collateral`) rather than duplicating mechanics across families.
- `DeferredAnnuityFamily` (`policy_month/deferred_annuity.rs`, `annuity/deferred.rs`) dispatches on `Crediting` variants (`SeparateAccount`, `Declared`, etc.) without changing the driver.
- UL keeps its own loop in `flexible-engine` and shares the `policy_month::conventions` decrement kernel (#226). Do not add UL-only stage flags back onto `ContractFamily`.
- Reference: [ADR-005](../docs/design/adrs/005_policy_month_driver.md) and `spec/policy-month-driver/`.

## GPU kernel & codegen invariants

- **Single-source IR from day one:** New GPU kernels (and forward-mode AD/dual passes) must emit both WGSL and the host Rust mirror from a single IR (`gpu/kernel_ir.rs`, `gpu/va_kernel_ir.rs`, `gpu/rila_kernel_ir.rs`, `gpu/iul_kernel_ir.rs`) with CI byte-identity drift tests and offline Naga WGSL validation — never hand-maintain parallel WGSL and Rust copies.
- **Registry, exhaustive allow-lists & ALM wiring:** Register every kernel in `gpu::KernelRegistry` with explicit `MechanicId`s. Product GPU eligibility checks (`required_gpu_mechanics`) must exhaustively destructure the product spec and every nested rider/schedule struct without wildcards so newly added fields fail compilation until eligibility is decided. Adding a new `KernelId` is not complete until it is wired end-to-end into `AlmOrchestrator` (`insurance-core/src/alm/`) with allow-list gating, explicit diagnostic fallback, and ALM GPU vs. CPU parity tests.
- **Enforced numeric contracts:** Declare overflow/finiteness contracts on every mechanic and validate them statically in the IR assembler (never unchecked comments or unbacked `"none"` claims). Cross-backend GPU tests must assert explicit tolerances or pinned digests rather than printing diagnostics only.
- **Shared reduction, chunking & awkward-fixture verification:** Factor WGSL workgroup reduction loops (including the trailing `workgroupBarrier()` after reading shared memory before the next loop iteration) and chunk-plan dispatch helpers into shared IR/compute utilities rather than duplicating them per kernel. Size chunk plans by the actual policy struct stride, iterate every planned chunk slice, and test kernels against multi-policy awkward fixtures (`>workgroup_size` policies, mixed issue ages, prior withdrawals, `inforce < 1.0`) and independent ground-truth checks — not solely single-policy at-issue inputs or the kernel's own IR mirror.

## Numeric, Unit & Primitive Invariants

- **Mandatory `is_finite()` checks:** Every float validator must reject non-finite values (`!x.is_finite()`), never relying on range comparisons like `x < 0.0` alone. Never use `partial_cmp().unwrap_or(Ordering::Equal)` or bare `f64::max` on actuarial results (CTE, SERT, reported-reserve folds) — use finite-checked helpers. Clamp adjusted mortality/decrement rates to `[0.0, 1.0]` before converting to monthly rates.
- **Canonical shared primitives:** Date month-addition (`checked_add_months`), yield-curve interpolation (`SpotCurve`), `monthly_rate`/`monthly_decrement`, and discrete NAIC CTE live once in `actuarial-math` and are imported by downstream crates — do not reimplement them in `flexible-engine`, `insurance-core`, or `src/bin/`.
- **Explicit units & sign conventions:** Name or newtype rate/benefit inputs with their unit (`_per_1000` vs. `_rate`, `_annual` vs. `_monthly`, `_per_contract` vs. `_pool`) and document units on public APIs (notably reinsurance YRT rates).
- **No silent defaults or table/CSV/catalog drops:** Reject malformed or non-finite CSV rows, interior improvement-table gaps, and missing separate-account asset classes with `ActuarialError` rather than defaulting to `0.0`. In reserve and math paths, avoid error- or lookup-swallowing forms (`.ok()` inside `filter_map`/`map`, `Result::unwrap_or*`, `let Ok(...) = ... else { continue }`, `.get(...).unwrap_or(0.0)` on rate/reserve tables) unless explicitly justified with an inline comment. Only default missing catalog files on `ErrorKind::NotFound`, and write via unique temp filenames before atomic rename.

## Design Patterns

### Two-Tier Storage
1. **Construction (HashMap-based)**: Flexible for data import, transformations, validation
2. **Production (dense `Vec<f64>` arrays)**: Cache-optimized, parallel-friendly, shared by reference

```rust
// Lookup: offset = (issue_age - min_age) * max_policy_year + (policy_year - 1)
```

### Two-Tier Adjustments & Order
1. **Company adjustments** (pre-computed): Experience studies, credibility, margins
2. **Policy adjustments** (runtime): Substandard ratings, flat extras

`AdjustmentOrder` controls multiplicative/additive ordering universally:
- `MultiplicativeFirst` (default): `(base * mult) + add`
- `AdditiveFirst`: `(base + add) * mult`
- `Sequential`: Apply in exact vector order

### Table Lineage Tracking
Use `actuarial_math::common::lineage::{TableLineage, TableLineageBuilder}` to produce tamper-evident SHA-256 `lineage.fingerprint()` trails for regulatory audits.

### Parallel Processing
Use `actuarial_math::parallel::{ParallelConfig, process_in_batches, process_with_preallocated}`. Relevant env vars:
- `ACTUARIAL_PARALLEL`: `auto | on | off`
- `ACTUARIAL_PARALLEL_THRESHOLD`: minimum items for parallelization
- `RAYON_NUM_THREADS`: thread count (default: `num_cpus - 1`)

### Assumption Attribution (Waterfall Decomposition)
- `run_attribution(&input)` supports `DecompositionStrategy::Cumulative` (default) and `Marginal`.
- **Design gotcha**: The projection engine calls `LapseTable::base_rate()`, which ignores the adjustments vec. Attribution uses `prebake_lapse_adjustments()` to bake subsets into base rates (mirroring `PrecomputedMortalityTable`), and the final waterfall step must match production results.

### Git Source Provenance
`GitSourceManager` resolves `git://<repo>/<path>` against pinned commit SHAs cached under `~/.rips/git-cache/` and records commit SHA / file hash provenance.

### Integration Module (Policy-to-Engine Bridge)
`actuarial_math::integration` (`generate_transactions_from_cash_flows`, `ExtensibleAccountMappings`, `policy_adapter`) adapts `insurance-core` policy structs into engine inputs and balanced double-entry `GeneratedTransaction` records.

### Terminology Standards
- `policy_year`: Years since policy issue (mortality, lapse)
- `duration_months`: Months since disability claim
- `attained_age`: Always used instead of unqualified "age"

## Durable module notes

- **ESG RNG reproducibility**: scenario generators isolate idiosyncratic equity/regime/credit streams with version-stable `rand_chacha::ChaCha12Rng` (`scenario/mod.rs`, `scenario/generator.rs`, `scenario/credit.rs`) so correlated draws and version-to-version paths remain reproducible.
- **Reinsurance module**: supports `Coinsurance` and `YRT` treaties with explicit `CashFlowDirection`, but is not yet wired into the ALM orchestrator (`RunConfig::reject_unsupported` fails loudly if `reinsurance_config` is set; see [docs/planning/deferred_decisions.md](../docs/planning/deferred_decisions.md)).
- **Trace outputs**: legacy CSV/JSONL trace writers have been retired; per-policy period and calculation-trace data persist via ClickHouse tracestore tables ([docs/migrations/audit-source-default-flip.md](../docs/migrations/audit-source-default-flip.md)).
