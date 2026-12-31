# insurance-core — Data, Accounting, and ALM Layer

Database connections (PostgreSQL, ClickHouse), core types, double-entry accounting, and ALM orchestration.

For per-feature status and detailed schema/pipeline walkthroughs, see [docs/implementation/completed_features.md](../docs/implementation/completed_features.md).

## Key Components

- **Core types**: `TransactionId`, `PolicyId`, `AccountId`
- **`ChartOfAccounts`**: In-memory account registry with O(1) lookup (PostgreSQL-backed or `ChartOfAccounts::from_standard_accounts()`)
- **`TransactionProcessor`**: Sync validation + async atomic posting of double-entry transactions (`debits == credits` enforced)

### AccountingBridge
Unified validate/summarize/post pipeline (`validate_and_summarize()`, `prepare_from_generated()`, `prepare()`, `post_transactions()`).
Before modifying any generator or mapping, read:
- [docs/architecture/chart_of_accounts.md](../docs/architecture/chart_of_accounts.md) — 8-digit `AA-BB-CC-DD` chart and numbering standard
- [docs/architecture/projection_to_ledger.md](../docs/architecture/projection_to_ledger.md) — items, counterparts, suspense (`00110190`), sub-accounts, presentation
- [docs/architecture/statutory_accounting.md](../docs/architecture/statutory_accounting.md) — statutory posting rules & NAIC APPM notes

### ALM Orchestrator (`alm/`)
Six-phase monthly loop:
1. Credited rate determination (5 strategy variants)
2. Step liabilities (UL via `FlexibleProductEngine`; non-UL Term/WL/ISWL/Par WL/VA/FA/RILA via `actuarial_math::policy_month::step_month`)
3. Aggregate cash flows into asset portfolio
4. Month-end mark-to-market valuation
5. Inner-loop reserves (annual/monthly frequency, parallel via Rayon)
6. Record earned rate and emit accounting/trace results

Key abstractions:
- `AssetModel` trait (`SimpleAssetModel`, `BondPortfolioAssetModel` — bonds, MBS, swaps, policy loans)
- `ScenarioRunner` across pre-generated scenarios (CIR, AIRG, DIRSA, procured GOES); `BlockState`/`PolicyStateEntry` are `Clone` for per-scenario reset
- `DerivedReserve` generic formula engine (MaxOf, MinOf, SumOf, FactorOfReserve, PolicyAggregate)
- **Inner-loop dispatch invariants:** Keep stochastic CTE block dispatch all-or-nothing (never sum separate sub-block CTEs; tag `model_tier` accurately per block/basis), match multi-basis local/remote results strictly by `batch_id`, and preserve inputs required by downstream passes (e.g., liability duration/KRD) when blocks are GPU-dispatched. Every `KernelId` registered in `actuarial_math::gpu::KernelRegistry` (`UlStandard`, `VariableAnnuity`, `Rila`, `Iul`, and any future kernel) must be wired into `AlmOrchestrator::compute_block_reserves_impl` as standard procedure — opted in via `ReserveModelTier::SimplifiedKernel` + `reserve_dispatcher`, gated by the product's exhaustive allow-list, emitting a structured `Diagnostic` warning on any fallback to `FullEngine` (zero silent degradation), and covered by end-to-end ALM GPU vs. CPU parity tests.
- **Hot-loop allocation & table-build discipline:** Hoist invariant product-spec construction (`DeferredAnnuitySpec`, shared `Arc<[f64]>` schedules, cohort-key flags) and per-`(product_key, issue_age)` GPU table builds out of per-policy and per-policy-month loops. Gate audit-only allocations (`period.reserves`) behind `is_audit` and accumulate audit periods in Rayon chunk-local buffers rather than locking a shared `Mutex` per policy.
- **Sibling GPU, carry & capability-routed fallback parity:** Every GPU-eligible product family (UL, VA, RILA, IUL) must use hardened per-cell bounds/homogeneity validation (no synthetic Makeham or hardcoded `issue_age` fallbacks), feed `carry_seeds` into `carry_after_firing` on every firing branch (including `FullEngine` early returns), and stage provenance writes until completion checks pass (keyed by subgroup `product_key` when split). Express kernel refusal reasons as an explicit feature/capability enum (not bare strings) and test that the destination fallback (`FullEngine`) actually supports every refused feature.
- **Block-month completeness & awkward-fixture gates:** Enforce at the end of each block-month that every active in-force contract (`inforce > INFORCE_FLOOR`) with a stochastic config has a reserve on every requested basis exactly once (covering both firing and carry-forward months). Test both kernels and `FullEngine` fallbacks on shared awkward fixtures (mixed issue ages, `inforce < 1.0`, prior withdrawals, non-zero utilization, differing stochastic settings) asserting values/parity rather than `.is_finite()` alone, plus a `>workgroup_size`/chunk-boundary test for GPU tiling and barriers.
- **Exhaustive enum handling, finite ledger amounts & no silent defaults:** Match `DiagnosticCategory` and product/basis enums exhaustively (no wildcard `_ =>` allow-lists that silently drop new variants from ClickHouse persistence). Never silently zero or drop `NaN`, `Inf`, or overflowing `Decimal128(4)` amounts in transaction generators or ClickHouse writers, and avoid error- or lookup-swallowing defaults (`.ok()` in `filter_map`/`map`, `Result::unwrap_or*`, `let Ok(...) = ... else { continue }`) in reserve paths unless explicitly justified inline.

### Asset Portfolio (`alm/`)
- `AssetPortfolio`: cash, `BondHolding`, `MbsHolding`, `IrsHolding`, policy loans, `CreditSpreadTable` / `GradedCreditSpreads`, CSV `HoldingsFile` (Schedule D / N-PORT).
- **`ReinvestmentConfig`** (`deny_unknown_fields`; absent section ⇒ byte-identical): covers strategy selection (`default` + per-`product_key` overrides), AG 53 `AssetClassSpec` registry + PHNY review thresholds, scenario-spliced spreads, cash-flow structures (bullet/floating/amortizing + PIK), opt-in MV forced liquidation + BMA `stress_unsellable`, and dynamic allocation rules + best-estimate liability-duration targeting. See [docs/products/reinvestment_config_reference.md](../docs/products/reinvestment_config_reference.md).

### Diagnostics & Events
- `DiagnosticCollector` with `Severity` and `Component` tags (`Arc<Mutex<Vec<..>>>` for Rayon parallelism)
- `AlmEvent` (`alm/events.rs`) and `ProjectionEvent` (`projection_events.rs`) via `Send + Sync` `*EventHandler` / `*EventDispatcher` (zero overhead when unregistered)
- `StreamingSender` (`clickhouse_streaming.rs`): bounded background channel streaming ClickHouse tracestore batches from the sync projection loop without blocking the hot path

## ClickHouse & Tracestore Invariants

- **Async boundary**: ClickHouse writes run at the end of the sync engine via `tokio::runtime::Runtime::block_on()` and are **non-fatal** (warn + fallback if unavailable).
- **No inner-loop trace contamination**: `AlmOrchestrator::inner_loop_engine()` must call `FlexibleProductEngine::without_trace()` so inner-loop re-projections never emit `CalculationRecord`s into the outer-loop `TraceCollector`.
- **Distinct roll-up populations**: `v_block_liability_monthly` (SummingMergeTree view over `policy_monthly_period`) reflects the **audited-subset** only; `block_liability_monthly` + `block_reserve_monthly` hold the **all-policy**, audit-independent roll-up (reserve rows are sparse: an absent basis is not zero). Both are intentionally retained.
- **Per-policy period mirror**: adding a field to `MonthlyPeriod` must follow [.claude/skills/add-policy-period-field/SKILL.md](../.claude/skills/add-policy-period-field/SKILL.md) so `ClickhouseMonthlyPeriod` and `policy_monthly_period` stay in lockstep.
- **Migration hygiene**: auto-run migration directories (`migrations/`, `migrations/clickhouse/`) hold strictly idempotent (`IF NOT EXISTS`), database-name-agnostic `.sql` files — never hardcode `USE projections;` or `projections.<table>` prefixes, and keep manual `.sh` backfills out of auto-sorted migration runners. Every run-scoped ClickHouse table and materialized view must declare `insert_time` and `TTL` directly in its creation DDL.
- Operational query patterns & cardinality notes: [docs/operations/clickhouse_queries.md](../docs/operations/clickhouse_queries.md).

## Integration Tests

- Live-database integration tests are kept `#[ignore]`d so CI's closed-port default test gate stays green (do not hardcode volatile test counts here):
  - `tests/database_integration.rs`: PostgreSQL and ClickHouse live-DB tests, plus unit tests for SQL rewriting/env/panic teardown.
  - `tests/clickhouse_lapse_prevention.rs`: ClickHouse-only lapse-prevention persistence test.
- **Schema & database isolation (`tests/common/mod.rs`)**:
  - `with_isolated_pg_schema`: `TEST_DATABASE_URL` (falls back to `DATABASE_URL` in `--ignored` runs), creates `test_<uuid>` schema, runs `migrations/*.sql`, sets `search_path`, and drops on success or panic.
  - `with_isolated_ch_db`: `TEST_CLICKHOUSE_URL` (falls back to `CLICKHOUSE_URL` in `--ignored` runs), creates disposable `test_<uuid>` database, applies rewritten `migrations/clickhouse/*.sql`, and drops on success or panic.
