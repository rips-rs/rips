# Universal Life Product Specifications

This document specifies Universal Life (UL) product mechanics in RIPS —
implemented in the `flexible-engine` crate (extracted from `actuarial-math` per
[ADR-004](../design/adrs/004_flexible_engine_crate.md)) — covering standard UL,
GUL, IUL, VUL, and SUL.

For the TOML schema that declares UL products, see
[`product_toml_reference.md`](product_toml_reference.md). For assumption bundles
and run-wide behavior overlays, see
[`assumption_toml_reference.md`](assumption_toml_reference.md) and
[`projection_assumptions_reference.md`](projection_assumptions_reference.md).

---

## Shipping Product Catalog

UL products live in `data/products/*.toml` (all map their ledger accounts
through `product_code = "UL_BASIC"` in `config/product_mappings.toml`):

| Product File | Variant | Key Mechanics Exercised |
|---|---|---|
| `ul_standard.toml` | Standard UL | Flat COI, schedules, corridor table, substandard tapering, VM-20 / CRVM / tax bases |
| `ul_banded.toml` | Banded-COI UL | NAAR-selected size bands (`[banded_coi]`) |
| `ul_standard_loan.toml`, `ul_standard_loan_advance.toml` | Loaned UL | `[policy_loan]` in arrears and advance + `MaintainPolicyLoan` |
| `gul_lifetime.toml`, `ulsg_reserve_demo.toml` | Guaranteed UL (GUL) | `[enhanced_no_lapse_guarantee]` (premium funding / shadow accounts / CG buckets), XXX / VM-20 ULSG reserves |
| `iul_accumulation.toml` | Indexed UL (IUL) | `[indexed_crediting]` fund-bucket ladder (fixed holding + 12m/24m S&P 500 segments) |
| `vul_custom.toml` | Variable UL (VUL) | `[[investment_option]]` separate-account menu, `[separate_account]` proxy, interest-before-COI cycle |
| `sul_survivorship.toml` | Survivorship UL (SUL) | Second-to-die joint-life mortality (Frazierization prototype retired to Planned Future Functionality; see `docs/planning/deferred_decisions.md`) |

---

## The Month: Named Cycles, Kernel, and the Unified March

### Named Cycles (`flexible-engine/src/cycle.rs`)

A UL product's `cycle_steps` must resolve to one of four **named cycles**. Any
other sequence is refused at load (`spec/ul-driver` REQ-203):

| Cycle | Order | Used By |
|---|---|---|
| `Ul` | lapse first, premium, charges, COI, interest, then mortality | `standard_ul_cycle`, `standard_iul_cycle` |
| `Vul` | as `Ul`, interest before COI | `standard_vul_cycle` |
| `Gul` | premium and guarantee test first; lapse then mortality after interest | `standard_gul_cycle` |
| `DeathFirst` | interest, COI, then mortality before lapse | `iul_accumulation`, `vul_custom` |

- **Two optional steps** may be inserted in fixed slots: `EvaluateNoLapseGuarantee`
  immediately after `ApplyPremium`, and `MaintainPolicyLoan` immediately after
  `CreditInterest`.
- **No-ops may appear anywhere:** `ApplyOtherDecrements` and
  `DeductSurrenderCharges` are always no-ops, as are `EnforceTaxLimits` and
  `Evaluate7702` when `[tax_qualification]` is absent.

### Shared Decrement Kernel

UL keeps its own month loop (`march.rs`) and shares the policy-month driver's
conventions (`actuarial_math::policy_month::conventions`) as a kernel:
- monthly rate conversion (`monthly_rate`) and annual lapse lookup (`annual_lapse`);
- the in-force termination floor (`INFORCE_FLOOR`);
- one decrement primitive, `decrement(inforce, rate)`, used by both `ApplyLapse`
  and `ApplyMortality`.

See [ADR-005](../design/adrs/005_policy_month_driver.md) and `spec/ul-driver`.

### The Unified March (`flexible-engine/src/march.rs`)

Every outer-loop projection (`project_ul`, `project_ul_with_reserves`,
`project_ul_with_overrides`, `project_ul_with_reserves_and_overrides`,
`project_ul_for_solve`) and every inner-loop valuation path runs through the
single `march()` loop in fixed order:

1. Termination check (in-force floor, negative AV unless `lapse_protected()`, maturity age)
2. Premium determination (modal schedule, `NlgMinimum`, `KeepInForce`, optional premium suspension)
3. Cycle context construction (pre-resolving COI/mortality/lapse rates, corridor factor, charges, and optional lapse-prevention top-up with context rebuild so premium load applies)
4. Cycle step execution (`steps.rs`)
5. Projected company expense and commission booking (`book_projected_expense`, beginning-of-month inforce, calendar inflation clock)
6. Maturity endowment check
7. Caller collector (`ProjectionCollector`, `SolveCollector`, or reserve accumulator)

Runs whose projection horizon exceeds the mortality table's policy-year coverage
are refused before month 1.

---

## Core UL Mechanics

### Charges and COI (`flexible-engine/src/charges.rs`)

- **Expense charges (`[[charges]]`):** Each charge supports `Flat`,
  `PerThousand`, `PercentOfPremium`, or `PercentOfAV` basis; `Monthly`, `Annual`,
  or `PerPremium` frequency; separate `amount` / `guaranteed_amount` and
  per-policy-year `schedule` / `guaranteed_schedule`; plus multi-dimensional
  `unit_load` rate tables via `[[rate_table_mappings]]`.
- **Death Benefit (`CalculateDeathBenefit`):**
  - `LevelA`: $\max(\text{face}, \text{AV} \times \text{corridor}(\text{attained age}))$
  - `IncreasingB`: $\max(\text{face} + \text{AV}, \text{AV} \times \text{corridor}(\text{attained age}))$
  - `ReturnOfPremiumC`: $\max(\text{face} + \text{cumulative premiums}, \text{AV} \times \text{corridor}(\text{attained age}))$
  Corridor factors come from `corridor_factors_table` (IRC §7702 attained-age
  table) or inline `corridor_factors`.
- **NAAR (`CalculateNAAR`):** Supports an optional NAAR discount factor
  $\max(0, \text{DB} \times v_{\text{NAAR}} - \max(0, \text{AV}))$, reflecting
  end-of-month death benefit payment vs. beginning-of-month COI deduction.
- **COI (`DeductCOI`):** Supports five annual-to-monthly rate conventions
  (`SimpleDivide`, `Compound`, `UnearnedSimple`, `UnearnedCompound`, `Monthly`)
  and three rate structures:
  - **Flat COI:** single base table selected by policy characteristics and
    projection basis (`Current` vs `Guaranteed`).
  - **Tiered COI (`[tiered_coi]`):** marginal-bracket slicing of NAAR across
    bands (like tax brackets), with `MultiplyBaseRate` or
    `AbsoluteMonthlyPer1000` per band.
  - **Banded COI (`[banded_coi]`):** select-one size-band model — total NAAR
    falls into one half-open band $[L, U)$ and that band's rate (`RateTable`,
    `MultiplyBaseRate`, or `AbsoluteMonthlyPer1000`) applies to the full NAAR.
    Mutually exclusive with `[tiered_coi]`; capped at 8 bands
    (`MAX_BANDED_COI_BANDS = 8`, stack-allocated on `CycleContext`).
- **Interest crediting (`CreditInterest`):** Applied to non-negative AV only
  (floored at zero on negative AV), respecting the product's
  `guaranteed_interest_rate` floor on both bases.
- **Surrender value (`CalculateSurrenderValue`):**
  $\text{CSV} = \max(\text{AV} - \text{surrender charge} - \text{loan owed}, 0)$.
- **Withdrawals (`ProcessWithdrawal`):** Driven by run-wide `withdrawal_rate`
  overlay with `[withdrawal]` rules (`free_withdrawal_pct`,
  `fee_per_withdrawal`, `available_after_year`, `min_remaining_face`), free vs.
  excess surrender charge splitting, and proportional face reduction.
- **Maturity:** At `maturity_age` (default 121; minimum sanctioned UL maturity
  95), pays maturity benefit $\max(\text{AV} \times \text{inforce} - \text{loan}, 0)$
  and terminates the projection.

---

## Negative Account Value and Uncollectable Charges

- The state retains the true negative `account_value` (matching admin systems)
  strictly for the AV roll-forward and keep-in-force / lapse-prevention solves.
- Every other consumer (death benefit, charges, expenses, loans, reserves,
  ledger totals) reads `PolicyState::fund()` ($\max(\text{AV}, 0)$).
- Only premium restores a negative AV, and only an active no-lapse guarantee
  keeps a negative-AV policy in force (`PolicyState::lapse_protected()`).
- Charges the fund cannot pay are **uncollectable charges**, tracked as a single
  pot $\max(-\text{AV}, 0)$ rather than split by charge type. A subsequent
  premium repays the pot first (`MonthlyPeriod.uncollectable_charges_collected`,
  posting to account `30417545`); per-month assessed-minus-collected gaps are
  recorded in `coi_charge_shortfall` and `expense_charges_shortfall`.
- **Bucketed funds** (IUL/VUL/new-money) never go negative internally; unpaid
  charges accrue in `PolicyState.bucket_deficit`, and `sync_from_buckets` sets
  $\text{AV} = \sum \text{buckets} - \text{bucket deficit}$.

---

## No-Lapse Guarantees (GUL & Standard UL)

RIPS distinguishes two independent guarantee sections (a product may carry
either or both; the legacy `[no_lapse_guarantee]` name is refused at load):

### 1. Basic No-Lapse Guarantee (`[basic_no_lapse_guarantee]`)

Standard-UL Minimum Monthly Premium (MMP) provision (`period_months <= 60`):
- Cumulative premiums paid, net of withdrawals, withdrawal surrender charges,
  and loan increases, must cover cumulative MMP through the current month.
- MMP comes from policy inforce (`minimum_monthly_premium`), falling back to
  `minimum_monthly_premium_table` × face.
- Feeds `PolicyState::lapse_protected()` only (prevents negative-AV lapse); it
  does **not** set `nlg_active` and does not suppress voluntary lapse.

### 2. Enhanced No-Lapse Guarantee (`[enhanced_no_lapse_guarantee]`)

Secondary guarantee with required `guarantee_period` (`"to_maturity"` or
`{ months = N }`). Requires `EvaluateNoLapseGuarantee` after `ApplyPremium` and
suppresses both negative-AV termination and voluntary lapse while `nlg_active`
holds. Three mechanisms are supported (`flexible-engine/src/nlg.rs`):

- **`PremiumFunding`:** Compares cumulative premiums (optionally accumulated
  with interest at `accumulation_rate`) against `schedule_table` on `Monthly` or
  `PremiumDate` frequency, with configurable `catch_up_allowed` (permanent
  `nlg_ever_failed` latch when `false`).
- **`ShadowAccount`:** Up to 4 parallel shadow accounts (`MAX_SHADOW_ACCOUNTS = 4`),
  each with its own `charges`, `coi_table_role`, duration-graded
  `credited_rate_schedule`, and `grace_period_months`. All shadow accounts must
  pass for NLG to hold.
- **`Hybrid`:** Uses `PremiumFunding` for `hybrid_early_years`, then transitions
  to `ShadowAccount`.
- **3-Bucket CG System (`[enhanced_no_lapse_guarantee.cg_buckets]`):**
  Coordinated continuation guarantee across CG1 (base), CG2 (ongoing), and CG3
  (penalty) buckets with waterfall charge deduction ($\text{CG3} \to \text{CG2} \to \text{CG1}$),
  annual policy fee support, and dynamic COI table switching (Table A by policy
  year when $\text{CG3} = 0$; Table B by attained age when $\text{CG3} \ne 0$).

**Reserve interaction:** Valuation-date cash-flow recipes (VM-20) must declare
`guaranteed_policy_premium` (`"keep_in_force"` or `"gmp"`), ensuring inner-loop
reserves honour both basic and enhanced guarantees.

---

## IUL — Indexed Crediting on the Fund-Bucket Ladder

Spec: [`spec/iul-indexed-crediting/`](../../spec/iul-indexed-crediting/).

An IUL is the UL cycle with a `BucketedAccountValue`: a **fixed holding** that
credits monthly plus **index segments** that credit once each at segment
maturity. `[indexed_crediting]` on the product TOML declares `holding_rate`,
`buy_in_delay_months`, `charge_deduction` (`pro_rata`, `fixed_first`, `fifo`),
optional `index_map`,
and `[[indexed_crediting.strategies]]` (see
[`product_toml_reference.md`](product_toml_reference.md#indexed_crediting)).
The reference product `data/products/iul_accumulation.toml` carries a 12-month
S&P 500 capped segment (8.5% cap) and a 24-month 75%-participation segment.

- **Month by month:** Premiums land in the fixed holding and queue for sweep.
  After `buy_in_delay_months`, queued funds sweep into one new segment per
  strategy by `allocation`. Each month the holding credits
  $\max(\text{declared}, \text{guaranteed})$, live segments credit nothing,
  charges deduct across buckets by `charge_deduction`, and any maturing segment
  credits $\text{eligible} \times \text{clamp}(\text{participation} \times R, \text{floor}, \text{cap})$
  (where `eligible` is `deposit` or `average_monthly` and $R$ compounds monthly
  returns over $(\text{deposit}, \text{deposit} + \text{term}]$), returning proceeds
  to the holding for the next sweep.
- **Index return source:** On scenario runs, the scenario's mapped equity class
  path (`index_map`, or matching class name); otherwise the bundle's
  `[index_returns.<index>]` (`monthly` or `annual`). With neither, $R = 0$
  (segment credits floor) with a one-time warning.
- **Bases:** Current basis carries the index series; guaranteed basis carries
  none (segments credit their floor, holding credits guaranteed rate).
- **Out of scope:** AG 49-A illustration limits, hedge accounting, option
  budgets, and VM-20 index-option treatment.

---

## VUL — Separate Accounts, Option Menu, and Stochastic Inner Loop

Specs: [`spec/vul-alm-projection/`](../../spec/vul-alm-projection/),
[`spec/vul-inner-loop-reserve/`](../../spec/vul-inner-loop-reserve/),
[`spec/separate-account-rebalancing/`](../../spec/separate-account-rebalancing/).

A VUL product declares its fund lineup via `[[investment_option]]` (asset class,
annual M&E + fund fee `expense`, deterministic gross `return`, and optional
per-option proxy tenor/spread) plus a required `[separate_account]` default
rate-derived proxy (`proxy_tenor_months`, `proxy_spread`).

- **Per-policy allocations** come from inforce `SeparateAccount` buckets
  (`fund_buckets.csv` / `inforce_fund_buckets`), not the product TOML.
- **Net credited rate:** Each month,
  $\sum_{\text{opt}} w_{\text{opt}} \cdot (r_{\text{gross,opt}} - e_{\text{opt}})$,
  using either scenario multi-asset-class returns
  (`vul_return_assumption_from_scenario_strict`) or deterministic option returns
  (`VulReturnAssumption`).
- **Rebalancing:** Separate-account buckets support scheduled rebalancing back
  to target allocation weights (`spec/separate-account-rebalancing/`).
- **Stochastic inner-loop reserves:** At scheduled valuation dates, the ALM
  generates inner multi-asset-class scenarios from the basis's template, binds
  each scenario's asset-class returns to the policy's allocation, evaluates
  `reserve_fn` per scenario, and aggregates via CTE.

---

## SUL — Survivorship (Joint-Life) UL

Second-to-die (and first-to-die) UL joint-life Frazierization (`joint.rs`) was an
unwired prototype retired to the Planned Future Functionality list in
[`docs/planning/deferred_decisions.md`](../planning/deferred_decisions.md)
(recoverable from commit `e7985d4e`).

---

## New-Money / Vintage-Cohort Crediting (General Account)

Spec: [`spec/new-money-crediting/`](../../spec/new-money-crediting/).

Traditional UL products can credit fresh deposits at a **new-money rate** locked
for `guarantee_months` before rolling into the portfolio bucket, configured per
product in `RunConfig.new_money_crediting`:
- Reuses `NewMoneyRateBucket` inside `BucketedAccountValue`.
- Each ALM block evaluates a second `CreditedRateStrategy` for new money
  alongside the portfolio rate and threads `Option<NewMoneyCrediting>` into
  `ApplyPremium`, spinning up a dated vintage cohort on every deposit and
  rolling expired cohorts into the fixed holding via `process_maturities`.

---

## Policy Loans

A UL product offers loans with a `[policy_loan]` section in its product TOML
(`loan_interest_rate`, `loan_credited_rate`, `interest_convention` `Advance` or
`Arrears`, and optional preferred rates). Its `cycle_steps` must then include
`MaintainPolicyLoan` immediately after `CreditInterest`. A product that declares
one without the other, or places the step anywhere else, is refused at load.
Spec: [`spec/ul-loans/`](../../spec/ul-loans/).

- **The loan** is the balance plus the interest accrued since the anniversary
  (`LoanState::owed`), everywhere it is read: surrender value, benefits,
  withdrawals, guarantee tests, and asset balance. Under `Arrears`, interest is
  simple within the policy year and capitalised at the anniversary; under
  `Advance` it is added each month.
- **Each month** the loan accrues interest, and the loaned AV earns
  `loan_credited_rate` instead of the credited rate. The notice test then runs:
  if one more month's interest would take the loan past the CSV
  (`AV - surrender charge`), the policy overloans. Otherwise, where
  `loan_utilization_rate > 0`, the balance resets to that share of AV and the
  difference is the month's advance or repayment. At zero utilization the loan
  only accrues.
- **Cash-settled:** Advances are cash out and repayments cash in on `30112500`;
  interest is capitalised (DR `30112500` / CR `30412540`).
- **Benefits** (death, lapse, maturity) are reported gross; the full loan is
  released beside each benefit, with any excess over the benefit posted as a
  loss on `30512500` restored to cash.
- **Overloan** surrenders the policy in the month on every path: gross CSV paid,
  full loan released, excess to loss, in-force set to zero (policyholder nets
  $\max(\text{CSV} - \text{loan}, 0)$).
- **Inforce & utilization:** `loan_balance` (capitalised) and
  `loan_accrued_interest` come from inforce; `loan_utilization_rate` comes from
  the run-wide projection-assumptions file
  ([`projection_assumptions_reference.md`](projection_assumptions_reference.md)).

Demonstrations: `ul_standard_loan` (arrears) and `ul_standard_loan_advance` in
`data/configs/ul_loans_block.json`.

---

## IRC §7702 Tax Qualification

Configured via `[tax_qualification]` (`flexible-engine/src/tax7702.rs`) and
executed through two cycle steps:

- **`EnforceTaxLimits`** (runs before `ApplyPremium`): under **GPT**, caps
  premium at $\max(\text{GSP}, \text{cumulative GLP})$ with refund; under
  **CVAT**, bumps death benefit upward to maintain the corridor. No-op when
  `[tax_qualification]` is absent or disabled.
- **`Evaluate7702`** (runs after `CalculateSurrenderValue`): post-facto
  diagnostic check recording `tax_7702_qualifies`, `tax_7702_limit`,
  `tax_7702_actual`, and `tax_7702_excess` on `MonthlyPeriod` (and firing
  `DiagnosticCategory::Tax7702Violation` when violated).

Pre-computed per-$1,000 rate tables live under `data/tables/7702/`
(`cvat_nsp_2001cso.csv`, `gpt_gsp_2001cso.csv`, `gpt_glp_2001cso.csv`).

---

## Policyholder Behavior Overlays

Configured per run in `data/projection-assumptions/*.toml` (see
[`projection_assumptions_reference.md`](projection_assumptions_reference.md)):

### Premium Strategies

- **`Level`** (default): pays the policy's scheduled/planned modal premium.
- **`NlgMinimum`:** at each policy-year boundary, solves for the minimum annual
  premium required to pass the NLG funding test (ratchet-only).
- **`SolveToMaturity` (`flexible-engine/src/solve_to_maturity.rs`):** bisection
  solver (penny precision, ≤ 40 iterations) that solves for the level premium to
  endow at maturity when the effective annual premium is zero (planned premium
  wins). Upper bracket is the §7702 GPT/CVAT cap (or 2× face); composes with
  `NlgMinimum` (lower bound) and sets `endowment_not_achievable = true` if the
  cap is insufficient.

### Lapse-Prevention Premium Top-Up

Implemented in `flexible-engine/src/lapse_prevention.rs` across all UL outer
loops. Each month, computes the minimum additive top-up above the stated premium
needed to keep the policy in force using a **closed-form backward-walk linear
solve** (no bisection), handling all four mechanisms: plain CV floor,
premium-funding NLG, shadow-account NLG, and CG-bucket NLG. Rebuilds the cycle
context with `premium + top_up` so premium loads apply accurately. Optional
`max_annual_top_up` caps the monthly top-up at `cap / 12` and emits
`DiagnosticCategory::LapsePreventionCapBinding` when binding.

### Premium Suspension (`spec/premium-suspension/`)

Implemented in `flexible-engine/src/premium_suspension.rs`. A non-decrementing
decrement: per-policy-year incremental suspension fractions compound into
`paying_fraction(policy_year)` = $\prod (1 - r_y)$ (frozen at 0 beyond the
vector), scaling remitted premium without reducing in-force count. Composes
naturally with lapse prevention ("resume only to save from lapsing") or runs
standalone (UL-as-term lapse on negative AV).
