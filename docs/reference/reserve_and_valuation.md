# Reserve and Valuation Framework

This document is the consolidated model reference for reserve and valuation
calculations in RIPS across all product families: the **Reserve Recipe
Framework** for Universal Life (`flexible-engine`), the **Net Level Premium**
and schedule reserves for fixed and whole-life families (`actuarial-math`),
**Derived Reserves**, **Aggregate GPVAD**, **Reserve Carry Path**, **Reserve
Horizon Grading**, and **Scenario-Based Reserves (CALM / SBA)**.

For architectural rationale on the VM-20 deterministic bridge, see
[ADR-001](../design/adrs/001_reserve_recipe_vm20_bridge.md). For assumption
bundle schemas that feed these methods, see
[`assumption_toml_reference.md`](../products/assumption_toml_reference.md).

---

## 1. Three-File Audit Map (UL Products)

Every UL reserve basis resolves across three separated files:

1. **Product TOML (`data/products/*.toml`)** — declares `[[valuation_bases]]`
   naming `name`, `method`, `assumption_set`, optional `company_expense`
   (`"include"` \| `"exclude"`), or derived fields (`derived_from`,
   `tax_multiplier`).
2. **Valuation Method Library (`data/valuation-methods/library.toml`)** —
   holds the reusable named `ReserveRecipe` definitions (the *function*). Every
   shipping entry is recipe-only (`flexible-engine/src/valuation_method.rs`).
3. **Assumption Bundle (`data/assumptions/use-cases/*.toml`)** — supplies
   discounting, mortality, lapse, expenses, inflation, and earned-rate inputs
   (the *data*).

---

## 2. Reserve Recipe Framework (`flexible-engine/src/reserve_recipe.rs`)

A `ReserveRecipe` composes a valuation methodology out of **8 orthogonal slots**
plus top-level orchestration rules. Recipes whose slots are all identity values
execute on the engine's zero-overhead identity-bypass fast path; richer recipes
dispatch through `flexible-engine/src/dispatch.rs`.

### The 8 Recipe Slots

| Slot | Struct / Enum | Variants & Purpose |
|---|---|---|
| **1. Projections** | `ProjectionsSpec` | `Reprojected` (valuation-date forward projection) or `Named` (multiple anchored paths: `AtIssue`, `AtValuation`, `AtEvent`, with `Legacy` or `GmpSolve` funding). |
| **2. Valuation Premium** | `ValuationPremiumSpec` | `Continue`, `PaidUp`, `Override`, `TwoTierAlphaBeta` (UL Model Reg CRVM $\alpha/\beta$ solve), `Segmented` (Reg XXX / AG 38 segmented net premiums), `CashFlowMethod` (VM-20 DR/SR cash-flow prospective). |
| **3. Expense Allowance** | `ExpenseAllowanceSpec` | `None` or `UlCrvm1980` (UL Model Reg CRVM expense allowance $E_x$ amortized via $\ddot{a}$). |
| **4. Adequacy Ratio** | `AdequacyRatioSpec` | `Unity` (1.0), `RRatioGmfTrack` (UL Model Reg $r = \min(1, \text{AV}/\text{GMF})$ scaling), or `UnitarySegmentedSelector` (XXX/AG 38 unitary vs. segmented selector). |
| **5. Deficiency** | `DeficiencySpec` | `Disabled`, `AltMinBasis` (alternate-minimum mortality/interest deficiency overlay with `ActualGross` or `Gmp` gate), or `SegmentedAltMin` (XXX segmented deficiency). |
| **6. Floors** | `FloorsSpec` (`FloorKind`) | Ordered max stack: `Zero`, `CashSurrenderValue`, `TabularCost`, `Unitary`, `ShadowAccountFunded` (AG 38 §8D), `NetPremiumReserve` (VM-20 NPR floor). |
| **7. Offsets** | `OffsetsSpec` (`OffsetKind`) | Balance-sheet offsets: `None` or `DeferredPremiumAsset`. |
| **8. Aggregation** | `AggregationSpec` | `Single` (deterministic), `Cte` (e.g., VM-20 SR $\text{CTE}_{70}$ or AG 43), or `WeightedAvg`. |

### Top-Level Recipe Controls

- **`reserve_formula`:** `PvBenefitsMinusPvPremiums` (default),
  `PvBenefitsMinusPvPremiumsMinusAv` (NLG style), or
  `PvChargesMinusPvPremiums` (deficiency style).
- **`projection_basis`:** `Guaranteed` (default) or `Current`.
- **`premium_mode`:** `MatchActual` (default) or `Annual`.
- **`guaranteed_policy_premium`:** Required on valuation-date cash-flow recipes
  (VM-20 legs). Selects `"keep_in_force"` (least premium to keep a guaranteed
  policy in force: basic MMP, enhanced NLG gap, or CV floor) or `"gmp"`
  (solved once at issue under the basis's own assumptions).
- **`requires_earned_rate`:** `true` on VM-20 DR/SR and NAER methods; `false`
  on guaranteed-rate statutory and FAS 97 methods.
- **`stochastic_exclusion` (`StochasticExclusionSpec`):** Pre-filter gate for
  SR — `Never` (always run SR), `Always` (`Demonstration` or `Certification`),
  or `Test` (`Ratio` — VM-20 Stochastic Exclusion Ratio Test across SET 16 /
  SERT scenarios, with `MissingSertPolicy::{Generate, Error}`).
- **`reported_reserve_rule` (`ReportedReserveRule`):** `SingleComputed`
  (default) or `MaxOf { components }` (VM-20 $\max(\text{NPR}, \text{DR}, \text{SR})$
  preserving all component values on `ReserveBreakdown` for audit).
- **`sr_discount_rule` (`SrDiscountRule`):** `RecipeValuationPremium` or
  `Vm20Treasury105` (105% of Treasury discounting for VM-20 SR).

### Shipping Library Methods (`data/valuation-methods/library.toml`)

| Family | Method Names |
|---|---|
| Identity / Legacy PV | `stat_pv_paid_up_guaranteed_floored`, `best_estimate_pv_continue_current`, `gpv_guaranteed_continue_premiums_floored`, `naer_demo_be_current` |
| UL Model Reg CRVM / CARVM | `ul_crvm_model_reg`, `ul_crvm_no_deficiency`, `vul_carvm_no_deficiency` |
| Reg XXX / AG 38 (ULSG) | `ag38_section_7_segmented`, `xxx_segmented_deficiency`, `ag38_section_8d_model_reg` |
| VM-20 (PBR) | `vm20_deterministic_reserve`, `vm20_stochastic_reserve`, `vm20_sr_pbr_unconditional`, `vm20_sr_with_ratio_test`, `vm20_sr_excluded_by_demonstration`, `vm20_reported_max_npr_dr_sr`, `vm20_prescribed_scenario12_set16` |

---

## 3. Regulatory Methodologies Implemented

### UL Model Regulation CRVM & GMF (`spec/ul-model-reg-gmf/`, `commutation.rs`, `adequacy.rs`)
- Computes Guaranteed Maturity Premium (GMP) and Guaranteed Maturity Fund (GMF)
  from at-issue guaranteed-basis projections.
- Solves two-tier $\alpha / \beta$ net premiums (`valuation_premium.rs`),
  computes CRVM expense allowance (`UlCrvm1980`), scales prospective reserve by
  the $r$-ratio $\min(1, \text{AV}/\text{GMF})$, overlays alternate-minimum
  deficiency reserves (`deficiency.rs`), and applies the floor stack (`Zero`,
  `CashSurrenderValue`, `TabularCost`).

### Regulation XXX / AXXX & AG 38 (`spec/xxx-axxx/`, `segmentation.rs`)
- Partitions policy horizons into XXX segments (`Segmented` net premiums) and
  evaluates both segmented and unitary tracks (`UnitarySegmentedSelector`).
- Supports first-class Regulation XXX X-factors via `[mortality.x_factor]` on
  deficiency bundles (`assumption_bundle.rs`) and AG 38 §8D shadow-account
  funding floors (`ShadowAccountFunded`).

### VM-20 Principle-Based Reserves (`spec/esg-vm20-prescribed/`, `npr.rs`, `naer.rs`, `dr_phase_in.rs`)
- **NPR (Net Premium Reserve):** Formula reserve (`npr.rs`) with VM-20
  reserving categories (`term`, `ulsg`, `all_other`).
- **DR (Deterministic Reserve):** Cash-flow prospective reserve under Scenario
  12 (`PrescribedVm20Generator::scenario_12` or procured GOES), discounted at
  full-horizon NAER / NGE (`MultiTenorRollover` / `ForwardSeries`), with
  optional 2026 VM date-weighted DR phase-in (`dr_phase_in.rs`).
- **SR (Stochastic Reserve):** Scenario fan-out (`dispatch.rs`)
  aggregated via $\text{CTE}_{70}$ (GPVAD across projected paths, supporting
  VM-20 105% Treasury discounting and SERT 16-scenario statutory-group
  exclusion tests).
- **Company Expenses in Reserves (`spec/reserve-expenses/`):** Cash-flow
  methods discount `period.maintenance_expense + period.acquisition_expense`
  into `pv_expenses` (honoring per-basis `company_expense = "include" | "exclude"`
  and scenario-linked expense inflation via `spec/scenario-expense-inflation/`).
  Formula reserves (NPR, CRVM solve) read no company expenses.
- **VM-31 Reporting:** The earlier `vm31_report.rs` prototype was retired in
  PR #361 alongside `BasisAssumptions` and moved to Planned Future Functionality
  (see `docs/planning/deferred_decisions.md`).

### GPVAD and Aggregate GPVAD (`actuarial-math/src/gpvad.rs`, `spec/recipe-path-gpvad/`, `spec/aggregate-gpvad-reserve/`)
- Computes the Greatest Present Value of Accumulated Deficiencies (GPVAD) along
  each scenario path (`alm/gpvad_block.rs` for block-level aggregation across
  policies before taking the maximum deficiency and CTE).

---

## 4. Reserve Carry Path (`insurance-core/src/alm/carry.rs`, `spec/reserve-carry-path/`)

Running inner-loop reserves every month over 360 months is expensive. Under
`InnerLoopFrequency::WindowThenAnniversary` (monthly through
`inner_loop.monthly_until`, then on each policy's own anniversary), non-firing
months carry an exact per-unit reserve path derived from the most recent firing:

$$R[t] = r[t] \times \text{inforce}[t]$$

where $r[t]$ is the per-unit valuation-basis reserve at month $t$ extracted by
a backward pass over the firing's own projection (`CarryStream::per_unit_path`
or re-evaluated recipe slots), and $\text{inforce}[t]$ is the outer loop's
actual surviving lives.

- **Reserve movement decomposition:** Every block-month splits the change in
  reserve into three ledger legs (`release`, `accrual`, `true_up`) summing to
  $\Delta R$, posted to the reserve account pair and persisted in
  `block_reserve_monthly` and `policy_reserve_breakdown` with per-basis
  provenance (`fired`, `carried`, `carried_flat`, `released`, `struck`).
- **Flat-carry fallback:** Slots that cannot be re-evaluated mid-year
  (unitary/segmented selector, shadow-account floors, non-`Single` aggregation,
  `MaxOf` reported reserves, graded firings) carry flat until the next firing.

---

## 5. Reserve Horizon Grading (`flexible-engine/src/reserve_grading.rs`, `spec/reserve-horizon-grading/`)

For long outer-loop runs with expensive stochastic inner-loop reserves,
`reserve_grading.rs` defines three horizon zones (`Stochastic`, `Graded`,
`Deterministic`) that smoothly transition a stochastic reserve into a
deterministic proxy over a linear grading window (`Additive`, `Multiplicative`,
or `AdditiveFallback` loading forms), verified against the terminal maturity
account value.

---

## 6. Derived, Tax, and Scenario-Based Reserves

### Derived Reserves (`insurance-core/src/alm/derived_reserve.rs`)
- Generic post-inner-loop formula engine composing `MaxOf`, `MinOf`, `SumOf`,
  `FactorOfReserve`, and `PolicyAggregate`.
- Includes the built-in US IRC §807 tax reserve preset:
  `us_tax_reserve()` = $\max(0.9281 \times R_{\text{stat}}, \text{CSV})$
  (also expressible via `tax_multiplier` / `derived_from` on product
  `[[valuation_bases]]`).

### Scenario-Based Reserve — CALM / Bermuda SBA (`insurance-core/src/alm/scenario_reserve.rs`, `spec/scenario-based-reserve/`)
- Opt-in **post-process** (read-only over `result.block_results`, leaving
  projected reserves untouched) computing the initial supporting-asset amount
  that drives ending surplus to zero under adverse earned-rate paths:

$$A_0 = \max_{s} \sum_{t} \frac{L_t}{\prod_{u \le t} (1 + i_{s,u})}$$

- Supports `ConsumptionMode::ReportOnly` (default) and
  `AdjustmentTopUp { net_against, floor_at_zero }`, persisted to ClickHouse
  `block_scenario_reserve` with tail-truncation diagnostics.

---

## 7. Non-UL Reserves

- **Term Life & Plain Whole Life (`actuarial-math/src/fixed/reserves.rs`, `alm/block_product.rs`):**
  In the ALM orchestrator, `FixedReserveSchedule` (`net_level_premium_reserves`)
  precomputes net level premium reserves per `(product, cell, issue_year)`
  cohort on the `statutory` assumption bundle (e.g., 1980 CSO at 4%, no lapse)
  and reports them as `struck`.
- **ISWL & Par WL (`alm/block_product.rs`):** `IswlReserveSchedule` (floored
  at guaranteed cash value) and `ParWlReserveSchedule` (tabular reserve plus
  accumulated dividend deposit liability). See [`iswl.md`](../products/iswl.md)
  and [`par_wl.md`](../products/par_wl.md).
- **Variable Annuity & Fixed Annuity:** Currently report `account_value`
  liability (`ACCOUNT_VALUE_BASIS`, `struck`). Statutory VM-21 / CARVM / AG 43
  annuity reserve engines are not yet specified.
- **VUL Stochastic Inner-Loop Reserves (`spec/vul-inner-loop-reserve/`):**
  Generates inner multi-asset-class scenarios at valuation dates, credits each
  scenario at the policy's allocation-weighted return, and computes CTE over
  `reserve_fn`.
- **GPU A/L Inner-Loop Reserves (`actuarial-math/src/gpu/`):** Hybrid CPU
  roll-forward asset model (`RollForwardPortfolio`) producing per-scenario
  credited-rate paths for WGSL GPU liability projection (`--features gpu`).
