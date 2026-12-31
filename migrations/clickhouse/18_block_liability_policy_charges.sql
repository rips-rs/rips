-- ClickHouse Migration 18: separate UL policy charges from company expenses
-- on block_liability_monthly.
--
-- `total_expenses` carried two different things until 2026-09-12: the block
-- overhead configured through BlockAdjustments::expense_adjustments, and the
-- sum of the per-policy UL charges deducted from account value (COI, expense
-- charges, loads). The second is not a company expense on either basis --
-- statutory sees neither revenue nor benefit (SSAP 51R), GAAP sees revenue
-- (ASC 944-605-25-5) -- so a column named `total_expenses` holding both
-- overstated expense by the whole of the charge income.
--
-- `total_expenses` now carries overhead alone. The charges move to their own
-- column rather than being dropped: a component the projection already
-- computes must not be collapsed into a total it is not part of, or a GAAP
-- presentation can never be built without re-running history. See
-- docs/architecture/value_capture.md.
--
-- READING DATA ACROSS THE CHANGE: rows written before this migration have
-- total_expenses = overhead + charges and total_policy_charges = 0. Rows
-- written after have them separated. There is no way to split an old row
-- after the fact, which is the point. See
-- docs/migrations/policy-charges-out-of-expenses.md.
--
-- IF NOT EXISTS keeps the migration re-runnable.

ALTER TABLE block_liability_monthly
    ADD COLUMN IF NOT EXISTS total_policy_charges Float64 DEFAULT 0 AFTER total_expenses;
