-- ClickHouse Migration 37: 3-month TTL on direction_changes & projection_runs_metadata,
-- and pre-aggregated v_run_subaccount_monthly rollup for trial_balance.go (#299, SRV-7).
--
-- Part 1: 3-month TTL on unpartitioned / non-run-partitioned history tables.
-- Both tables merge rows across runs over time, so `ttl_only_drop_parts = 0`
-- (row-level delete, matching block_diagnostic_counts in migration 26) must be
-- set BEFORE `MODIFY TTL` materializes.
--
-- Part 2: `v_run_subaccount_monthly` — run-partitioned SummingMergeTree rollup
-- modeled on `30_projection_transactions_by_run.sh:130-145` (preserving
-- `v_run_account_monthly`'s sub_account-free key per REQ-206 / REQ-504),
-- keyed by `(projection_run_id, account_code, account_type, sub_account, projection_month)`
-- and storing `count() AS entry_count` so `/runs/{id}/ledger` and
-- `/runs/{id}/ledger/{account}` read pre-aggregated rows with exact entry_count,
-- sub-account, and projection_month fidelity.
--
-- Apply with:
--   clickhouse-client --receive_timeout 3600 --queries-file migrations/clickhouse/37_ttl_and_subaccount_monthly.sql

ALTER TABLE direction_changes
    MODIFY SETTING ttl_only_drop_parts = 0;
ALTER TABLE direction_changes
    MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE;

ALTER TABLE projection_runs_metadata
    MODIFY SETTING ttl_only_drop_parts = 0;
ALTER TABLE projection_runs_metadata
    MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE;

CREATE MATERIALIZED VIEW IF NOT EXISTS v_run_subaccount_monthly
ENGINE = SummingMergeTree
PARTITION BY projection_run_id
ORDER BY (projection_run_id, account_code, account_type, sub_account, projection_month)
TTL insert_time + INTERVAL 3 MONTH DELETE
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1
AS SELECT
    projection_run_id,
    account_code,
    account_type,
    sub_account,
    projection_month,
    count()     AS entry_count,
    sum(debit)  AS total_debit,
    sum(credit) AS total_credit,
    now()       AS insert_time
FROM projection_transactions
GROUP BY projection_run_id, account_code, account_type, sub_account, projection_month;

-- Idempotent backfill for runs already present in projection_transactions,
-- preserving each run's original insert_time TTL age.
INSERT INTO v_run_subaccount_monthly
SELECT
    projection_run_id,
    account_code,
    account_type,
    sub_account,
    projection_month,
    count()                      AS entry_count,
    sum(debit)                   AS total_debit,
    sum(credit)                  AS total_credit,
    toDateTime(min(insert_time)) AS insert_time
FROM projection_transactions
WHERE projection_run_id NOT IN (
    SELECT DISTINCT projection_run_id FROM v_run_subaccount_monthly
)
GROUP BY projection_run_id, account_code, account_type, sub_account, projection_month
SETTINGS max_partitions_per_insert_block = 0;
