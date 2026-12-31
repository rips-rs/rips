-- spec/va-rider-extensions Phase 2: GMAB and GMMB rider flows per policy-month.
--
--   gmab_fee                 GMAB rider fee deducted from account value
--   gmmb_fee                 GMMB rider fee deducted from account value
--   gmab_topup               Insurer top-up credited into AV when AV < gmab_base
--                            at GMAB maturity (settles against PolicyLiability)
--   av_released_at_maturity  Account value leaving the policy liability when a
--                            contract matures
--
-- Additive metadata-only ALTER TABLE; historical rows read 0.0.

ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS gmab_fee Float64 DEFAULT 0 AFTER glwb_payment,
    ADD COLUMN IF NOT EXISTS gmmb_fee Float64 DEFAULT 0 AFTER gmab_fee,
    ADD COLUMN IF NOT EXISTS gmab_topup Float64 DEFAULT 0 AFTER gmmb_fee,
    ADD COLUMN IF NOT EXISTS av_released_at_maturity Float64 DEFAULT 0 AFTER av_released_at_lapse;
