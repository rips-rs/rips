# Migration: `projection_transactions` partitioned by run (2026-09-28)

## Why

`projection_transactions` was the one run-scoped ClickHouse table partitioned
by `(toYYYYMM(projection_date), projection_run_id)`: a partition for every
**projected month** of every run, so 25 for a 24-month run and 241 for a
240-month one. On 2026-09-28 it reached 100,161 partitions across 3,066 runs.
ClickHouse caps a table at 100,000 parts, so from then on it refused every
insert (`TOO_MANY_PARTS`), and the ledger write, the ledger gate and every
live run failed.

The 3-month TTL (`run-tables-ttl.md`) bounds age, not count, so it could not
help: the oldest run was exactly three months old. What tipped it over was a
morning of about 1,370 single-policy verification runs.

## The rule now

1. **One partition per run on every run table.** `projection_transactions`
   joins the rest (`PARTITION BY projection_run_id`). Partitions then equal
   runs, so the cap would take 100,000 runs, and the TTL is enough on its own.
2. **Scratch runs are cleaned up after use.** Prefer `--dry-run` when a check
   doesn't read ClickHouse. After a batch of live runs, prune them (below).
3. **`rips-prune prune-engine-runs --older-than-days N`** deletes runs that
   have no jobs row, i.e. those made by `rips-engine run` directly (gates,
   audits, verification runs), once they are older than N days. It is a dry
   run unless you pass `--execute`, and `--protect-file` lists run ids or 8+
   character prefixes never to delete. Runs with a jobs row stay with
   `rips-prune prune --keep N`, which honours `preserve_results`.

`rips-prune` now asks ClickHouse which tables are partitioned by run instead
of keeping a list. The old list had missed `block_liability_monthly`,
`block_reserve_monthly`, `block_scenario_reserve` and `run_errors`, so a prune
left their rows behind. Once `projection_transactions` is re-partitioned, it
is dropped by partition too rather than by a row-delete mutation.

## Applying it

Run `migrations/clickhouse/30_projection_transactions_by_run.sh`. It is a
shell script, not a `.sql` file, so `run_migrations.sh` never runs it.

- Without arguments it only prints the current state.
- With `--execute` it performs the rebuild:
  - copies every row into a run-partitioned table and checks the row count
    and debit/credit totals match;
  - drops `v_run_account_monthly`, swaps the table names, recreates the view
    on the new table, backfills it (each run keeps its own age for the TTL),
    and checks the view's totals match.
- It does nothing if the table is already partitioned by run.
- The old table is **kept** as `projection_transactions_by_month_old`; remove
  it with `--drop-old` after checking.

**It needs a quiet window** from the view drop to the end of the backfill: no
engine runs, gates, pre-push hooks, or `rips-server` / `rips-worker` writing to
ClickHouse. A run writing then would be missing from the view.

Fresh installs are unaffected: `01_initial_schema.sql` now creates the table
partitioned by run.
