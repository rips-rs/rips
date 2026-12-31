-- ClickHouse Migration: Per-run, per-month, per-account roll-up
--
-- Plan 5 follow-through that captures the demoted Plan 4's intent:
-- pre-aggregate `projection_transactions` per (run_id, month_start,
-- account_code, account_type) on insert via a SummingMergeTree
-- materialized view. The Go-side ledger aggregator reads this MV
-- instead of running GROUP BY on the raw projection_transactions
-- table at request time. Same result, less work per request.
--
-- Volumes today:
--   projection_transactions:  ~1.5K rows per 1K-policy / 6-month run
--                             (i.e. ~3 transactions per policy-month)
--   v_run_account_monthly:    bounded by chart-of-accounts × months
--                             — a few hundred rows per run regardless
--                             of policy count
--
-- POPULATE backfills from rows already in projection_transactions so
-- this migration is safe to apply after runs have already written the
-- base table. The backfill walks the entire base table once; runtime
-- for current data sizes is sub-second.
--
-- Column mapping:
--   sum(debit)   → total_debit   (Decimal(38, 4) preserved)
--   sum(credit)  → total_credit
--   account_type — Enum8 cast to Int8 to match the Go reader's
--                  Decimal-by-byte expectation
--
-- Cleanup: PARTITION BY projection_run_id matches the rest of the
-- tracestore migrations; rips-prune drops by partition for O(1)
-- per-run wipe.
--
-- Read pattern: SELECT … sum(total_debit) … GROUP BY … because
-- SummingMergeTree merges are background-asynchronous; the GROUP BY
-- at read time guarantees a consistent answer regardless of merge
-- state.

CREATE MATERIALIZED VIEW IF NOT EXISTS v_run_account_monthly
ENGINE = SummingMergeTree()
ORDER BY (projection_run_id, month_start, account_code, account_type)
PARTITION BY projection_run_id
TTL insert_time + INTERVAL 3 MONTH DELETE
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1
POPULATE AS
SELECT
    projection_run_id,
    toStartOfMonth(projection_date) AS month_start,
    account_code,
    toInt8(account_type)  AS account_type,
    sum(debit)            AS total_debit,
    sum(credit)           AS total_credit,
    now()                 AS insert_time
FROM projection_transactions
GROUP BY projection_run_id, month_start, account_code, account_type;
