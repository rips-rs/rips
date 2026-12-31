-- Par WL per policy-month (spec/par-wl D-11, REQ-507).
--
-- Five money items from MonthlyPeriod (dividend_paid_cash, dividend_to_deposit,
-- dividend_to_pua, dividend_to_oyt, deposit_paid), and par WL's detail from
-- MonthlyPeriod.par_wl flattened into par_wl_* columns. Zero for every other
-- product. ADD COLUMN is metadata-only: rows written before this migration read
-- 0 with no part rewrite, which is correct, since no par WL row predates it.

ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS dividend_paid_cash Float64 DEFAULT 0
        COMMENT 'par WL: dividends paid in cash (anniversary cash share, pro-rata at death, final at maturity), pool-level; 0 otherwise'
        AFTER uncollected_fund_charges,
    ADD COLUMN IF NOT EXISTS dividend_to_deposit Float64 DEFAULT 0
        COMMENT 'par WL: dividends applied to the premium-reduction and accumulate deposits, pool-level; 0 otherwise'
        AFTER dividend_paid_cash,
    ADD COLUMN IF NOT EXISTS dividend_to_pua Float64 DEFAULT 0
        COMMENT 'par WL: dividends applied to paid-up additions, pool-level; 0 otherwise'
        AFTER dividend_to_deposit,
    ADD COLUMN IF NOT EXISTS dividend_to_oyt Float64 DEFAULT 0
        COMMENT 'par WL: dividends applied to one-year term, pool-level; 0 otherwise'
        AFTER dividend_to_pua,
    ADD COLUMN IF NOT EXISTS deposit_paid Float64 DEFAULT 0
        COMMENT 'par WL: deposits paid out with deaths, surrenders and maturity, pool-level; 0 otherwise'
        AFTER dividend_to_oyt,
    ADD COLUMN IF NOT EXISTS par_wl_dividend_cash_at_anniversary Float64 DEFAULT 0
        COMMENT 'par WL: the cash share paid at the anniversary, pool-level; 0 otherwise'
        AFTER deposit_paid,
    ADD COLUMN IF NOT EXISTS par_wl_dividend_at_death Float64 DEFAULT 0
        COMMENT 'par WL: the pro-rata dividend to deaths (REQ-406), pool-level; 0 otherwise'
        AFTER par_wl_dividend_cash_at_anniversary,
    ADD COLUMN IF NOT EXISTS par_wl_dividend_at_maturity Float64 DEFAULT 0
        COMMENT 'par WL: the final dividend at maturity (REQ-404), pool-level; 0 otherwise'
        AFTER par_wl_dividend_at_death,
    ADD COLUMN IF NOT EXISTS par_wl_dividend_to_premium_reduction Float64 DEFAULT 0
        COMMENT 'par WL: the premium-reduction share, pool-level; 0 otherwise'
        AFTER par_wl_dividend_at_maturity,
    ADD COLUMN IF NOT EXISTS par_wl_dividend_to_accumulate Float64 DEFAULT 0
        COMMENT 'par WL: the accumulate share, pool-level; 0 otherwise'
        AFTER par_wl_dividend_to_premium_reduction,
    ADD COLUMN IF NOT EXISTS par_wl_deposit_paid_at_death Float64 DEFAULT 0
        COMMENT 'par WL: deposits paid with deaths, pool-level; 0 otherwise'
        AFTER par_wl_dividend_to_accumulate,
    ADD COLUMN IF NOT EXISTS par_wl_deposit_paid_at_lapse Float64 DEFAULT 0
        COMMENT 'par WL: deposits paid with surrenders, pool-level; 0 otherwise'
        AFTER par_wl_deposit_paid_at_death,
    ADD COLUMN IF NOT EXISTS par_wl_deposit_paid_at_maturity Float64 DEFAULT 0
        COMMENT 'par WL: deposits paid at maturity, pool-level; 0 otherwise'
        AFTER par_wl_deposit_paid_at_lapse,
    ADD COLUMN IF NOT EXISTS par_wl_pua_face_bought Float64 DEFAULT 0
        COMMENT 'par WL: PUA face bought (memo quantity), pool-level; 0 otherwise'
        AFTER par_wl_deposit_paid_at_maturity,
    ADD COLUMN IF NOT EXISTS par_wl_oyt_bought Float64 DEFAULT 0
        COMMENT 'par WL: one-year term bought (memo quantity), pool-level; 0 otherwise'
        AFTER par_wl_pua_face_bought,
    ADD COLUMN IF NOT EXISTS par_wl_interest_component Float64 DEFAULT 0
        COMMENT 'par WL: the dividend paid, interest component before the floor, pool-level; 0 otherwise'
        AFTER par_wl_oyt_bought,
    ADD COLUMN IF NOT EXISTS par_wl_mortality_component Float64 DEFAULT 0
        COMMENT 'par WL: the dividend paid, mortality component before the floor, pool-level; 0 otherwise'
        AFTER par_wl_interest_component,
    ADD COLUMN IF NOT EXISTS par_wl_expense_component Float64 DEFAULT 0
        COMMENT 'par WL: the dividend paid, expense component before the floor, pool-level; 0 otherwise'
        AFTER par_wl_mortality_component,
    ADD COLUMN IF NOT EXISTS par_wl_interest_component_floored Float64 DEFAULT 0
        COMMENT 'par WL: interest component floored at zero, pool-level; 0 otherwise'
        AFTER par_wl_expense_component,
    ADD COLUMN IF NOT EXISTS par_wl_mortality_component_floored Float64 DEFAULT 0
        COMMENT 'par WL: mortality component floored at zero, pool-level; 0 otherwise'
        AFTER par_wl_interest_component_floored,
    ADD COLUMN IF NOT EXISTS par_wl_expense_component_floored Float64 DEFAULT 0
        COMMENT 'par WL: expense component floored at zero, pool-level; 0 otherwise'
        AFTER par_wl_mortality_component_floored,
    ADD COLUMN IF NOT EXISTS par_wl_expected_expense Float64 DEFAULT 0
        COMMENT 'par WL: the month expense on the dividend bundle (memo), pool-level; 0 otherwise'
        AFTER par_wl_expense_component_floored,
    ADD COLUMN IF NOT EXISTS par_wl_scale_interest_rate Float64 DEFAULT 0
        COMMENT 'par WL: the dividend interest rate taken up (a rate); 0 otherwise'
        AFTER par_wl_expected_expense,
    ADD COLUMN IF NOT EXISTS par_wl_scale_expense_per_unit Float64 DEFAULT 0
        COMMENT 'par WL: the expense component taken up, per unit of face (a rate); 0 otherwise'
        AFTER par_wl_scale_interest_rate,
    ADD COLUMN IF NOT EXISTS par_wl_pua_face_in_force Float64 DEFAULT 0
        COMMENT 'par WL: PUA face in force per policy; 0 otherwise'
        AFTER par_wl_scale_expense_per_unit,
    ADD COLUMN IF NOT EXISTS par_wl_pua_cash_value Float64 DEFAULT 0
        COMMENT 'par WL: PUA cash value per policy; 0 otherwise'
        AFTER par_wl_pua_face_in_force,
    ADD COLUMN IF NOT EXISTS par_wl_oyt_in_force Float64 DEFAULT 0
        COMMENT 'par WL: one-year term in force per policy; 0 otherwise'
        AFTER par_wl_pua_cash_value,
    ADD COLUMN IF NOT EXISTS par_wl_reserve_pua Float64 DEFAULT 0
        COMMENT 'par WL: PUA reserve after the month, in force; 0 otherwise'
        AFTER par_wl_oyt_in_force,
    ADD COLUMN IF NOT EXISTS par_wl_reserve_oyt Float64 DEFAULT 0
        COMMENT 'par WL: OYT reserve after the month, in force; 0 otherwise'
        AFTER par_wl_reserve_pua,
    ADD COLUMN IF NOT EXISTS par_wl_dividend_liability Float64 DEFAULT 0
        COMMENT 'par WL: dividend earned so far this year (REQ-603), in force; 0 otherwise'
        AFTER par_wl_reserve_oyt;
