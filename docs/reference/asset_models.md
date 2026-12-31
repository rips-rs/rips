# Asset Models, Credit Spreads, and Valuation Analytics

This document is the consolidated model reference for the general-account asset
instruments, credit-spread curves, structured-security waterfalls, and
fixed-income / ALM duration analytics in `insurance-core/src/alm/`.

For the 6-phase ALM orchestrator loop, see
[06_alm_orchestrator.md](../implementation/06_alm_orchestrator.md). For the
R1–R6 reinvestment strategy schema, AG 53 net-yield rules, PHNY thresholds,
forced liquidation, and dynamic allocation rules, see
[`reinvestment_config_reference.md`](../products/reinvestment_config_reference.md).

---

## 1. Holdings Loader (`alm/holdings.rs`)

`HoldingsFile` parses unified investment holdings CSVs exported from Schedule D
or N-PORT layouts (with flexible column aliasing, date parsing, and optional WAL
override for MBS) and routes each row by `AssetClass` into the appropriate
`AssetPortfolio` holding type (`BondHolding`, `MbsHolding`, or `IrsHolding`),
preserving `cusip` as `holding_id` for per-holding calculation traces.

---

## 2. Fixed-Income Instruments

### Bonds (`alm/bond_portfolio.rs`, `BondHolding`)
Supports three cash-flow structures (configured via reinvestment R4 or loaded
from holdings):
- **Bullet (default):** Fixed semiannual coupon accrued monthly (`1/6` per
  month) with par returned at maturity (`remaining_months == 0`).
- **Floating-rate (`floating { reset_interval_months }`):** Coupon periodically
  resets to the scenario short rate plus locked purchase margin.
- **PIK toggle (`pik { fraction, rate_trigger }`):** Capitalizes the configured
  coupon fraction into par balance when triggered (cash timing only; book
  earned rate unchanged; bullet and floating bonds only).
- **AG 53 purchase bookkeeping:** Each reinvested bond records
  `purchase_spread`, `purchase_month`, `default_charge`, and `expense_charge`;
  `earned_rate()` nets per-holding default and investment-expense charges.
- **Mark-to-market:** Repriced as the present value of remaining coupon and
  principal cash flows discounted at the current `YieldCurve` plus valuation
  spread (spread-table curve with fallback to `purchase_spread`).

### Mortgage-Backed Securities & Amortizing Credit (`alm/mbs.rs`, `MbsHolding`)
Monthly amortizing pools with coupled prepayment and credit-loss modeling:

- **Prepayment (`PrepaymentModel`):**
  $$\text{CPR} = \min\Bigl(\text{max CPR},\; \text{base CPR}(\text{age}, \text{PSA}) \times \text{refi incentive}(\text{WAC}, y_{\text{ref}}) \times \text{burnout}\Bigr)$$
  - *Base CPR:* Standard PSA linear ramp (`0.2%/month` for months 1–30, then
    `6%` annualized plateau at `100 PSA`, scaled by `psa_speed`).
  - *Refinancing incentive:* S-curve driven by the spread between pool coupon
    (WAC) and the scenario reference tenor (`refi_rate_tenor`, default 120m
    Treasury), with configurable `refi_sensitivity`.
  - *Burnout:* Decays prepayment responsiveness as `cumulative_prepaid_pct`
    grows (`burnout_rate`, default `0.5`).
  - Converted to Single-Month Mortality via $\text{SMM} = 1 - (1 - \text{CPR})^{1/12}$.
- **Default & Loss (`DefaultModel`, optional — `None` for agency MBS):**
  - Conditional Default Rate (CDR) with a linear seasoning ramp (default 36
    months to `base_cdr` plateau), Loss Given Default (LGD) severity, and
    queued `pending_recoveries` paid after a configurable recovery lag.
  - **AG 53 double-count guard (R4):** For reinvested amortizing private credit,
    `DefaultModel` is derived from the asset class's AG 53 `p_default` /
    `recovery`, and `MbsHolding.default_charge` is pinned to `0.0` so credit
    losses are not deducted twice (once in cash flows and again in earned rate).

### Interest Rate Swaps (`alm/swap.rs`, `IrsHolding`)
- Supports `SwapDirection` (pay-fixed / receive-fixed) over a configurable
  `FloatingRateIndex`.
- `step_month()` resets the floating leg from the scenario curve and produces a
  `SwapMonthlySettlement` (net cash settlement entering the portfolio cash
  account).
- `mark_to_market(&YieldCurve)` prices the net PV of fixed vs. implied floating
  legs; `dv01(&YieldCurve)` computes dollar value of a 1 bp parallel curve
  shift.

### Policy Loans (`alm/policy_loan.rs`)
Aggregate policyholder loan balances are carried on `AssetPortfolio` as a
company asset alongside bonds, MBS, swaps, and cash, and are excluded from the
invested-asset earned-rate base (`earned_rate()`).

---

## 3. Yield Curves and Credit Spreads (`alm/yield_curve.rs`, `alm/credit_spread.rs`)

- **`YieldCurve`:** Stores par rates at discrete tenors (built-in baseline
  `YieldCurve::treasury_20251231()`) and interpolates log-linearly on discount
  factors with flat end extrapolation.
- **`CreditSpreadTable`:** Loaded from CSV (`Rating,Asset_Class,Tenor_Months,Spread`),
  interpolating linearly by tenor within each `(NaicRating, Asset_Class)` pair
  with flat end extrapolation.
- **`GradedCreditSpreads`:** Grades current spreads toward an ultimate spread
  table over a configurable horizon via `GradingMethod` (linear horizon or
  exponential mean reversion).
- **Scenario-spliced private spreads (R3):** For reinvested private asset
  classes, purchase spread at month $t$ splices onto scenario public corporate
  spread moves via `entry_spread + beta * (S_t - S_0)` clamped to
  `[spread_floor, spread_cap]`.

---

## 4. Duration, Key-Rate Duration, and Hedge-Gap Analytics (`alm/duration.rs`)

*(Note: the unwired `alm/waterfall.rs` and `alm/valuation.rs` OAS prototypes were
retired to Planned Future Functionality — see
[`deferred_decisions.md`](../planning/deferred_decisions.md), recoverable from
commit `e7985d4e`.)*

### ALM Duration, Key-Rate Duration, and Hedge-Gap Analytics (`alm/duration.rs`)
Specs: [`spec/asset-effective-duration/`](../../spec/asset-effective-duration/),
[`spec/asset-key-rate-duration/`](../../spec/asset-key-rate-duration/),
[`spec/key-rate-duration/`](../../spec/key-rate-duration/),
[`spec/stochastic-effective-duration/`](../../spec/stochastic-effective-duration/),
[`spec/stochastic-liability-duration/`](../../spec/stochastic-liability-duration/).

- **Asset duration:** Market-value-weighted Macaulay duration across bonds plus
  WAL proxy on MBS, plus parallel effective duration and tenor-by-tenor Key
  Rate Durations (KRD) via curve bumps (`EffectiveDurationConfig`,
  `KeyRateConfig`).
- **Liability duration:**
  - Best-estimate inner-loop Macaulay duration accumulated on cash-flow
    prospective reserves (`Σ t · CF · v^t`, PV-weighted across policies by
    `LiabilityDurationAccumulator`), feeding R6 dynamic duration-targeting
    reinvestment tilts (`asset_duration` vs. `liability_duration`).
  - Stochastic effective duration and stochastic liability duration passes
    (`StochasticDurationConfig`, `DurationStatistic`) measuring rate
    sensitivity across multi-scenario runs with hedge-gap diagnostics.
