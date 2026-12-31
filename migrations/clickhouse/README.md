# ClickHouse Migrations

This directory contains ClickHouse schema migrations for the RIPS Working Ledger.

## Purpose
ClickHouse serves as the high-performance "Working Ledger" for storing millions of projection transactions. While PostgreSQL maintains the permanent "Books of Record," ClickHouse handles the high-volume analytical workload.

## Running Migrations

### Option 1: Migration Runner (Recommended)
Configure `~/.clickhouse-client/config.xml` (mode `0600`) so credentials stay out of argv, then run:
```bash
./migrations/clickhouse/run_migrations.sh
```
Use `--baseline` once on an existing server that already has the schema applied.

### Option 2: Native ClickHouse Client (Single File)
```bash
clickhouse-client --database projections --queries-file 01_initial_schema.sql
```

## Setting up a new server

These are the steps used when ClickHouse moved to `om` (2026-11-02).

1. **Create the database and the `rips` user.** Do this as an admin over a real
   server connection: `clickhouse client --user default --password`. Bare
   `clickhouse` starts `clickhouse-local`, where `currentUser()` is empty and
   DDL is gone when you exit.
   ```sql
   CREATE DATABASE IF NOT EXISTS projections;
   CREATE USER IF NOT EXISTS rips IDENTIFIED WITH sha256_password BY '…';
   GRANT SELECT, INSERT, ALTER, CREATE, DROP ON projections.* TO rips;
   ```
2. **Point the clients at it.** Update `CLICKHOUSE_URL` in `.env` (HTTP, port
   8123) and `~/.clickhouse-client/config.xml` (native, port 9000). Also update the
   `CLICKHOUSE_*` `env` block in `.claude/settings.local.json`. Claude Code exports
   it into every command, and its `CLICKHOUSE_PASSWORD` overrides `.env`.
3. **Apply the schema:** run `./run_migrations.sh` from this directory. It
   creates a `schema_migrations` tracking table and applies any unapplied
   `*.sql` files in sorted order (safe to re-run — previously applied files are
   skipped). On an existing server that already has the schema applied, run
   `./run_migrations.sh --baseline` once to record the existing files in
   `schema_migrations`. Manual operator shell scripts
   (`30_projection_transactions_by_run.sh`, `38_backfill_goes_sert_scenarios.sh`)
   are intentionally excluded from `run_migrations.sh`; `30` is not needed on a
   new server because `01` already partitions `projection_transactions` by run,
   and `38_backfill_goes_sert_scenarios.sh` is run manually only when migrating
   legacy per-date SERT tables.
4. **Compression.** ClickHouse 26.x defaults `network_compression_method` to ZSTD,
   and the Rust `clickhouse` crate can only read LZ4. The engine asks for LZ4
   itself, but builds older than that change need
   `ALTER USER rips SETTINGS network_compression_method = 'lz4'` on the server.
   Without it, every query fails with "decompression error: incorrect magic
   number".
5. **Check:** `clickhouse client -q "SELECT currentUser(), hostName()"` prints
   `rips` and the host's name, and a live `rips-engine run` reaches
   `run_completed`.

Procured GOES tables and past runs are not part of the schema. Copy them with
`copy_from_m2.sh` (`SOURCE_CONFIG=~/.clickhouse-client/m2.xml DEST_CONFIG=~/.clickhouse-client/config.xml`)
while the old host is still up.

## Schema Design Principles

1. **Denormalization for Performance**: Unlike PostgreSQL's normalized design, ClickHouse tables are denormalized for query performance.

2. **Partitioning Strategy**:
   - Run-scoped tables are partitioned by `projection_run_id` (single key; see `01_initial_schema.sql` and `05`–`16`)
   - Enables instant per-run deletion via `rips-prune` (or `ALTER TABLE ... DROP PARTITION`) without scanning other runs
   - Automatic TTL retention on run tables and materialized views (`26_run_tables_ttl.sql`, `37_ttl_and_subaccount_monthly.sql`, `42_projection_results_summary_ttl.sql`)

3. **Column-Oriented Storage**:
   - Optimized for analytical queries
   - Excellent compression ratios
   - Fast aggregations

4. **MergeTree Engine**:
   - Primary engine (`MergeTree` / `SummingMergeTree` / `ReplacingMergeTree`)
   - Supports data replication and sharding
   - Automatic background merges

## Tables Overview

See [`docs/operations/clickhouse_queries.md`](../../docs/operations/clickhouse_queries.md) for the full table/materialized-view inventory and operational queries. Major table families:

- **Working ledger & rollups:** `projection_runs_metadata`, `projection_transactions` (denormalized double-entry journal entries), `projection_results_summary` (`SummingMergeTree`), `v_run_account_monthly`, `v_run_subaccount_monthly`.
- **Policy-level audit & trace:** `policy_snapshots`, `policy_monthly_period`, `policy_reserve_breakdown`, `policy_calculation_trace`.
- **Block-level ALM & reserves:** `block_asset_monthly`, `block_liability_monthly`, `v_block_liability_monthly` (MV backed by `policy_monthly_period`), `block_reserve_monthly`, `block_scenario_reserve`.
- **Diagnostics & errors:** `direction_changes`, `block_diagnostic_counts`, `run_errors`, `system_errors`.
- **Reference scenarios:** `goes_sert_scenarios` (procured NAIC GOES SERT curves).

## Query Patterns

### Balance Sheet at Date
```sql
SELECT 
    account_code,
    account_type,
    sum(debit) - sum(credit) as balance
FROM projection_transactions
WHERE projection_run_id = ? 
  AND projection_date <= ?
GROUP BY account_code, account_type
ORDER BY account_type, account_code;
```

### Policy Projection Timeline
```sql
SELECT 
    projection_month,
    sum(debit) as total_debit,
    sum(credit) as total_credit
FROM projection_transactions
WHERE projection_run_id = ?
  AND policy_id = ?
GROUP BY projection_month
ORDER BY projection_month;
```

## Data Lifecycle

1. **Hot Data** (Recent Projections): Kept in ClickHouse for fast access
2. **Warm Data** (1-6 months): Can be moved to cheaper storage
3. **Cold Data** (>6 months): Archived or deleted, summaries kept in PostgreSQL

## Performance Considerations

- Target: 1M+ transactions/second insert rate
- Batch inserts for optimal performance
- Use materialized views for complex aggregations
- Monitor partition sizes (aim for 1-10GB per partition)