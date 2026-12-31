# Interest-sensitive whole life (ISWL)

A fixed-premium whole-life contract with a guaranteed cash value and a side
fund credited at a current rate. Spec: [spec/iswl/](../../spec/iswl/). It is the
second family on the policy-month driver
([ADR-005](../design/adrs/005_policy_month_driver.md)) and projects on the
block path only (`rips-engine run`).

## Declaring a product

A `[products.<CODE>]` section with `kind = "iswl"` in
`config/product_mappings.toml`. The inforce `product_id` is the code.

| `params` key | Meaning |
|---|---|
| `premium_years` | Years the premium is payable; `100` is life pay. |
| `cash_value_factors` | Guaranteed cash value per unit of face, by policy year. Beyond the list it is zero. |
| `guaranteed_rate` | Annual rate the fund is never credited below. |
| `coi_rates` | Rate table (or table set by `Gender` / `Risk_Class`) keyed `[Issue_Age, Policy_Year]`. Every year to the limiting age must be present. |
| `coi_rate_basis` | `"annual"` or `"monthly"`: what the table states, per 1,000 of amount at risk. |
| `coi_mode` | `"monthly"`, or `"modal"`: taken with each premium for the months it covers, and monthly once the premium period ends. |
| `load_design` | `"net_premium"` or `"ul_like"`. |
| `net_premium_per_unit` | With `net_premium`: a table keyed `[Issue_Age]`, the annual net premium per 1,000 of face. The premium less it is the load. |
| `percent_of_premium`, `per_unit`, `flat_fee` | With `ul_like`: the loads, each taken with each premium in proportion to the payment (`per_unit` and `flat_fee` are annual). Each is optional. |

The section also names its `[[products.<CODE>.valuation_bases]]`: `statutory`
gives the CRVM basis, as for whole life.

Under `net_premium` the COI is unrated. A substandard policy pays a higher
premium against the same net premium, so the extra is load and never reaches
the fund. Under `ul_like` the COI is rated, and the block refuses underwriting
adjustments rather than ignore them.

## Inforce columns

| Column | Meaning |
|---|---|
| `fund_value` | The fund per policy at the valuation date. Zero for new business. |
| `premium_offset` | `true` when the policy has elected the premium offset. The fund then pays a premium in full whenever it is at least the GCV. |

Either column on a non-ISWL row is refused. The database inforce source does
not carry them yet, so it loads a zero fund and no election.

## The month and the reserve

The fund takes the premium (or pays it, under the offset), less loads, then the
COI on the amount at risk, then interest on a positive fund at
`max(current, guaranteed)`. A negative fund continues. In a month it ends
negative, its charge income is capped at what the month brought in: the fund
it started with, if positive, plus the premium the policyholder paid (a
premium the fund paid is already in the starting fund). Loads are covered
first, and the charges above the cap are not income. Once a fund is negative
the cap is the premium.

What the cap keeps out of income is owed by the fund. A later month that brings
in more than its own charges pays it down, and what it pays is income
(`charges_collected`, posted as `uncollectable_charges_collected`, as UL's
catch-up is). That happens under a non-monthly premium with a monthly COI: the
fund can dip below zero between premiums and the next premium restores it. The
excess less the collections is what the fund owes, every month.

The statutory reserve is `max(CRVM × face, GCV, fund) × inforce`, with CRVM on
the guaranteed benefits at r = 1.

## Accounts

Whole-life family. Three balances sit side by side, so which one governs reads
off the ledger:

| Account | Holds |
|---|---|
| `20214000` | the statutory reserve, on its full monthly change through `ReserveChange` |
| `20214010` | the side fund, negative included: the opening fund and the gross premium in from `20514011`; COI `20417541`, loads `20417542`, releases `20514010` and the fund-paid premium (DR here / CR cash) out; interest `20517540` in; the charges the cap keeps out of income to `20214090` |
| `20614000` | memo: the fund in force, floored at zero as a credited balance |
| `20616530` | memo: the guaranteed cash value in force |
| `20214090` | what the negative funds owe: the cap's excess in, collections and a negative fund leaving with a terminating life out. A negative fund carried in at the valuation date opens here. |
| `20417545` | income: what a later premium collects of `20214090` |
| `20616020` | memo: insurance in force |
| `20616531` | memo: surrender value in force, max(GCV, fund) |

See [chart_of_accounts.md](../architecture/chart_of_accounts.md).

## The demonstration products

`ISWL_NP` (net-premium loads, monthly COI) and `ISWL_UL` (UL-like loads, modal
COI), both life pay on the `coi` manual with fixture schedules.
`data/configs/iswl_block.json` runs them as the seventh ledger-gate case.

## Policy loans

An ISWL product offers loans by declaring `loan_rate` with
`loaned_fund_spread`. The loaned part of the fund is credited at the loan
rate less the spread, floored at the guarantee; the rest at the current
rate. See [policy_loans.md](policy_loans.md). `ISWL_NP_LOAN` is the
demonstration.
