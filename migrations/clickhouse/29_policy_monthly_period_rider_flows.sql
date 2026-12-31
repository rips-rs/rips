-- spec/glwb-rider PR-1 (2026-09-17): the rider flows, per policy-month.
--
-- Three quantities the period gained when the rider fee left `expense_charges`:
--
--   gmdb_fee      the GMDB rider fee, charged on the death-benefit base
--   glwb_fee      the GLWB rider fee, charged on the guaranteed withdrawal
--                 balance; zero until the rider computes one
--   glwb_payment  the insurer's own money, paid under the rider once the
--                 account value is gone; zero until then
--
-- `expense_charges` is now M&E and administration only. A row written before
-- this migration carried the GMDB fee inside `expense_charges` and reads zero
-- in `gmdb_fee`; rows written after it split the two, which is why the change
-- is a column addition and not a backfill — the earlier rows are not wrong
-- about their own total, only less decomposed.
--
-- They are stored rather than named deliberately-absent because a rider fee is
-- per-policy money that a reserve for the guarantee will ask about by policy,
-- and because a payment made when the account value is zero is invisible
-- anywhere else: no charge, no withdrawal, no account-value movement records it.

ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS gmdb_fee Float64 DEFAULT 0 AFTER expense_charges,
    ADD COLUMN IF NOT EXISTS glwb_fee Float64 DEFAULT 0 AFTER gmdb_fee,
    ADD COLUMN IF NOT EXISTS glwb_payment Float64 DEFAULT 0 AFTER glwb_fee;
