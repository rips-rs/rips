-- ISWL per policy-month (spec/iswl REQ-306, T-205).
--
--   premium_from_fund      the part of `premium` an ISWL fund paid under the
--                          premium offset (vanishing premium), pool-level,
--                          as `premium` is. A transfer out of the fund, not
--                          cash. From MonthlyPeriod.premium_from_fund.
--   guaranteed_cash_value  ISWL's guaranteed cash value per policy in force
--                          (a rate, as death_benefit is); the surrender value
--                          is max(GCV, fund). From
--                          MonthlyPeriod.guaranteed_cash_value.
--
-- The fund itself is bom_account_value / eom_account_value, its COI and loads
-- coi_charge / expense_charges, and the charges a negative fund could not
-- recognize coi_charge_shortfall / expense_charges_shortfall (migration 31).
--
-- Zero for every other product. ADD COLUMN is metadata-only: rows written
-- before this migration read 0 with no part rewrite, which is correct for
-- them — no ISWL product existed.

ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS premium_from_fund Float64 DEFAULT 0
        COMMENT 'ISWL: part of premium paid by the fund under the premium offset (pool-level); 0 otherwise'
        AFTER premium,
    ADD COLUMN IF NOT EXISTS guaranteed_cash_value Float64 DEFAULT 0
        COMMENT 'ISWL: guaranteed cash value per policy in force; 0 for other products'
        AFTER surrender_value;
