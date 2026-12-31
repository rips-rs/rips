# Policy loans on the whole-life families

A loan against a whole-life policy's cash value, for plain whole life, ISWL
([iswl.md](iswl.md)) and par WL ([par_wl.md](par_wl.md)). Spec:
[spec/policy-loans/](../../spec/policy-loans/). Plain whole life has no
product page of its own; this one covers its loans too. UL's loan is a
different mechanism, `flexible-engine/src/loans.rs`. Since `spec/ul-loans`
(#261) it is cash-settled and posts through the same items, settled the same
way, to UL's own accounts. See
[universal_life.md](universal_life.md#policy-loans).

The loan is a component on the policy-month driver
([ADR-005](../design/adrs/005_policy_month_driver.md)):
`actuarial-math/src/policy_month/loan.rs`. `Loaned<F>` wraps any whole-life
family, which tells the loan its security through the `Collateral` trait.
A product that offers no loans is stepped as the bare family, so it runs
exactly the code it ran before.

## Offering loans

Declaring `loan_rate` in `[products.<CODE>.params]` offers loans. A product
without it offers none.

| `params` key | Meaning |
|---|---|
| `loan_rate` | The fixed annual loan rate, in [0, 1). Interest compounds monthly at `(1 + i)^(1/12) − 1` on the whole balance and is capitalised at each anniversary. None of it is paid in cash. |
| `loaned_fund_spread` | ISWL only, and required with `loan_rate`. The loaned part of the fund is credited at `max(loan_rate − spread, guaranteed_rate)` (O-9). |

The load fails, naming the product and the parameter, when:
- a rate is outside [0, 1);
- ISWL's spread is missing or negative;
- the spread is declared on any other kind;
- `loan_rate` is declared on a term product.

A block that holds UL together with a whole-life product that offers loans is
refused, naming the block (DQ-7). The loan memo is a block total, so it could
post to only one of them.

## Inforce columns

Read by name from the CSV. The same columns come from `inforce_policies`
(rips-server migration 013), where NULL means blank.

| Column | Meaning |
|---|---|
| `loan_balance` | The principal plus the interest capitalised at past anniversaries, per policy. The opening balance is all principal for the first month's reset (Q-1). |
| `loan_accrued_interest` | Interest since the last anniversary, per policy. Blank means 0. |
| `loan_rate`, `loaned_fund_spread` | The policy's own terms. Stated in full, they replace the product's: the rate for WL and par WL, both values for ISWL. A row that states some of them and not all is refused (REQ-105). |

A loan, or loan terms, on a product that offers no loans is refused, naming
the policy. New business opens with a zero loan.

## Utilization

The best-estimate bundle's `[behavior.loans] utilization` is the share of the
security the principal is reset to each month (REQ-504). Its `sizing` and
`repayment` fields are optional and unread. An absent section means 0: there
is no reset, and an opening loan accrues and capitalises untouched (REQ-206).

**Each month:**
1. At an anniversary, the accrued interest is capitalised.
2. Interest accrues for the month.
3. If one more month's interest would take the balance past the security,
   the policy **overloans** on notice (Q-7).
4. Otherwise the reset runs. The principal moves to `u × security`:
   - an advance stops at the loan value, `security / (1 + i_m)^n` with
     `n = max(12 − m, 3)` (DQ-3);
   - a repayment brings the principal down to the target.

The security is the surrender value plus whatever is paid beside it (par WL's
deposits). With a utilization above zero the reset holds the principal near
`u × security`, so an overloan comes only from loans that are not reset.

## Cash, benefits and the overloan

- **Cash.** An advance is cash out and a repayment cash in (O-3). Interest is
  capitalised, not cash.
- **Benefits.** A death, surrender or maturity is reported gross. The loan it
  settles comes back beside it, and a loan the benefit could not settle is a
  loss (Q-2). Together they make the cash paid.
- **The overloan.** It pays as a surrender, ending through `Expires` with no
  change to the driver (DQ-1):
  - its gross surrender value is inside `surrender_benefits`;
  - the loan it settles is in `loan_released_at_surrender`;
  - the family's own balance (ISWL's fund, par WL's deposits) is in its
    at-lapse field;
  - `overloan` marks the month.

  The policyholder nets nothing.
- **Reserve and dividend.** The statutory reserve is held gross of the loan
  (REQ-601). Par WL's dividend ignores it (non-direct recognition, O-10).

## Period fields

| Field | Kind |
|---|---|
| `loan_balance`, `loan_interest`, `overloan` | UL's fields, reused. For these families they are pool-level; UL fills them per policy (D-9). |
| `loan_advanced`, `loan_repaid`, `loan_released_at_death` / `_surrender` / `_maturity`, `loan_loss` | Items, counterpart cash, pool-level. |
| `policy_loan` (boxed): principal, capitalised interest, accrued interest, loan value, target | State, per policy. Stored as `loan_*` columns in `policy_monthly_period` (ClickHouse migration 35). |
| `policy_loan.overloan_surrender_benefit` | The part of `surrender_benefits` an overloan paid, pool-level. |

## Accounts

One set for the three families (actuary, 2026-11-06), beside UL's
`30112500` / `30412540` / `30612500`. See
[chart_of_accounts.md](../architecture/chart_of_accounts.md).

| Account | Posts |
|---|---|
| `20112500` Policy Loans - Whole Life | The section's `policy_loan`. DR an advance, CR a repayment or a loan a benefit settled. |
| `20412540` Policy Loan Interest Income - Whole Life | `loan_interest`: DR `20112500` / CR here. |
| `20412500` Policy Loans Opening Balance - Whole Life | `loan_opening` on the block's first row: DR `20112500` / CR here, by the loans in force at the extract. |
| `20512500` Loss on Policy Loans - Whole Life | `loan_loss`: DR here / CR cash. |
| `20612500` Memo - Policy Loan Balance - Whole Life | `memo_policy_loan_balance`, against `00619590`. |

The loan asset is an invested asset, excluded from the earned rate
(`earned_rate_excludes_policy_loans`). Its running balance equals the loans
in force from the first row (REQ-703).

## Demonstration

`WL_20PAY_LOAN`, `ISWL_NP_LOAN` and `PAR_WL_DEMO_LOAN` are loan variants of
the three demonstration products, as new sections, so the originals and their
gate cases do not move. The config is `data/configs/policy_loans_block.json`,
with inforce file `data/inforce/policy_loans_policies.csv`.

- **WL and ISWL** read `whole_life_loans_best_estimate_2025Q1` (u = 0.25). They cover:
  - new business that borrows once it has a cash value;
  - loans above and below their targets;
  - accrued interest at the extract;
  - policy-level terms.
- **Par WL** keeps the original basis, which states no utilization. Its loans
  accrue untouched, and policy 9602 overloans in month 6.

The block is the ledger gate's ninth case
(`tests/golden/alm_ledger_baseline_policy_loans.tsv`).

## Not built

- Automatic premium loans, ETI and RPU (O-4).
- Variable and preferred loan rates (O-5).
- Direct recognition for par WL (O-10).
- A block mixing UL and whole-life loans: refused rather than split (DQ-7).
- VM-20 for loans, the loan asset's credit risk, and non-admitted balances.
