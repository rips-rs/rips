-- The two UL loan columns the engine no longer writes get a default
-- (spec/ul-loans Q-1).
--
-- `loan_new_borrowing` and `loan_repayment` were created in migration 05
-- without a DEFAULT. spec/ul-loans retired both fields from MonthlyPeriod and
-- from the ClickhouseMonthlyPeriod row (#267, merged 2026-11-07), intending
-- the columns to stay and new rows to read 0. Without a default, the
-- clickhouse crate refuses any insert that omits a column, so from #267 on,
-- every tracestore write to this table failed: "schema mismatch ... the
-- following non-default columns are missing: loan_new_borrowing,
-- loan_repayment". The ledger was unaffected, since that write is non-fatal,
-- but every run since then lost its per-policy periods.
--
-- MODIFY COLUMN ... DEFAULT changes only the column's metadata: no part is
-- rewritten, and the rows written before #267 keep their values. Rows written
-- from now on read 0, which is correct: UL's advances and repayments are now
-- in loan_advanced / loan_repaid (migration 35).

ALTER TABLE policy_monthly_period
    MODIFY COLUMN loan_new_borrowing Float64 DEFAULT 0
        COMMENT 'retired (spec/ul-loans Q-1): UL advances are in loan_advanced; 0 for rows written since',
    MODIFY COLUMN loan_repayment Float64 DEFAULT 0
        COMMENT 'retired (spec/ul-loans Q-1): UL repayments are in loan_repaid; 0 for rows written since';
