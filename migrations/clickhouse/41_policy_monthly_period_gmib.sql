-- Additive ClickHouse migration for VA GMIB rider fee and living-benefit
-- payment columns (`spec/va-rider-extensions` Phase 3, FR-7).
ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS gmib_fee Float64 DEFAULT 0.0 AFTER gmmb_fee,
    ADD COLUMN IF NOT EXISTS gmib_payment Float64 DEFAULT 0.0 AFTER gmab_topup;
