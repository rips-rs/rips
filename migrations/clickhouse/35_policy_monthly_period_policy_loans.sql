-- Whole-life policy loans per policy-month (spec/policy-loans D-9, T-207).
--
-- Six money items from MonthlyPeriod (loan_advanced, loan_repaid, the three
-- loan_released_at_* and loan_loss), and the loan's detail from
-- MonthlyPeriod.policy_loan flattened into loan_* columns. loan_balance,
-- loan_interest and overloan already exist (UL's) and are reused with the same
-- meaning (REQ-507). Zero for every policy without a whole-life loan.
-- ADD COLUMN is metadata-only: rows written before this migration read 0 with
-- no part rewrite, which is correct, since no whole-life loan predates it.

ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS loan_advanced Float64 DEFAULT 0
        COMMENT 'whole-life loan: advances, cash out to the loan asset, pool-level; 0 otherwise'
        AFTER par_wl_dividend_liability,
    ADD COLUMN IF NOT EXISTS loan_repaid Float64 DEFAULT 0
        COMMENT 'whole-life loan: repayments, cash in, pool-level; 0 otherwise'
        AFTER loan_advanced,
    ADD COLUMN IF NOT EXISTS loan_released_at_death Float64 DEFAULT 0
        COMMENT 'whole-life loan: the loan settled out of death claims, pool-level; 0 otherwise'
        AFTER loan_repaid,
    ADD COLUMN IF NOT EXISTS loan_released_at_surrender Float64 DEFAULT 0
        COMMENT 'whole-life loan: the loan settled out of surrenders, including an overloan, pool-level; 0 otherwise'
        AFTER loan_released_at_death,
    ADD COLUMN IF NOT EXISTS loan_released_at_maturity Float64 DEFAULT 0
        COMMENT 'whole-life loan: the loan settled out of the maturity benefit, pool-level; 0 otherwise'
        AFTER loan_released_at_surrender,
    ADD COLUMN IF NOT EXISTS loan_loss Float64 DEFAULT 0
        COMMENT 'whole-life loan: the loan a benefit was too small to settle, pool-level; 0 otherwise'
        AFTER loan_released_at_maturity,
    ADD COLUMN IF NOT EXISTS loan_principal Float64 DEFAULT 0
        COMMENT 'whole-life loan: principal after the month, per policy; 0 otherwise'
        AFTER loan_loss,
    ADD COLUMN IF NOT EXISTS loan_capitalised_interest Float64 DEFAULT 0
        COMMENT 'whole-life loan: interest capitalised at past anniversaries, per policy; 0 otherwise'
        AFTER loan_principal,
    ADD COLUMN IF NOT EXISTS loan_accrued_interest Float64 DEFAULT 0
        COMMENT 'whole-life loan: interest accrued since the last anniversary, per policy; 0 otherwise'
        AFTER loan_capitalised_interest,
    ADD COLUMN IF NOT EXISTS loan_value Float64 DEFAULT 0
        COMMENT 'whole-life loan: the loan value this month, per policy; 0 otherwise'
        AFTER loan_accrued_interest,
    ADD COLUMN IF NOT EXISTS loan_target Float64 DEFAULT 0
        COMMENT 'whole-life loan: the target principal this month, per policy; 0 otherwise'
        AFTER loan_value,
    ADD COLUMN IF NOT EXISTS loan_overloan_surrender_benefit Float64 DEFAULT 0
        COMMENT 'whole-life loan: the surrender value an overloan paid, pool-level, inside surrender_benefits; 0 otherwise'
        AFTER loan_target;
