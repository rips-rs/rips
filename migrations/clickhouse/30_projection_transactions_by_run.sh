#!/bin/bash
# One-off (not run by run_migrations.sh, which applies *.sql only):
# re-partition projections.projection_transactions by run.
#
# Why: it was the one run-scoped table partitioned by
# (toYYYYMM(projection_date), projection_run_id), so every run cost one
# partition per PROJECTED MONTH — 25 for a 24-month run, 241 for a
# 240-month one. On 2026-09-28 it reached 100,161 partitions across 3,066
# runs and ClickHouse refused every insert (TOO_MANY_PARTS, cap 100,000);
# the 3-month TTL (migration 26) bounds age, not count. Every other run
# table is partitioned by run id alone; after this, partitions = runs.
#
# What it does (--execute):
#   1. create projection_transactions_by_run: same columns, indexes, TTL
#      and settings, PARTITION BY projection_run_id
#   2. copy every row (insert_time is copied, so the TTL clock is kept)
#   3. check row count and debit/credit totals match
#   4. drop the materialized view v_run_account_monthly (its roll-ups are
#      rebuilt in step 6 from the base rows)
#   5. swap names: the old table becomes projection_transactions_by_month_old
#   6. recreate v_run_account_monthly on the new table and backfill it
#   7. check the view's totals match the base table
# The old table is KEPT. Remove it after checking, with --drop-old.
#
# The view is dropped before the swap and created after it, so its source
# binding never depends on how ClickHouse carries a view across a rename.
#
# REQUIRES A QUIET WINDOW from step 4 to the end of step 6: no engine
# runs, gates, pre-push hooks or rips-server/rips-worker writing to
# ClickHouse. A run writing in that window would be missing from the view.
#
# Connection: `clickhouse client` with ~/.clickhouse-client/config.xml
# (AGENTS.md: native client, no credentials on the command line).
# async_insert is forced off: the rips user's async-insert path is what
# hung while the table was over the part cap.
#
# Usage:
#   migrations/clickhouse/30_projection_transactions_by_run.sh            # plan only
#   migrations/clickhouse/30_projection_transactions_by_run.sh --execute
#   migrations/clickhouse/30_projection_transactions_by_run.sh --drop-old
set -euo pipefail

DB="${CLICKHOUSE_DATABASE:-projections}"
if [[ ! "$DB" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then
    echo "invalid CLICKHOUSE_DATABASE: $DB" >&2
    exit 1
fi
if command -v clickhouse-client &>/dev/null; then
    CH=(clickhouse-client --database "$DB" --async_insert 0 --receive_timeout 3600 --send_timeout 3600)
elif command -v clickhouse &>/dev/null; then
    CH=(clickhouse client --database "$DB" --async_insert 0 --receive_timeout 3600 --send_timeout 3600)
else
    echo "ERROR: clickhouse client binary not found" >&2
    exit 1
fi
q() { "${CH[@]}" --query "$1"; }

mode=${1:-plan}
case "$mode" in plan|--execute|--drop-old) ;; *) echo "usage: $0 [--execute|--drop-old]" >&2; exit 2 ;; esac

key=$(q "SELECT partition_key FROM system.tables WHERE database = '$DB' AND name = 'projection_transactions'")

if [ "$mode" = "--drop-old" ]; then
    [ "$key" = "projection_run_id" ] || { echo "projection_transactions is not re-partitioned yet ($key); nothing to drop" >&2; exit 1; }
    old=$(q "SELECT count() FROM system.tables WHERE database = '$DB' AND name = 'projection_transactions_by_month_old'")
    [ "$old" = "1" ] || { echo "no projection_transactions_by_month_old; already dropped"; exit 0; }
    q "DROP TABLE $DB.projection_transactions_by_month_old"
    echo "dropped $DB.projection_transactions_by_month_old"
    exit 0
fi

if [ "$key" = "projection_run_id" ]; then
    echo "projection_transactions is already partitioned by projection_run_id; nothing to do"
    exit 0
fi
echo "projection_transactions partition key: $key"
q "SELECT 'rows', count(), 'runs', uniqExact(projection_run_id), 'run-month partitions', uniqExact(toYYYYMM(projection_date), projection_run_id) FROM $DB.projection_transactions" | tr '\t' ' '

if [ "$mode" = "plan" ]; then
    echo "plan only: re-run with --execute during a quiet window (see header)"
    exit 0
fi

totals() { q "SELECT count(), sum(debit), sum(credit) FROM $DB.$1"; }

echo "1. create projection_transactions_by_run"
# Spelled out from the live definition (migrations 01, 24, 25, 26) rather
# than CREATE ... AS, so the bloom-filter indexes and column defaults are
# certain to carry over. Only the partition key differs.
q "CREATE TABLE $DB.projection_transactions_by_run
   (
       transaction_id UUID,
       projection_run_id UUID,
       policy_id UUID,
       projection_date Date,
       transaction_timestamp DateTime64(3),
       source String,
       description Nullable(String),
       account_code String,
       account_type Enum8('Asset' = 1, 'Liability' = 2, 'Equity' = 3, 'Revenue' = 4, 'Expense' = 5),
       debit Decimal(38, 4),
       credit Decimal(38, 4),
       entry_description Nullable(String),
       emitter_kind LowCardinality(String) DEFAULT '',
       emitter_id String DEFAULT '',
       sub_account LowCardinality(String) DEFAULT '',
       policy_number String,
       product_type String,
       projection_month UInt32,
       insert_time DateTime64(3) DEFAULT now64(3),
       INDEX idx_policy_number policy_number TYPE bloom_filter GRANULARITY 1,
       INDEX idx_account_code account_code TYPE bloom_filter GRANULARITY 1
   )
   ENGINE = MergeTree
   PARTITION BY projection_run_id
   ORDER BY (projection_run_id, projection_date, policy_id, transaction_id, account_code)
   TTL insert_time + INTERVAL 3 MONTH DELETE
   SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1
   COMMENT 'High-volume transaction data from projections'"

echo "2. copy rows"
cols="transaction_id, projection_run_id, policy_id, projection_date, transaction_timestamp,
      source, description, account_code, account_type, debit, credit, entry_description,
      emitter_kind, emitter_id, sub_account, policy_number, product_type, projection_month,
      insert_time"
q "INSERT INTO $DB.projection_transactions_by_run ($cols)
   SELECT $cols FROM $DB.projection_transactions
   SETTINGS max_partitions_per_insert_block = 0"

echo "3. check the copy"
src=$(totals projection_transactions); dst=$(totals projection_transactions_by_run)
echo "   old: $src"; echo "   new: $dst"
[ "$src" = "$dst" ] || { echo "copy does not match; stopping before any swap (new table left for inspection)" >&2; exit 1; }

echo "4. drop v_run_account_monthly (rebuilt in step 6)"
q "DROP VIEW $DB.v_run_account_monthly"

echo "5. swap names"
q "RENAME TABLE $DB.projection_transactions TO $DB.projection_transactions_by_month_old,
               $DB.projection_transactions_by_run TO $DB.projection_transactions"

echo "6. recreate v_run_account_monthly and backfill"
q "CREATE MATERIALIZED VIEW $DB.v_run_account_monthly
   ENGINE = SummingMergeTree
   PARTITION BY projection_run_id
   ORDER BY (projection_run_id, month_start, account_code, account_type)
   TTL insert_time + INTERVAL 3 MONTH DELETE
   SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1
   AS SELECT
       projection_run_id,
       toStartOfMonth(projection_date) AS month_start,
       account_code,
       toInt8(account_type) AS account_type,
       sum(debit)  AS total_debit,
       sum(credit) AS total_credit,
       now()       AS insert_time
   FROM $DB.projection_transactions
   GROUP BY projection_run_id, month_start, account_code, account_type"
# Backfill keeps each run's own age: its roll-up expires with its base rows.
q "INSERT INTO $DB.v_run_account_monthly
   SELECT
       projection_run_id,
       toStartOfMonth(projection_date) AS month_start,
       account_code,
       toInt8(account_type) AS account_type,
       sum(debit)  AS total_debit,
       sum(credit) AS total_credit,
       toDateTime(min(insert_time)) AS insert_time
   FROM $DB.projection_transactions
   GROUP BY projection_run_id, month_start, account_code, account_type
   SETTINGS max_partitions_per_insert_block = 0"

echo "7. check the view"
base=$(q "SELECT sum(debit), sum(credit) FROM $DB.projection_transactions")
view=$(q "SELECT sum(total_debit), sum(total_credit) FROM $DB.v_run_account_monthly")
echo "   base: $base"; echo "   view: $view"
[ "$base" = "$view" ] || { echo "view totals do not match the base table" >&2; exit 1; }

q "SELECT 'new partition key', partition_key FROM system.tables WHERE database = '$DB' AND name = 'projection_transactions'" | tr '\t' ' '
echo "done. The old table is kept as $DB.projection_transactions_by_month_old;"
echo "remove it with: $0 --drop-old"
