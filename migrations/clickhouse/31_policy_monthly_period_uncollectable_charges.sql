-- Uncollectable charges (actuary, 2026-09-29/30), per policy-month.
--
-- Charges assessed against an account value that cannot pay them are
-- uncollectable, not income. The account value keeps the true negative
-- balance (it matches the admin system); what it owes is one pot,
-- max(−AV, 0), not split by charge. These columns say how much of each
-- charge was collected and what the pot did:
--
--   coi_charge_shortfall            assessed COI not collected this month (>= 0)
--   expense_charges_shortfall       the same for premium loads and expense charges
--   uncollectable_charges           the pot outstanding at month end
--   uncollectable_charges_collected the part of the pot a premium collected
--                                   this month, before anything else; posts
--                                   to 30417545
--
-- Collected = assessed − shortfall; that is what posts to the charge-income
-- accounts. A row written before this migration reads zero in all four,
-- which is correct for it: it posted the assessed charge.
--
-- Idempotent: the fourth column was added after the first three had been
-- applied, and re-running the file adds only what is missing.

ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS coi_charge_shortfall Float64 DEFAULT 0 AFTER coi_charge,
    ADD COLUMN IF NOT EXISTS expense_charges_shortfall Float64 DEFAULT 0 AFTER expense_charges,
    ADD COLUMN IF NOT EXISTS uncollectable_charges Float64 DEFAULT 0 AFTER expense_charges_shortfall,
    ADD COLUMN IF NOT EXISTS uncollectable_charges_collected Float64 DEFAULT 0 AFTER uncollectable_charges;
