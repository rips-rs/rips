# Participating whole life (par WL)

Whole life whose dividend is set each calendar year from the company's
experience and applied by the policyholder's election. Spec:
[spec/par-wl/](../../spec/par-wl/). It is the third family on the policy-month
driver ([ADR-005](../design/adrs/005_policy_month_driver.md)), and it projects
on the block path only (`rips-engine run`).

## Declaring a product

Declare a `[products.<CODE>]` section with `kind = "par_wl"` in
`config/product_mappings.toml`. The inforce `product_id` is the code.

| `params` key | Meaning |
|---|---|
| `premium_years` | Years the premium is payable. `100` means life pay. |
| `cash_value_factors` | The guaranteed cash value per unit of face, by policy year. Required. |
| `minimum_accumulation_rate` | The lowest annual rate the deposits are credited at. |

The section names five `[[products.<CODE>.valuation_bases]]`:

| Basis | Used for |
|---|---|
| `best_estimate` | The projection: its mortality, lapse and **actual** expense. |
| `statutory` | The CRVM reserve on the base policy, floored at the GCV. |
| `guaranteed` | The net single premiums that buy paid-up additions and one-year term, and the PUA cash value. |
| `valuation` | The PUA and OYT reserves. |
| `dividend` | The expected basis. Its bundle supplies the dividend's `q` (from `[mortality]`), its `i` (from `[discount] rate`), the **expected** expense (from `[expenses]`) and the `[dividend]` spreads. |

```toml
[dividend]
interest_spread     = 0.0050   # scale interest rate = earned rate − this
accumulation_spread = 0.0100   # deposit rate = earned rate − this, floored at the minimum
```

The load refuses a missing basis, a dividend bundle with no `[dividend]` or
no `[expenses]`, and an expense inflation the month cannot resolve.

A run with a par WL product needs an opening scale book for it,
`RunConfig.par_wl_opening`, keyed by product. It holds the scale most
recently set, the deposit rate, and the calendar year's sums to date:

```json
"par_wl_opening": {
  "PAR_WL_DEMO": {
    "interest_rate": 0.05, "expense_per_unit": 0.0002, "deposit_rate": 0.04,
    "ytd_income": 0.0, "ytd_base": 0.0,
    "ytd_expected_expense": 0.0, "ytd_actual_expense": 0.0
  }
}
```

## Inforce columns

The election and the declared dividend are each stated in full or left out
entirely. A partly stated group is an error.

| Column | Meaning |
|---|---|
| `div_cash`, `div_premium_reduction`, `div_accumulate`, `div_pua`, `div_oyt` | The election: the share of the dividend applied to each option. A split is allowed. The election in force at the extract is held for the projection. |
| `pua_face` | Paid-up additions in force. |
| `div_accumulation` | The accumulate deposit, per policy. |
| `div_pr_deposit` | The premium-reduction deposit, per policy. |
| `oyt_amount` | The one-year term bought at the last anniversary. |
| `div_base_interest`, `div_base_mortality`, `div_base_expense`, `div_pua_interest`, `div_pua_mortality` | The dividend declared for the policy year in force, per unit of face, unfloored. Blank for new business, which works out its first year's dividend in month 1. |

A par WL column on a row with no election is refused.

## The dividend

At each policy anniversary the year's dividend is worked out per unit, for the
base face and for the PUA face separately:
- **Interest:** the scale interest rate less the expected rate, on the
  reserve.
- **Mortality:** the expected rate less the projection's rate, on the amount
  at risk.
- **Expense:** the expected expense less the actual. Each calendar year's
  difference in dollars is divided by the units in force at year end.

Each component is floored at zero, so no dividend is negative. The scale is
set at each calendar year end from that year's earned rate, weighted by the
earning base, and the anniversaries that follow take it up.

The dividend is applied by the election:
- **Cash:** paid out.
- **Premium reduction:** deposited, then drawn modally to pay premiums.
- **Accumulate:** deposited, earning interest.
- **PUA:** buys paid-up additions at the guaranteed net single premium.
- **OYT:** buys one-year term.

Once the policy is paid up, a premium-reduction dividend goes to the deposit.
A death pays a pro-rata dividend for the months of the year through the month
of death. Maturity pays a final dividend. Both deposits are paid out on
death, surrender and maturity. OYT earns no dividend.

The statutory reserve is the base reserve (CRVM, floored at the GCV), plus the
PUA face × `A` on the valuation basis, plus half a year's OYT cost. The
dividend liability is the dividend earned so far this year, `m / 12` of it,
held apart from the reserve.

## Accounts

Whole-life family. CC = 80 is the policyholder-dividend family (actuary,
2026-11-06).

| Account | Holds |
|---|---|
| `00214000` | The statutory reserve (base + PUA + OYT), on its monthly change through `ReserveChange`. |
| `20518000` | Dividends, one account tagged by option: `cash`, `deposit`, `pua`, `oyt`, plus `accrual` for the change in the dividend liability. Dividends incurred are the dividends paid or applied plus that change. |
| `20411003` | Premium bought by dividends applied to PUA or OYT: DR `20518000` / CR here, never cash. |
| `20218000` | The dividend liability: the dividend earned so far this year. |
| `20218010` | The deposits. In: dividends, interest (`20518040`), and the deposits in force on the block's first row (`20514013`). Out: payments (`deposit_paid`) and premium (DR here / CR cash). |
| `00518500` | The actual expense. Acquisition is expensed as incurred, tagged `acquisition`. |
| `20614010`, `20616023` | Memo, levels: the deposits and the PUA face in force. |
| `20616024`, `20616533` | Memo, levels: insurance in force (base + PUA + OYT) and surrender value (GCV + PUA cash value). |
| `20616021`, `20616022` | Memo, flows: PUA face and OYT amount bought. |
| `20618040`–`20618042`, `20618500` | Memo, flows: the anniversary dividend by component (after the floors) and the expected expense. |

The memo flows post each month's amount, so a running balance is the amount to
date. The pro-rata dividends at death and maturity carry no component split,
so the dividends posted exceed the three components by those amounts.

The full per-policy detail, including the unfloored components and the scale
each policy took up, is in `policy_monthly_period` (`par_wl_*` columns,
ClickHouse migration 34).

## Not built

- **Policy loans:** built, in [policy_loans.md](policy_loans.md). The
  dividend ignores a loan (non-direct recognition, O-10).
- **Rated expected mortality:** the block has no rating columns, so it is
  exercised in `actuarial-math` tests only.
- **Other sources:** the database inforce source has no par WL columns, and
  `run-scenarios` is UL only.

## Demonstration

`PAR_WL_DEMO`, `par_wl_dividend_2025Q1`, `data/configs/par_wl_block.json` and
`data/inforce/par_wl_policies.csv`. The eight policies cover new business, an
inforce policy on each option, a split election, and an anniversary in the
first month. The block is the ledger gate's eighth case
(`tests/golden/alm_ledger_baseline_par_wl.tsv`).
