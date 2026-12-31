-- ISWL fund ledger legs per policy-month (spec/iswl T-301, actuary 2026-11-03).
--
--   premium_to_fund           the gross premium an ISWL fund was credited with,
--                             pool-level, before its loads and COI; includes a
--                             premium the fund itself paid. From
--                             MonthlyPeriod.premium_to_fund.
--   uncollected_fund_charges  the signed change in the charges an ISWL fund
--                             was assessed and could not recognise as income
--                             (REQ-106): the month's COI and load excess, less
--                             the negative fund dying and lapsing policies
--                             take with them. Pool-level. From
--                             MonthlyPeriod.uncollected_fund_charges.
--
-- With these the ledger's side fund account (20214010) holds the fund. Zero
-- for every other product. ADD COLUMN is metadata-only: rows written before
-- this migration read 0 with no part rewrite. That is correct for non-ISWL
-- rows, and for ISWL rows written by PR-2 builds it is merely unavoidable.

ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS premium_to_fund Float64 DEFAULT 0
        COMMENT 'ISWL: gross premium credited to the fund (pool-level); 0 otherwise'
        AFTER premium_from_fund,
    ADD COLUMN IF NOT EXISTS uncollected_fund_charges Float64 DEFAULT 0
        COMMENT 'ISWL: signed change in charges the fund could not recognise as income (pool-level); 0 otherwise'
        AFTER premium_to_fund;
