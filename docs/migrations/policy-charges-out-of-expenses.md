# Migration: UL policy charges leave the expense line (2026-09-12)

## What changed

`BlockCashFlows.expenses_paid` carried two unrelated things: the block overhead
configured through `BlockAdjustments::expense_adjustments`, and the sum of the
per-policy UL charges deducted from account value (COI, expense charges,
premium and unit loads).

It now carries **overhead alone**. The charges moved to a new field,
`policy_charges_deducted`.

A charge deducted from a policyholder's account value is not a company expense
on either basis:

- **Statutory** sees neither revenue nor a benefit — premium in, benefits out
  and the reserve change are the summary-of-operations lines (SSAP No. 51R ¶5
  with ¶35).
- **GAAP** sees *revenue* — for universal life-type contracts "revenue … shall
  represent amounts assessed against policyholders" (ASC 944-605-25-5).

Booking it as a company expense was therefore wrong in both directions at once.

## What you will see move

**The general-and-administrative account (X5040) falls.** It previously received
overhead plus the whole of the policy charges; it now receives overhead only. In
the `full_portfolio_test.json` ledger baseline this is the entire line: that
configuration declares no `block_adjustments`, so its X5040 total of 573,726.02
against 1,932,628.06 of premium — **29.7%** — was 100% misclassified charges. The
account now posts nothing at all and drops out of the baseline, and the cash
account's credit total falls by the same amount.

**`block_liability_monthly.total_expenses` falls** by the charges, which now
appear in the new `total_policy_charges` column (ClickHouse migration 18).

**The `block_month_result` progress event** gains `policy_charges_deducted`.
`expenses_paid` on that event falls correspondingly, so any dashboard or
consumer summing it as "expenses" — `rips-server` does, on the job detail page —
now shows a correct figure where it previously overstated by the charge income.

## What did *not* move

**`net_cash_flow` is unchanged, and so is every projected number.** The identity
is still

```
net = premiums − claims − surrenders − maturities − expenses − policy charges
```

with the charge term simply named. The asset march, earned rates, reserves and
every golden other than the ledger baseline are byte-identical. This was
deliberate: the charges are still drained from the portfolio, because the
company's own attributable expenses are **not projected at all** (the
`ExpenseItem` rows are `warn_schema_only`). Removing the charge term without
putting real expense in its place would make the model assume the company
spends nothing, which is further from the truth than the proxy it replaces.
See [`../architecture/value_capture.md`](../architecture/value_capture.md) for
the sequencing.

## Reading data written before the change

Rows in `block_liability_monthly` written before migration 18 have
`total_expenses = overhead + charges` and `total_policy_charges = 0`. **An old
row cannot be split after the fact** — the two components were summed before
they were stored, and nothing retains the split.

That is the concrete case for emitting components rather than totals: the
information was computed on every projection and discarded at the ledger
boundary, and no amount of later work recovers it for a run that has already
happened.

To compare across the boundary, use `total_expenses + total_policy_charges`,
which is the old `total_expenses` on both sides.

## If you need the old behaviour

There is no flag. The previous behaviour posted a revenue item to an expense
account; it is a defect, not a configuration.

## The view was missed, and fixed later

This migration corrected `block_liability_monthly`, the table. It did not touch
`v_block_liability_monthly`, the materialized view over `policy_monthly_period`,
which went on computing `sum(expense_charges) AS total_expenses` — the same
mislabel, in a second place, for a further day.

Migration 22 applies the vocabulary here to the view: the charges become
`total_policy_charges`, and `total_expenses` is not kept on the view under any
meaning, because the view's source holds no block-level overhead for that name
to point at.

So `total_expenses` now means one thing in one place: block overhead, on
`block_liability_monthly`.
