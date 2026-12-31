# 06 — ALM Orchestrator

**Original Delivery:** 2026-03-17
**Last Updated:** 2026-11-19
**Status:** Complete (production orchestrator for single-scenario, multi-scenario, and DIRSA runs)

## Overview

The Asset-Liability Management (ALM) orchestrator (`insurance-core/src/alm/`)
projects insurance liabilities and supporting asset portfolios together through
a monthly time-stepping loop with two-way feedback: prior-month asset earnings
drive liability credited rates, while net liability cash flows drive asset
reinvestment, forced liquidation, and duration-targeted allocation tilts.

It supports all product families (UL/GUL/IUL/VUL/SUL via `flexible-engine`,
plus Term Life, Whole Life, ISWL, Par WL, Variable Annuity, and Fixed Annuity
via `actuarial-math::policy_month` and `alm/block_product.rs`).

---

## Architecture

### Time-Zero Inception (`spec/alm-time-zero-inception/`)

Before month 1, the orchestrator establishes time-0 opening state per block:
- Scales initial assets to match opening liabilities when `AssetScalingMethod`
  is configured (`alm/asset_scaling.rs`).
- Books opening policy-loan balances and opening liabilities (including par WL
  dividend deposits and fixed/VA/FA opening reserves) so the balance sheet
  reconciles from month 0.

### 6-Phase Monthly Loop

Each projection month executes six phases per block:

1. **Credited Rate** — Determines the block's credited rate via a pluggable
   `CreditedRateStrategy` (`alm/credited_rate.rs`) configured through
   `CreditedRateStrategySpec`:
   - `PriorMonthEarned` (default), `EarnedMinusSpread`, `RollingAverage`,
     `IndexLinked`, `DeclaredSchedule`, `PeriodicReset`, `Floored` (wrapper),
     plus `Capped` and per-product `NewMoneyStrategy` for general-account
     new-money vintage crediting (`spec/new-money-crediting/`).
2. **Step Liabilities** — Steps each in-force policy forward one month
   (UL via `FlexibleProductEngine`, fixed/ISWL/par WL/VA/FA via
   `BlockProduct` on the shared `policy_month` driver). Evaluates per-policy
   diagnostics (`NegativeAccountValue`, `NlgFailure`, `Tax7702Violation`, etc.)
   and emits optional calculation trace records.
3. **Process Cash Flows** — Aggregates liability cash flows
   (`alm/cash_flow_aggregator.rs`) and routes net flows into the block's
   `AssetModel`. For `BondPortfolioAssetModel`, executes coupon/amortization
   collection, swap settlement, maturities, reinvestment (R1–R6), and forced
   liquidation.
4. **Month-End Valuation** — Marks portfolio holdings (bonds, MBS, swaps) to
   market against the scenario's current yield curve and graded/spliced credit
   spreads (`alm/valuation.rs`, `alm/credit_spread.rs`). Computes portfolio
   market value, book value, and duration / KRD metrics (`alm/duration.rs`).
5. **Reserves** — Runs inner-loop reserve valuations at the configured
   `InnerLoopFrequency` (`Annual`, `Monthly`, or `WindowThenAnniversary` via
   `inner_loop.monthly_until`) across all valuation bases (`alm/inner_loop.rs`,
   `alm/carry.rs`). On non-firing months, carries per-policy reserves along
   the valuation basis's exact per-unit carry path (`R[t] = r[t] * inforce[t]`)
   and decomposes changes into `release`, `accrual`, and `true_up`. Also
   evaluates block-level `GpvadReserveConfig` (`alm/gpvad_block.rs`),
   `DerivedReserve` formulas (`alm/derived_reserve.rs`, e.g., US tax reserve),
   and `BlockAdjustments` (`alm/block_adjustments.rs`).
6. **Earned Rate & Record Results** — Computes loan-excluded book earned rate,
   emits `AlmEvent`s (powering live SSE dashboard streaming, ClickHouse
   tracestore streaming, calculation trace block/holding records, and
   `DirectionChangeDetector`), and stores `MonthlyBlockResult`.

### Multi-Scenario and Post-Process Execution

- **`ScenarioRunner` (`alm/scenario_runner.rs`):** Runs the full ALM loop
  across N scenarios (CIR/GOES, procured GOES, AIRG, or DIRSA) with clean
  per-scenario `BlockState` resets.
- **Scenario-Based Reserve (`alm/scenario_reserve.rs`):** Optional post-process
  CALM / Bermuda SBA closed-form reserve over `result.block_results` (persisted
  to `block_scenario_reserve`, read-only on projected reserves).

### Parallelism and Distributed Compute

- **Block & policy parallelism:** Independent blocks and per-block policies
  parallelize via Rayon (`AlmParallelConfig`, configurable policy threshold).
- **Distributed & GPU reserve dispatch (`alm/reserve_dispatch.rs`):**
  `ReserveDispatcher` (`LocalDispatcher`, `RemoteDispatcher`,
  `HybridDispatcher`) partitions inner-loop `ReserveBatch` workloads across
  local CPU/GPU and remote `rips-engine serve-worker` nodes, including hybrid
  CPU-asset / GPU-liability A/L stochastic reserves
  (`dispatch_stochastic_reserves()`).

---

## Asset Models and Reinvestment

### `SimpleAssetModel` (`alm/asset_model.rs`)
Cash-only baseline earning the scenario's risk-free rate each month.

### `BondPortfolioAssetModel` (`alm/bond_portfolio.rs`, `alm/reinvestment.rs`)
Full multi-asset general-account portfolio loaded from Schedule D or N-PORT
CSVs (`alm/holdings.rs`):

- **Holdings:**
  - `BondHolding` — bullet, floating-rate (periodic reset to short rate +
    margin), and PIK-toggle bonds, carrying AG 53 purchase decomposition
    (`purchase_spread`, `default_charge`, `expense_charge`).
  - `MbsHolding` (`alm/mbs.rs`) — monthly amortizing cash flows, rate-sensitive
    PSA prepayment with refinancing incentive and burnout, and CDR/LGD default
    with recovery lag.
  - `IrsHolding` (`alm/swap.rs`) — pay-fixed / receive-fixed interest rate
    swaps with floating resets, monthly net settlement, mark-to-market, and DV01.
  - Policy loans (`alm/policy_loan.rs`) — tracked on the balance sheet
    alongside bonds/cash (excluded from invested-asset earned rate).
- **Yield curves & credit spreads:** `YieldCurve` (`alm/yield_curve.rs`,
  log-linear on discount factors) and `CreditSpreadTable` / `GradedCreditSpreads`
  (`alm/credit_spread.rs`, linear or exponential current → ultimate grading).
- **Reinvestment Engine (R1–R6, see [`reinvestment_config_reference.md`](../products/reinvestment_config_reference.md)):**
  - Configurable per-block `ReinvestmentConfig` (R1) with `AssetClassSpec`
    registry, mandatory AG 53 net-yield decomposition, and PHNY review
    diagnostics (R2).
  - Scenario-spliced private spreads via spread betas (R3).
  - Floating-rate, amortizing private credit, and PIK cash-flow structures (R4).
  - Market-value forced liquidation with realized G/L posting, sale-priority
    strategies, and BMA `stress_unsellable` liquidity-tier constraints (R5).
  - Dynamic purchase-tilt rules and best-estimate liability-duration targeting
    (R6).
- **Valuation & Duration (`alm/valuation.rs`, `alm/duration.rs`):** Modified
  duration, effective duration, key-rate duration (KRD), stochastic effective &
  liability duration, WAL, BEY, IRR, and Monte Carlo OAS.

---

## Inner-Loop Reserves

Inner-loop reserves dispatch through `flexible-engine`'s reserve recipe
framework (CRVM / UL Model Reg GMF, XXX/AXXX, VM-20 NPR/DR/SR with SET 16 /
SERT and Scenario 12, GPVAD, VUL stochastic multi-class CTE, and identity PV
fast paths):

- **Carry Path (`alm/carry.rs`, `spec/reserve-carry-path/`):** Under
  `InnerLoopFrequency::WindowThenAnniversary`, non-firing months carry
  per-policy reserves from the firing's backward per-unit valuation path,
  posting explicit `release`, `accrual`, and `true_up` legs to the ledger and
  recording per-basis provenance in `block_reserve_monthly` and
  `policy_reserve_breakdown`.
- **Initialization (`alm/inner_loop_init.rs`):** Pluggable
  `InnerLoopInitializer` (`PassThroughInitializer`, `ScalarOverrides`) prepares
  inner-loop contexts at each firing.
- **Validation (`alm/validation.rs`):** Pre-run checks refuse invalid
  configurations (e.g., UL maturity past mortality table extent, missing
  required credited-rate strategies).

---

## Observability, Diagnostics, and Accounting

- **Events (`alm/events.rs`, `alm/logging_handler.rs`):** Zero-overhead
  `AlmEventDispatcher` firing at every phase boundary.
- **Direction-Change Detection (`alm/direction_change.rs`):** Optional
  `AlmEventHandler` flagging sudden block-level shifts in reserves, AV, earned
  rate, or premium cash flows (live SSE + ClickHouse `direction_changes`).
- **Accounting (`alm/accounting_bridge.rs`, `alm/transaction_generator.rs`):**
  Converts block cash flows, reserve movements (release/accrual/true-up),
  realized G/L, and memo balances into balanced double-entry transactions
  mapped via `config/product_mappings.toml`.

---

## Module Layout (`insurance-core/src/alm/`)

| Module | Responsibility |
|---|---|
| `mod.rs` | `AlmOrchestrator`, 6-phase loop, block/policy orchestration, re-exports |
| `asset_model.rs` | `AssetModel` trait, `SimpleAssetModel` |
| `asset_scaling.rs` | Time-zero initial asset scaling to liabilities |
| `block_adjustments.rs` | Exogenous block-level reserve and expense adjustments |
| `block_product.rs` | Non-UL block adapters (Term/WL, ISWL, Par WL, VA, FA) |
| `bond_portfolio.rs` | `BondHolding`, `BondPortfolioAssetModel`, reinvestment & liquidation loop |
| `carry.rs` | Reserve carry path, release/accrual/true-up decomposition |
| `cash_flow_aggregator.rs` | Liability-to-asset cash flow bridge |
| `credit_spread.rs` | `CreditSpreadTable`, `GradedCreditSpreads`, `NaicRating` |
| `credited_rate.rs` | `CreditedRateStrategy` implementations, `CreditedRateStrategySpec`, new-money |
| `derived_reserve.rs` | Generic derived-reserve formula engine and `us_tax_reserve()` |
| `direction_change.rs` | `DirectionChangeDetector` event handler |
| `duration.rs` | Asset/liability effective duration, KRD, and duration-targeting accumulators |
| `events.rs` / `logging_handler.rs` | `AlmEvent`, `AlmEventDispatcher`, `LoggingHandler` |
| `gpvad_block.rs` | Block-level aggregate GPVAD reserve evaluation |
| `holdings.rs` | Unified CSV loader (bonds, MBS, swaps — Schedule D / N-PORT) |
| `inner_loop.rs` / `inner_loop_init.rs` | Inner-loop reserve firing, GPU A/L roll-forward extraction, initializers |
| `mbs.rs` | `MbsHolding`, PSA prepayment, CDR/LGD default/loss model |
| `policy_loan.rs` | Aggregate policy-loan asset tracking |
| `reinvestment.rs` | R1–R6 reinvestment config, `AssetClassSpec`, PHNY, liquidation, dynamic rules |
| `reserve_dispatch.rs` | Local / remote / hybrid distributed reserve batch dispatch |
| `scenario_reserve.rs` | Post-process CALM / Bermuda SBA closed-form reserve |
| `scenario_runner.rs` | Multi-scenario ALM runner |
| `swap.rs` | `IrsHolding`, floating resets, settlement, MTM, DV01 |
| `accounting_bridge.rs` / `transaction_generator.rs` | ALM results → balanced double-entry ledger transactions |
| `types.rs` | `AssetPortfolio`, `BlockState`, `MonthlyBlockResult`, `EconomicScenario` |
| `validation.rs` | Pre-run ALM configuration validation |
| `valuation.rs` | Monte Carlo OAS, modified duration, WAL, BEY, IRR, sensitivities |
| `waterfall.rs` | Structured security (CLO/ABS/CMO) tranche waterfall engine |
| `yield_curve.rs` | `YieldCurve` (log-linear on discount factors) |
