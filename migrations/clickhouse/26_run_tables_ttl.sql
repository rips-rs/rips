-- Run-scoped tables expire three months after they were written.
--
-- Before this, the working ledger was additive forever: every run's parts
-- stayed until someone deleted them by hand or through rips-prune, and
-- rips-prune can only see runs that have a jobs row — a run made by
-- `rips-engine run` directly (the ledger gate, an audit, a benchmark) has
-- none and was never a candidate. On 2026-09-15 projection_transactions
-- held 24.3 M rows across 2,204 run ids, 756 of them older than three
-- months (docs/performance/engine_audit_2026-09.md §3).
--
-- Three months is the window run_errors and system_errors already use
-- (migrations 11 and 12): one quarterly review cycle.
--
-- `ttl_only_drop_parts = 1`: a part is dropped whole once every row in it
-- has expired, instead of being rewritten row by row. Every part in these
-- tables is written by one run in one insert, so this is always the case,
-- and the drop is O(1) per part — the same operation rips-prune performs
-- with DROP PARTITION.
--
-- ORDER MATTERS: the setting must be in place BEFORE the TTL is added.
-- `MODIFY TTL` starts materialising immediately, and it materialises under
-- whatever settings the table has at that moment. The first apply of this
-- file (2026-09-15) had the two statements the other way round on
-- projection_transactions, and the 6.2 M expired rows were rewritten row by
-- row over hours instead of dropped as ~750 whole parts in seconds.
--
-- On apply, ClickHouse materialises the TTL in the background and drops
-- everything already past the window. That is the intended first effect.
--
-- What this does NOT do: honour `preserve_results` on the jobs table. A
-- preserved run's ClickHouse rows expire like any other; its manifest and
-- its PostgreSQL rows do not. The ledger gate needs no old run — its
-- baselines are the TSVs under tests/golden/.
--
-- Apply with:
--   clickhouse-client --receive_timeout 3600 --queries-file migrations/clickhouse/26_run_tables_ttl.sql
-- then the view snippet at the end of this file. The timeout matters: the
-- client's default is 300 s, MODIFY TTL can wait longer than that, and a
-- timed-out client stops processing the file while the server carries on.

-- The working ledger. Partitioned by (month, run_id), so a part is one
-- run-month and every row in it shares an insert_time to the millisecond.
ALTER TABLE projection_transactions
    MODIFY SETTING ttl_only_drop_parts = 1;
ALTER TABLE projection_transactions
    MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE;

-- Per-run tracestore tables, partitioned by run_id.
ALTER TABLE policy_monthly_period
    MODIFY SETTING ttl_only_drop_parts = 1;
ALTER TABLE policy_monthly_period
    MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE;

ALTER TABLE policy_reserve_breakdown
    MODIFY SETTING ttl_only_drop_parts = 1;
ALTER TABLE policy_reserve_breakdown
    MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE;

ALTER TABLE policy_calculation_trace
    MODIFY SETTING ttl_only_drop_parts = 1;
ALTER TABLE policy_calculation_trace
    MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE;

ALTER TABLE block_asset_monthly
    MODIFY SETTING ttl_only_drop_parts = 1;
ALTER TABLE block_asset_monthly
    MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE;

ALTER TABLE block_liability_monthly
    MODIFY SETTING ttl_only_drop_parts = 1;
ALTER TABLE block_liability_monthly
    MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE;

ALTER TABLE block_reserve_monthly
    MODIFY SETTING ttl_only_drop_parts = 1;
ALTER TABLE block_reserve_monthly
    MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE;

ALTER TABLE block_scenario_reserve
    MODIFY SETTING ttl_only_drop_parts = 1;
ALTER TABLE block_scenario_reserve
    MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE;

ALTER TABLE policy_snapshots
    MODIFY SETTING ttl_only_drop_parts = 1;
ALTER TABLE policy_snapshots
    MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE;

-- Not partitioned: background merges combine parts across runs and ages,
-- so a part is rarely expired as a whole and `ttl_only_drop_parts = 1`
-- leaves expired rows in place indefinitely (observed on the first apply:
-- 78,939 rows past the window, none dropped). This table takes the
-- row-level delete; it is small.
ALTER TABLE block_diagnostic_counts
    MODIFY SETTING ttl_only_drop_parts = 0;
ALTER TABLE block_diagnostic_counts
    MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE;

-- The two materialized views roll up per run and are partitioned by run
-- id, but carry no timestamp. A TTL on the base table does not reach them,
-- and rips-prune's own comment records what happens otherwise: rows for
-- deleted runs accumulate. Give each a stamp and the same window. Rows
-- already present read the column's default until the TTL materialises
-- them, so they expire three months after this migration, not
-- immediately. SummingMergeTree does not sum a DateTime column; the merged
-- row keeps one of the inserted values, and all rows of a run are
-- inserted together.
--
-- A view cannot be altered by its own name ("Alter of type 'ADD_COLUMN'
-- is not supported by storage MaterializedView"). The statements go to
-- its hidden inner table, `.inner_id.<uuid of the view>`, and that uuid
-- is instance-specific, so this part is applied by the snippet below
-- rather than by statements in this file. Applied this way on 2026-09-15.
--
--   for mv in v_run_account_monthly v_block_liability_monthly; do
--     uuid=$(clickhouse-client --query "SELECT uuid FROM system.tables
--            WHERE database='projections' AND name='$mv'")
--     for stmt in \
--       "ADD COLUMN IF NOT EXISTS insert_time DateTime DEFAULT now()" \
--       "MODIFY SETTING ttl_only_drop_parts = 1" \
--       "MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE"; do
--       clickhouse-client --receive_timeout 3600 --query \
--         "ALTER TABLE projections.\`.inner_id.$uuid\` $stmt"
--     done
--   done
--
-- Verify with:
--   SELECT name, engine_full FROM system.tables
--   WHERE database = 'projections' AND name LIKE '.inner_id.%'

-- run_errors (migration 11) already carries this TTL.
