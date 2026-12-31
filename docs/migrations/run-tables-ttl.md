# Migration: run-scoped ClickHouse tables expire after three months (2026-09-15)

> **Update 2026-09-28:** the TTL bounds age but not count, and `projection_transactions` hit ClickHouse's part cap anyway. See `projection-transactions-by-run.md` for the re-partition and for `rips-prune prune-engine-runs`, which now covers the runs with no jobs row described below.

## What changed

The working ledger was additive forever. Every run's parts stayed in
ClickHouse until someone deleted them, and `rips-prune` can only delete runs
that have a row in the jobs table. A run made with `rips-engine run` directly
— the ledger gate, an audit, a benchmark — has no jobs row and was never a
candidate. On the day of the September 2026 engine audit,
`projection_transactions` held 24.3 M rows across 2,204 run ids.

Migration `migrations/clickhouse/26_run_tables_ttl.sql` gives every
run-scoped table a `TTL insert_time + INTERVAL 3 MONTH DELETE` with
`ttl_only_drop_parts = 1`. ClickHouse drops a run's parts whole once they are
three months old, on its own merge schedule. Nothing has to run outside the
database.

Three months is the window `run_errors` and `system_errors` already use: one
quarterly review cycle.

| Table | Partition | Rows over 3 months on 2026-09-15 |
|---|---|---|
| `projection_transactions` | (month, run id) | 6,238,284 of 24,302,678 — 756 of 2,204 runs |
| `policy_monthly_period` | run id | 543 of 21,566 |
| `policy_reserve_breakdown` | run id | 0 |
| `policy_calculation_trace` | run id | 2,664 of 700,041 |
| `block_asset_monthly` | run id | 35,727 of 74,213 |
| `block_liability_monthly` | run id | 2,451 of 41,227 |
| `block_reserve_monthly` | run id | 0 |
| `block_scenario_reserve` | run id | 0 |
| `policy_snapshots` | run id | 0 |
| `block_diagnostic_counts` | none | 78,939 of 538,364 |
| `v_run_account_monthly`, `v_block_liability_monthly` | run id | see below |

## What you will see

- **On apply**, ClickHouse materialises the TTL in the background and drops
  every part already past the window. The rows in the table above go first.
- **The two materialized views** had no timestamp, so the migration adds
  `insert_time DateTime DEFAULT now()` to each. Rows that already exist read
  the default until the TTL materialises them, so the existing roll-ups
  expire three months after the migration is applied, not immediately. New
  rows expire three months after their run.
- **The portal's ledger pages** (`/runs/{id}/ledger`) and the audit views for
  a run older than three months come back empty. The run manifest under
  `output/runs/` and its PostgreSQL rows are untouched.
- **`preserve_results` on the jobs table is not honoured.** A preserved run's
  ClickHouse rows expire like any other. The flag still protects the run from
  `rips-prune`, which is what it was for. If a run's ledger must outlive the
  window, export it: the per-account query in `tests/golden/README-alm-mappings.md`
  is the shape the gate keeps.
- **The ledger gate needs no old run.** Its baselines are the TSVs under
  `tests/golden/`, and every gate run is fresh.

## Applied 2026-09-15

Three lessons came out of the apply, all recorded in the migration file and
the `db-write` skill:

- The client timed out after 300 s on the first `MODIFY TTL` and stopped
  processing the file while the server carried on. The transactions table
  expired its 6.2 M rows over about ninety minutes — row by row, because the
  whole-part setting had been written after the TTL. The remaining
  statements were applied afterwards with the setting first, and the four
  partitioned tables dropped their expired parts within seconds.
- The views cannot be altered by name. Their inner tables were altered
  instead, by the snippet now in the migration file.
- `block_diagnostic_counts` has no partition key, so the whole-part rule
  left its 78,939 expired rows in place. The migration now sets
  `ttl_only_drop_parts = 0` for that table; on this instance that setting
  change and a `MATERIALIZE TTL` are still to be applied.

Post-state, `projection_transactions`: 18,064,394 rows across 1,448 runs,
oldest insert 2026-06-17, no rows past the window. Every run-scoped table
and both views carry the TTL.

## What to do with data written before the change

Nothing. Anything you need from a run older than three months, export
before applying. After apply, the drop is immediate for those parts and
cannot be undone.

## Why not drop the run id from the partition key instead

That was the other option the audit named. It would let parts from different
runs merge, but every query and every `rips-prune` drop is by run id, and a
merged part would have to be rewritten to delete one run. Expiry by age keeps
the O(1) per-run drop and answers the actual problem, which was growth
without bound.

## Verifying

```sql
SELECT table, engine_full FROM system.tables
WHERE database = 'projections' AND engine_full LIKE '%TTL%';

SELECT count(), uniq(projection_run_id), min(insert_time)
FROM projections.projection_transactions;
```

The first lists every table that carries a TTL. The second's `min` should
sit inside the last three months once the background mutation has run.
