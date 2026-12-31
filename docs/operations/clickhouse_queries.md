# ClickHouse Working-Ledger Query Cookbook

Copy-paste SQL for inspecting what the projection engine is logging into the ClickHouse working ledger. Paired with the schema in [`migrations/clickhouse/`](../../migrations/clickhouse/) and the writer in [`insurance-core/src/clickhouse_client.rs`](../../insurance-core/src/clickhouse_client.rs).

Queries are grouped by intent. Each block is runnable as-is against the `projections` database; a few have `:run_id` placeholders.

## Connecting

Configure your ClickHouse connection in `~/.clickhouse-client/config.xml` (mode `0600`) so credentials never appear on the command line (default native port `9000`, HTTP port `8123`, database `projections`):

```bash
# Native client — host, user, password, and database come from ~/.clickhouse-client/config.xml
ch() { clickhouse-client --database "${CLICKHOUSE_DATABASE:-projections}" --query "$1"; }

# Pretty output for ad-hoc queries:
ch "SELECT count() FROM projection_transactions FORMAT PrettyCompact"
```

Multi-statement SQL files can be applied with `clickhouse-client --database projections --queries-file <file.sql>`. (ClickHouse 24+ rejects HTTP `?multiquery=1`; prefer the native client over `curl`.)

## Tables you'll see

| Table | Engine | Written by | Query intent |
|---|---|---|---|
| `projection_runs_metadata` | MergeTree | `clickhouse_client::insert_run_metadata` | Run inventory, status, ownership |
| `projection_transactions` | MergeTree | `clickhouse_client::insert_transactions_batch` | Double-entry journal (`PARTITION BY projection_run_id`) |
| `policy_snapshots` | MergeTree | `clickhouse_client::insert_policy_snapshots` | Per-policy state checkpoints (`PARTITION BY projection_run_id`) |
| `projection_results_summary` | SummingMergeTree | (reserved) | Pre-aggregated reporting roll-ups |
| `direction_changes` | MergeTree | `clickhouse_client::insert_direction_changes` | DirectionChangeDetector events |
| `block_diagnostic_counts` | MergeTree | `clickhouse_client::insert_block_diagnostics` | Block-aggregated per-policy diagnostic categories |
| `policy_monthly_period` | MergeTree | `clickhouse_client::insert_monthly_periods` | Per-policy per-month flat MonthlyPeriod (audited subset) |
| `policy_reserve_breakdown` | MergeTree | `clickhouse_client::insert_reserve_components` | Per-basis reserve components + CG waterfall detail |
| `policy_calculation_trace` | MergeTree | `clickhouse_client::insert_trace_values` | Narrow value-only Stage-2 trace (opt-in) |
| `block_asset_monthly` | MergeTree | `clickhouse_client::insert_block_asset_monthly` | Asset-portfolio fields per `(run_id, block_id, month)` |
| `block_liability_monthly` | MergeTree | `clickhouse_client::insert_block_liability_monthly` | All-policy block liability roll-up |
| `block_reserve_monthly` | MergeTree | `clickhouse_client::insert_block_reserve_monthly` | All-policy per-basis block reserves & carry/true-up provenance |
| `block_scenario_reserve` | MergeTree | `clickhouse_client::insert_block_scenario_reserve` | CALM / SBA scenario-based reserve series |
| `run_errors` | MergeTree | Go `ledger.ErrorWriter` | Per-run engine/worker/panic errors (`PARTITION BY run_id`) |
| `system_errors` | MergeTree | Go `ledger.ErrorWriter` | Server/pre-validation errors (`PARTITION BY toYYYYMM(occurred_at)`) |
| `goes_sert_scenarios` | MergeTree | GOES SERT loader | Procured SERT interest-rate / equity scenarios by `as_of_date` |
| `schema_migrations` | ReplacingMergeTree | `migrations/clickhouse/run_migrations.sh` | Applied ClickHouse SQL migration history |
| `v_block_liability_monthly` | SummingMergeTree (MV) | derived from `policy_monthly_period` | Audited-subset liability roll-up (`PARTITION BY run_id`, 3-month TTL) |
| `v_run_account_monthly` | SummingMergeTree (MV) | derived from `projection_transactions` | Per-run monthly account roll-up (`PARTITION BY projection_run_id`, 3-month TTL) |
| `v_run_subaccount_monthly` | SummingMergeTree (MV) | derived from `projection_transactions` | Per-run account/sub-account/month roll-up with `entry_count` (3-month TTL) |
| `v_transaction_balances`, `v_policy_projection_summary` | View | — | Convenience views from migration 01 |

Apply the full schema with `./migrations/clickhouse/run_migrations.sh` (see [`migrations/clickhouse/README.md`](../../migrations/clickhouse/README.md)).

## 1. Run inventory

### List recent runs

```sql
SELECT
    id,
    run_started_at,
    run_completed_at,
    status,
    owner_id,
    coalesce(run_name, '(unnamed)') AS run_name,
    projection_start_date,
    dateDiff('second', run_started_at, run_completed_at) AS duration_s
FROM projection_runs_metadata
ORDER BY run_started_at DESC
LIMIT 20
FORMAT PrettyCompact;
```

### Distinct run_ids actually present in transactions

The metadata table can lag — this is the authoritative list of runs whose transactions are still on disk.

```sql
SELECT
    projection_run_id,
    min(insert_time) AS first_write,
    max(insert_time) AS last_write,
    count()           AS txns,
    uniqExact(policy_id)    AS policies,
    uniqExact(account_code) AS accounts,
    min(projection_date)    AS proj_start,
    max(projection_date)    AS proj_end
FROM projection_transactions
GROUP BY projection_run_id
ORDER BY last_write DESC
FORMAT PrettyCompact;
```

## 2. Data hygiene

### Orphan runs (txns without metadata)

If this returns rows, the engine wrote transactions but never registered the run — typically a crash before `insert_run_metadata`, or running with metadata disabled.

```sql
SELECT
    t.projection_run_id  AS run_id,
    count()              AS orphan_txns,
    min(t.insert_time)   AS first_seen,
    max(t.insert_time)   AS last_seen
FROM projection_transactions t
LEFT ANTI JOIN projection_runs_metadata m
    ON t.projection_run_id = m.id
GROUP BY run_id
ORDER BY orphan_txns DESC;
```

### Metadata rows with no transactions

Inverse: a run was registered but produced no journal — usually a validation-error abort.

```sql
SELECT
    m.id,
    m.run_started_at,
    m.status,
    m.run_name
FROM projection_runs_metadata m
LEFT ANTI JOIN projection_transactions t
    ON m.id = t.projection_run_id
ORDER BY m.run_started_at DESC;
```

### Double-entry balance check (per run)

`sum(debit) - sum(credit)` must be exactly zero for every run. Anything outside ±0.01 indicates a bug in the transaction generator — not a rounding artefact.

```sql
SELECT
    projection_run_id,
    round(sum(debit), 2)  AS total_dr,
    round(sum(credit), 2) AS total_cr,
    round(sum(debit) - sum(credit), 2) AS imbalance
FROM projection_transactions
GROUP BY projection_run_id
HAVING abs(imbalance) > 0.01
ORDER BY abs(imbalance) DESC;
```

### Balance check by (run, projection_date)

Tighter check — debits and credits should balance every day, not just in aggregate.

```sql
SELECT
    projection_run_id,
    projection_date,
    round(sum(debit) - sum(credit), 4) AS imbalance
FROM projection_transactions
WHERE projection_run_id = ':run_id'
GROUP BY projection_run_id, projection_date
HAVING abs(imbalance) > 0.01
ORDER BY projection_date;
```

### Snapshots written per run

`policy_snapshots` is opt-in (PeriodSnapshot checkpointing). Empty result means no run currently on disk has snapshots enabled.

```sql
SELECT
    projection_run_id,
    count()             AS snapshots,
    uniqExact(policy_id) AS policies,
    min(policy_month)    AS first_month,
    max(policy_month)    AS last_month
FROM policy_snapshots
GROUP BY projection_run_id
ORDER BY snapshots DESC;
```

## 3. Volume & footprint

### Per-table size on disk

```sql
SELECT
    table,
    sum(rows)                              AS rows,
    formatReadableSize(sum(bytes_on_disk)) AS disk,
    formatReadableSize(sum(data_uncompressed_bytes)) AS uncompressed,
    round(sum(data_uncompressed_bytes) / nullIf(sum(bytes_on_disk), 0), 2) AS compression_ratio
FROM system.parts
WHERE database = 'projections' AND active
GROUP BY table
ORDER BY sum(bytes_on_disk) DESC
FORMAT PrettyCompact;
```

### Top partitions by size

`projection_transactions` is partitioned by `projection_run_id` alone (since `30_projection_transactions_by_run.sh` / updated `01_initial_schema.sql`). To delete an entire run's transactions manually (prefer `rips-prune` for complete cross-table cleanup):

```sql
ALTER TABLE projection_transactions DROP PARTITION ':run_id';
```

Listing first to scope the cleanup:

```sql
SELECT
    table,
    partition,
    sum(rows)                              AS rows,
    formatReadableSize(sum(bytes_on_disk)) AS size,
    max(modification_time)                  AS last_touched
FROM system.parts
WHERE database = 'projections' AND active
GROUP BY table, partition
ORDER BY sum(bytes_on_disk) DESC
LIMIT 20
FORMAT PrettyCompact;
```

### Insert throughput (recent writes)

```sql
SELECT
    toStartOfMinute(insert_time) AS minute,
    count()                       AS rows,
    formatReadableQuantity(count() * 60 / 60) AS rows_per_minute
FROM projection_transactions
WHERE insert_time > now() - INTERVAL 1 HOUR
GROUP BY minute
ORDER BY minute;
```

## 4. What's actually being recorded

### Account-code distribution

Reveals which transaction types the engine is emitting. Today the working set is small (5 codes) — if you expect more, the projection isn't exercising those code paths.

```sql
SELECT
    account_code,
    account_type,
    count()             AS rows,
    round(sum(debit), 2)  AS total_dr,
    round(sum(credit), 2) AS total_cr
FROM projection_transactions
GROUP BY account_code, account_type
ORDER BY rows DESC;
```

### Source / product distribution

`source` carries the block identity for ALM runs (e.g. `rips-engine:alm:ul_standard_M_NS_age45`). `product_type` is the cohort level (`Aggregate` for ALM blocks, individual product names for per-policy runs).

**Prefer `emitter_kind` / `emitter_id`** (2026-09-14). Those two columns carry the same provenance as typed fields, so `GROUP BY emitter_id` replaces parsing an identifier out of a colon-delimited string:

```sql
SELECT emitter_kind, emitter_id, count(), sum(debit) - sum(credit) AS balance
FROM projection_transactions
WHERE projection_run_id = '...'
GROUP BY emitter_kind, emitter_id
```

`emitter_kind` is a closed set — `alm_block`, `policy`, `block_adjustment`, `asset_model`, `reinsurance`, `expense_category`, `commission_category`. Both legs of every posting carry the same emitter, so grouping by it balances.

`sub_account` (2026-09-14) is the other axis: what KIND of thing this is *within* its account, where the emitter is *who produced it*. A tag, never an account code — no chart row. `GROUP BY account_code, sub_account` decomposes an account without leaving an untagged remainder, because both legs carry it:

```
G44450  coi           2928  864626.91
G44470  policy_admin  2928  573726.02
L2060   coi           2928
L2060   policy_admin  2928
```

`L2060` is the case worth knowing: one account, two tags, telling you what drove the policy liability down.

**Roll-up is inherited, not implemented.** `v_run_account_monthly` keys on `(projection_run_id, month_start, account_code, account_type)` and names neither dimension, so it sums them away and every existing ledger query returns the numbers it always did — verified account-by-account on a tagged run.

This also covers what `policy_id` could not: a block-aggregate posting has no policy and carried the nil UUID, so the block it belonged to was recoverable only from `source`. Rows written before the columns existed read back as `''`.

```sql
SELECT
    product_type,
    source,
    count()              AS rows,
    uniqExact(projection_run_id) AS runs
FROM projection_transactions
GROUP BY product_type, source
ORDER BY rows DESC
LIMIT 25
FORMAT PrettyCompact;
```

### Volume by projection_month

Decrement should produce a monotonically declining curve as policies lapse / die. Spikes or zeros mid-projection are red flags.

```sql
SELECT
    projection_month,
    count()              AS txns,
    uniqExact(source)    AS active_blocks
FROM projection_transactions
WHERE projection_run_id = ':run_id'
GROUP BY projection_month
ORDER BY projection_month;
```

### Coverage gaps in projection_date

Every month inside `[min, max]` should appear. A missing month means a block stopped emitting transactions before the projection horizon.

```sql
WITH bounds AS (
    SELECT min(projection_date) AS lo, max(projection_date) AS hi
    FROM projection_transactions
    WHERE projection_run_id = ':run_id'
)
SELECT addMonths(lo, number) AS expected_month
FROM bounds, numbers(dateDiff('month', lo, hi) + 1)
WHERE expected_month NOT IN (
    SELECT DISTINCT toStartOfMonth(projection_date)
    FROM projection_transactions
    WHERE projection_run_id = ':run_id'
)
ORDER BY expected_month;
```

## 5. Per-run drill-down

Once you've picked a `run_id` from the inventory query, these focus on a single run.

### Full balance roll-up by account

Same shape as the built-in `v_transaction_balances` view, but scoped to one run and ordered for trial-balance review.

```sql
SELECT
    account_type,
    account_code,
    round(sum(debit), 2)  AS dr,
    round(sum(credit), 2) AS cr,
    round(sum(debit) - sum(credit), 2) AS net
FROM projection_transactions
WHERE projection_run_id = ':run_id'
GROUP BY account_type, account_code
ORDER BY account_type, account_code;
```

### Monthly P&L (revenue minus expense)

```sql
SELECT
    toStartOfMonth(projection_date) AS month,
    round(sumIf(credit, account_type = 'Revenue') -
          sumIf(debit,  account_type = 'Revenue'), 2) AS revenue,
    round(sumIf(debit,  account_type = 'Expense') -
          sumIf(credit, account_type = 'Expense'), 2) AS expense,
    round((sumIf(credit, account_type = 'Revenue') -
           sumIf(debit,  account_type = 'Revenue')) -
          (sumIf(debit,  account_type = 'Expense') -
           sumIf(credit, account_type = 'Expense')), 2) AS net_income
FROM projection_transactions
WHERE projection_run_id = ':run_id'
GROUP BY month
ORDER BY month;
```

### Per-block first/last activity

Useful for spotting blocks that died early or never started.

```sql
SELECT
    source,
    min(projection_date) AS first_active,
    max(projection_date) AS last_active,
    count()              AS txns
FROM projection_transactions
WHERE projection_run_id = ':run_id'
GROUP BY source
ORDER BY last_active ASC, source;
```

### Per-policy snapshot timeline (snapshots-enabled runs)

```sql
SELECT
    policy_id,
    policy_month,
    round(account_value, 2)  AS av,
    round(loan_balance, 2)    AS loan,
    round(death_benefit, 2)   AS db,
    nlg_active,
    nlg_ever_failed
FROM policy_snapshots
WHERE projection_run_id = ':run_id'
  AND policy_id = ':policy_id'
ORDER BY policy_month;
```

## 6. Diagnostics & direction changes (post-migration)

These tables only exist after applying [`03_direction_changes.sql`](../../migrations/clickhouse/03_direction_changes.sql) and [`04_block_diagnostic_counts.sql`](../../migrations/clickhouse/04_block_diagnostic_counts.sql). Until then, `EXISTS TABLE direction_changes` returns `0`.

To apply:

```bash
source .env
for f in migrations/clickhouse/03_direction_changes.sql \
         migrations/clickhouse/04_block_diagnostic_counts.sql; do
    curl -sS --user "$CLICKHOUSE_USERNAME:$CLICKHOUSE_PASSWORD" \
         "$CLICKHOUSE_URL/" --data-binary @"$f"
done
```

### Direction-change events for a run

```sql
SELECT
    block_id,
    month,
    kind,
    detail,
    round(percentage_change, 4) AS pct_change,
    prev_value,
    new_value,
    category
FROM direction_changes
WHERE run_id = ':run_id'
ORDER BY month, block_id, kind;
```

### Cross-run direction-change comparison

For runs A and B, list events that fire in one but not the other at the same `(block_id, month, kind)` key.

```sql
SELECT
    coalesce(a.block_id, b.block_id) AS block_id,
    coalesce(a.month, b.month)        AS month,
    coalesce(a.kind, b.kind)          AS kind,
    a.detail AS in_run_a,
    b.detail AS in_run_b
FROM (SELECT * FROM direction_changes WHERE run_id = ':run_a') a
FULL OUTER JOIN (SELECT * FROM direction_changes WHERE run_id = ':run_b') b
    USING (block_id, month, kind)
WHERE a.detail IS NULL OR b.detail IS NULL
ORDER BY block_id, month, kind;
```

### Recurring diagnostic patterns across runs

Categories that fire on the same `(block_id, month)` key in 3+ runs are chronic — worth investigating regardless of the absolute count in any one run.

```sql
SELECT
    block_id,
    month,
    category,
    uniqExact(run_id) AS runs_seen,
    sum(count)        AS total_count,
    max(severity)     AS max_severity
FROM block_diagnostic_counts
GROUP BY block_id, month, category
HAVING runs_seen >= 3
ORDER BY runs_seen DESC, total_count DESC
LIMIT 50;
```

### Diagnostic-rate threshold check (single run)

```sql
SELECT
    block_id,
    category,
    sum(count) AS total_diags,
    max(severity) AS max_sev
FROM block_diagnostic_counts
WHERE run_id = ':run_id'
GROUP BY block_id, category
HAVING total_diags > 100  -- adjust threshold per category
ORDER BY total_diags DESC;
```

## 7. Maintenance

### Drop everything for a single run

**Prefer `rips-prune`** (`rips-server/cmd/rips-prune/`), which dynamically discovers every run-partitioned ClickHouse table from `system.tables`, drops the matching partitions across ClickHouse, cleans PostgreSQL rows, and removes disk manifests together:

```bash
# Dry-run first, then pass --execute to delete:
./target/rips-prune --keep 20
```

If you need to drop a single unmanaged ClickHouse run manually (for example, an ad-hoc `rips-engine run` with no PostgreSQL `jobs` row), every run-scoped table below is partitioned by `projection_run_id` or `run_id` alone; run each `ALTER TABLE` statement separately:

```sql
-- Partitioned by projection_run_id alone (one drop each).
ALTER TABLE projection_transactions  DROP PARTITION ':run_id';
ALTER TABLE policy_snapshots         DROP PARTITION ':run_id';

-- Partitioned by run_id alone (tracestore, block rollups, and run errors).
ALTER TABLE policy_monthly_period    DROP PARTITION ':run_id';
ALTER TABLE policy_reserve_breakdown DROP PARTITION ':run_id';
ALTER TABLE policy_calculation_trace DROP PARTITION ':run_id';
ALTER TABLE block_asset_monthly      DROP PARTITION ':run_id';
ALTER TABLE block_liability_monthly  DROP PARTITION ':run_id';
ALTER TABLE block_reserve_monthly    DROP PARTITION ':run_id';
ALTER TABLE block_scenario_reserve   DROP PARTITION ':run_id';
ALTER TABLE run_errors               DROP PARTITION ':run_id';

-- Not partitioned by run — row-level delete.
ALTER TABLE projection_runs_metadata DELETE WHERE id     = ':run_id';
ALTER TABLE direction_changes        DELETE WHERE run_id = ':run_id';
ALTER TABLE block_diagnostic_counts  DELETE WHERE run_id = ':run_id';
```

**Materialized views do NOT auto-delete when source partitions are dropped.** Each materialized view (`v_block_liability_monthly`, `v_run_account_monthly`, `v_run_subaccount_monthly`) owns its own hidden `.inner_id.<uuid>` MergeTree table with independent partitions (see `migrations/clickhouse/22_v_block_liability_policy_charges.sql`). Left untouched, their rows expire automatically after 3 months via their `TTL insert_time + INTERVAL 3 MONTH DELETE` setting (`ttl_only_drop_parts = 1`). To drop a run's MV partitions immediately, resolve each MV's inner table name from `system.tables` (`SELECT name FROM system.tables WHERE database = 'projections' AND name LIKE '.inner_id.%'`) or use `rips-prune`, which handles them automatically.

### Bulk cleanup of orphan runs

Inspect orphan run IDs first using the native client (credentials from `~/.clickhouse-client/config.xml`), then prune or drop verified run IDs:

```bash
ORPHANS=$(clickhouse-client --database "${CLICKHOUSE_DATABASE:-projections}" --query "
    SELECT DISTINCT t.projection_run_id
    FROM projection_transactions t
    LEFT ANTI JOIN projection_runs_metadata m ON t.projection_run_id = m.id
    FORMAT TabSeparated")

echo "Orphan run_ids:"
echo "$ORPHANS"
```

Don't wire automated deletes without validating the list — the engine can write transactions before the metadata insert lands, so a fresh in-flight run can briefly look orphan. Every run-scoped table also carries a 3-month TTL (`migrations/clickhouse/26_run_tables_ttl.sql`, `37_ttl_and_subaccount_monthly.sql`, `42_projection_results_summary_ttl.sql`).

## Notes

- All queries assume `database = projections`.
- `projection_run_id` and `policy_id` are typed `UUID` in `projection_transactions`/`projection_runs_metadata` but `String` in `policy_snapshots` (see migration 02 — the snapshot writer historically used String IDs). When joining across tables, cast: `toUUID(p.policy_id)`.
- The `v_transaction_balances` and `v_policy_projection_summary` views from migration 01 are convenience views — fine for ad-hoc work, but they don't filter by `projection_run_id`, so always add a WHERE clause.
- For deeper performance work see [`infrastructure_operations_guide.md`](infrastructure_operations_guide.md) §ClickHouse.

## Observed Cardinality — Tracestore (T-1.9 measurement, 2026-05-06)

**Measurement basis (policy_monthly_period, policy_reserve_breakdown, block_asset_monthly):** 10,000-policy inforce (`data/contracts/contracts_10k.csv`) × 120 projection months, `alm_real_benchmark` binary (Slice 1, commit fd5ed7c).

**Measurement basis (policy_calculation_trace):** 1,000-policy sample × 120 projection months, `scratch_trace_cardinality` binary run 2026-05-06 (T-1.9 follow-up). Yields 4,078,368 records — 33.99 records per policy-month, deterministic across repeated runs.

**Observed row counts:**

| Table | Rows per 10K-policy × 120-month run | Extrapolated to 100K × 360 months |
|---|---|---|
| `policy_monthly_period` | 1,200,000 (1.2M) | **36M rows** |
| `policy_reserve_breakdown` | varies with inner-loop config (0 if no reserves) | ~10–50M (1 reserve per policy-month per basis) |
| `block_asset_monthly` | ~240 rows (10 blocks × 24 mo effective) | ~3,600 rows |
| `policy_calculation_trace` (opt-in) | ~4.1M rows (measured: 33.99 rec/policy-month) | **~1.22B rows** (1,223,510,400) |

**Gate decision for Slice 4 (`policy_calculation_trace`):**

Measured at **33.99 CalculationRecord instances per policy-month** (1,000 policies × 120 months, outer-loop UL projection, no inner-loop reserves). Extrapolated to 100K policies × 360 months: **~1.22B rows**. This is in the **< 3B** band from tasks.md T-1.9, which means:

- `write_calculation_trace` default stays `false` (opt-in). Design confirmed correct.
- No additional user discussion required before Slice 4.
- The prior design estimate (1–5B realistic, 14B worst-case) was conservative. The engine currently instruments ~34 fields per policy-month at the UL outer-loop level; adding inner-loop bases would scale proportionally per basis added.

**Storage cost note (policy_calculation_trace):**

At 1.22B rows per 100K × 360-month run, `policy_calculation_trace` requires approximately 3–5 GB/run compressed (LZ4 + LowCardinality dictionary encoding on field/phase/basis columns). This is well within typical ClickHouse operating range. Enable per-run or for targeted variance-analysis subsets; the `audit` config block restricts the policy set before enabling `write_calculation_trace`.

**Per-policy timeline queries (policy_monthly_period):**

```sql
-- Full account-value rollforward for one policy across a run.
SELECT
    month,
    bom_account_value,
    premium,
    coi_charge,
    interest_credited,
    eom_account_value,
    eom_inforce
FROM policy_monthly_period
WHERE run_id = 'your-run-uuid-here'
  AND policy_id = 'your-policy-id-here'
ORDER BY month;
```

```sql
-- Cross-run variance for a single policy (compare two runs side by side).
WITH
    run_a AS (
        SELECT month, bom_account_value, coi_charge, interest_credited
        FROM policy_monthly_period
        WHERE run_id = 'run-a-uuid' AND policy_id = 'POL-12345'
    ),
    run_b AS (
        SELECT month, bom_account_value, coi_charge, interest_credited
        FROM policy_monthly_period
        WHERE run_id = 'run-b-uuid' AND policy_id = 'POL-12345'
    )
SELECT
    a.month,
    a.bom_account_value AS av_a,
    b.bom_account_value AS av_b,
    b.bom_account_value - a.bom_account_value AS av_delta,
    a.coi_charge AS coi_a,
    b.coi_charge AS coi_b
FROM run_a a
JOIN run_b b USING (month)
ORDER BY a.month;
```

```sql
-- Block-level liability rollup (using the materialized view, Slice 5).
-- Until Slice 5 lands, compute directly from policy_monthly_period:
SELECT
    block_id,
    month,
    sum(premium)            AS total_premium,
    sum(death_claims)       AS total_death_claims,
    sum(surrender_benefits) AS total_surrender_benefits,
    count()                 AS policy_count
FROM policy_monthly_period
WHERE run_id = 'your-run-uuid-here'
GROUP BY block_id, month
ORDER BY block_id, month;
```

```sql
-- Cleanup: drop all data for a run (uses PARTITION BY run_id for O(1) delete).
ALTER TABLE policy_monthly_period DROP PARTITION 'your-run-uuid-here';
```

## 8. Per-policy timeline (tracestore)

These queries target `policy_monthly_period` — the flat per-(run, policy, month) table written by the tracestore feature. Requires migration `05_policy_monthly_period.sql`. The full column list is in `migrations/clickhouse/05_policy_monthly_period.sql`; the queries below show the most commonly needed fields.

### Full account-value rollforward for one policy

The complete month-by-month picture for a single policy across one run. Equivalent to reading the Stage 1 `policy_{id}.csv` file.

```sql
SELECT
    month,
    bom_account_value,
    premium,
    coi_charge,
    expense_charges,
    interest_credited,
    death_benefit,
    death_claims,
    surrender_benefits,
    eom_account_value,
    eom_inforce,
    nlg_active,
    loan_balance,
    withdrawal_amount
FROM policy_monthly_period
WHERE run_id   = 'your-run-uuid-here'
  AND policy_id = 'POL-12345'
ORDER BY month;
```

A monotonically declining `eom_inforce` is expected as policies decrement. A jump back toward 1.0 mid-projection indicates a decrement bug.

### Cross-run field delta for variance analysis

The core variance-analysis query. Returns the month-by-month change in any field between two runs for the same policy. Rows with `abs(delta)` near zero are noise; large magnitudes are the signal.

```sql
WITH
    run_a AS (
        SELECT month, bom_account_value, coi_charge, interest_credited,
               lapse_rate, mortality_rate
        FROM policy_monthly_period
        WHERE run_id = 'run-a-uuid' AND policy_id = 'POL-12345'
    ),
    run_b AS (
        SELECT month, bom_account_value, coi_charge, interest_credited,
               lapse_rate, mortality_rate
        FROM policy_monthly_period
        WHERE run_id = 'run-b-uuid' AND policy_id = 'POL-12345'
    )
SELECT
    a.month,
    round(b.bom_account_value - a.bom_account_value, 4) AS av_delta,
    round(b.coi_charge        - a.coi_charge,         4) AS coi_delta,
    round(b.interest_credited - a.interest_credited,   4) AS int_delta,
    round(b.lapse_rate        - a.lapse_rate,          6) AS lapse_delta,
    round(b.mortality_rate    - a.mortality_rate,      6) AS mort_delta
FROM run_a a
JOIN run_b b USING (month)
WHERE abs(b.bom_account_value - a.bom_account_value) > 0.01
   OR abs(b.coi_charge        - a.coi_charge)         > 0.01
ORDER BY abs(b.bom_account_value - a.bom_account_value) DESC;
```

If the delta appears only after a specific month, the divergence is likely an assumption change (new mortality table, new lapse improvement factor) rather than a formula change.

### Aggregate by block — premium rollup

Summarizes premium collected per block per month. Useful for quickly verifying that a new run is producing plausible aggregate figures before drilling into individual policies.

```sql
SELECT
    block_id,
    sum(premium)            AS total_premium,
    sum(coi_charge)         AS total_coi,
    sum(interest_credited)  AS total_interest,
    sum(eom_inforce)        AS inforce_count
FROM policy_monthly_period
WHERE run_id = 'your-run-uuid-here'
GROUP BY block_id
ORDER BY total_premium DESC
FORMAT PrettyCompact;
```

Large discrepancies between blocks of nominally similar products indicate a block-setup issue (wrong issue-age band, wrong product file loaded).

## 9. Reserve drilldown (tracestore)

`policy_reserve_breakdown` stores per-basis reserve components and CG waterfall detail. Requires migration `06_policy_reserve_breakdown.sql`. The `component` column uses the names the recipe dispatcher produces; the `basis_name = 'cg_detail'` rows use the CG waterfall component names from `spec/tracestore/design.md` §8.

### All components for one policy, month, and basis

Returns every component the recipe emitted for a specific (policy, month, basis) triple. The `selected` component is the reported reserve; the `selected_reason_*` rows are boolean indicators (value `1.0`) showing which floor or constraint bound.

```sql
SELECT
    component,
    round(value, 4) AS value
FROM policy_reserve_breakdown
WHERE run_id     = 'your-run-uuid-here'
  AND policy_id  = 'POL-12345'
  AND month      = 42
  AND basis_name = 'statutory'
ORDER BY component;
```

Expected components for a `ul_crvm_model_reg` recipe include: `prospective_reserve`, `guaranteed_maturity_fund`, `adequacy_ratio`, `crvm_reserve`, `floor_0`, `floor_1`, `floor_2`, `nsl`, `selected`, and one `selected_reason_*`. A missing `selected` component means the recipe dispatcher did not produce a selection for this policy-month — usually indicates the policy lapsed or matured before month 42.

### Which floor binds most often (across a run)

Tells you which constraint is the effective minimum across the whole run. Useful when diagnosing why aggregate reserves shifted between runs: if `selected_reason_nsl` count increased, the NSL floor became binding for more policies.

```sql
SELECT
    component,
    count() AS binding_count
FROM policy_reserve_breakdown
WHERE run_id    = 'your-run-uuid-here'
  AND component LIKE 'selected_reason_%'
GROUP BY component
ORDER BY binding_count DESC;
```

A run where `selected_reason_floor_1` dominates is behaving differently from one where `selected_reason_nsl` dominates — even if the aggregate `selected` values look similar.

### CG waterfall detail

`basis_name = 'cg_detail'` rows carry the CG bucket balance rollforward and test results. Each row is one component of the waterfall; the full set for a GUL policy-month is 31 rows (26 numeric + 3 `premium_routed_to_*` indicators + 2 `coi_table_*` indicators).

```sql
SELECT
    component,
    round(value, 4) AS value
FROM policy_reserve_breakdown
WHERE run_id     = 'your-run-uuid-here'
  AND policy_id  = 'POL-99999'
  AND month      = 12
  AND basis_name = 'cg_detail'
ORDER BY component;
```

Key components to check: `bom_cg_total` and `eom_cg_total` should differ by roughly (premiums routed in) minus (charges deducted). `nlg_test_passed = 1.0` means the policy cleared the NLG test this month. `nlg_test_performed = 0.0` means the test was skipped (policy not in NLG period).

## 10. Variance analysis (tracestore)

`policy_calculation_trace` is the narrow value-only Stage-2 trace table. It requires both migration `07_policy_calculation_trace.sql` and the run to have been submitted with `tracestore.write_calculation_trace = true` in the run config.

This is the table that makes cross-run field-level variance analysis a single SQL instead of a filesystem walk. The `ORDER BY (run_id, policy_id, month, field, basis, phase)` on the table means the cross-run join is a sorted-merge — it is fast even at 1B+ rows per run.

### Cross-run field delta (all fields, one policy, one month)

Returns every tracked field for a single policy-month, sorted by absolute delta descending. The fields with the largest deltas are the proximate cause of the divergence; trace the formula catalog for those fields to find the upstream input that changed.

```sql
SELECT
    a.field,
    a.basis,
    a.phase,
    round(a.value, 6)             AS run_a,
    round(b.value, 6)             AS run_b,
    round(b.value - a.value, 6)  AS delta
FROM policy_calculation_trace a
INNER JOIN policy_calculation_trace b
    USING (policy_id, month, field, basis, phase)
WHERE a.run_id    = 'run-a-uuid'
  AND b.run_id    = 'run-b-uuid'
  AND a.policy_id = 'POL-12345'
  AND a.month     = 42
ORDER BY abs(b.value - a.value) DESC;
```

Fields with `delta = 0.0` are unchanged between the two runs; skip them. A non-zero `delta` on a "leaf" input field (one where `source_kind = 'assumption'` in the catalog) is the root cause. A non-zero delta on a derived field (one with a `formula_template`) is a propagated effect — trace its inputs to find the leaf.

### Single field across all months for one policy

Useful when you know which field diverged (from the query above) and want to see when the divergence starts.

```sql
SELECT
    a.month,
    round(a.value, 6)            AS run_a,
    round(b.value, 6)            AS run_b,
    round(b.value - a.value, 6) AS delta
FROM policy_calculation_trace a
INNER JOIN policy_calculation_trace b
    USING (policy_id, month, field, basis, phase)
WHERE a.run_id    = 'run-a-uuid'
  AND b.run_id    = 'run-b-uuid'
  AND a.policy_id = 'POL-12345'
  AND a.field     = 'coi_charge'
  AND a.basis     = 'current'
  AND a.phase     = 'DeductCoi'
ORDER BY a.month;
```

If the delta is zero for months 1–35 and non-zero from month 36 onward, the divergence is age-dependent (COI rates jump at an age boundary, or a lapse-improvement scale kicks in). If the delta is non-zero from month 1, the divergence is in the opening conditions or a flat assumption.

### Fields present in run B but absent from run A

A field being absent from one run means that code path did not fire for that policy. This can be expected (NLG-related fields absent on a non-NLG policy) or indicate a version difference.

```sql
SELECT
    b.field,
    b.basis,
    b.phase,
    count() AS months_in_b
FROM policy_calculation_trace b
LEFT ANTI JOIN policy_calculation_trace a
    USING (policy_id, field, basis, phase)
WHERE b.run_id    = 'run-b-uuid'
  AND a.run_id    = 'run-a-uuid'
  AND b.policy_id = 'POL-12345'
GROUP BY b.field, b.basis, b.phase
ORDER BY b.field;
```

## 11. Asset portfolio (tracestore)

`block_asset_monthly` holds asset-portfolio aggregates per (run, block, month). One row per (run_id, block_id, month) — not policy roll-ups. Requires migration `08_block_asset_monthly.sql`.

### Earned-rate trajectory over a run

The `earned_rate_monthly` column is the blended portfolio earned rate for a block in a given month. Plotting this over time shows how reinvestment risk plays out as bonds mature and cash is reinvested. In a rising-rate run, earned rate should gradually increase as old bonds are replaced; in a falling-rate run, the opposite.

```sql
SELECT
    month,
    round(earned_rate_monthly * 12, 4)    AS annualized_earned_rate,
    round(portfolio_book_value, 0)         AS book_value,
    round(earning_base, 0)                 AS earning_base
FROM block_asset_monthly
WHERE run_id   = 'your-run-uuid-here'
  AND block_id = 'your-block-id-here'
ORDER BY month;
```

If `earning_base` is drifting significantly from `portfolio_book_value`, the ALM is experiencing large policy-loan balances or other off-balance-sheet items that affect the crediting-rate base but not the bond portfolio directly.

### Coupon income breakdown vs. MTM delta over time

Separates the cash return from the mark-to-market gain or loss. In an interest-rate shock run, MTM delta in early months will be large and negative (as market values fall on rising rates) while coupon income is stable; they converge as bonds mature into par.

```sql
SELECT
    month,
    round(coupon_income_bonds_monthly, 2)  AS coupon_bonds,
    round(coupon_income_mbs_monthly, 2)    AS coupon_mbs,
    round(swap_net_income_monthly, 2)      AS swap_net,
    round(mtm_delta, 2)                    AS mtm_delta,
    round(coupon_income_bonds_monthly
          + coupon_income_mbs_monthly
          + swap_net_income_monthly
          + mtm_delta, 2)                 AS total_return
FROM block_asset_monthly
WHERE run_id   = 'your-run-uuid-here'
  AND block_id = 'your-block-id-here'
ORDER BY month;
```

A large positive `mtm_delta` in month 1 of a falling-rate run is expected. Persistent large MTM swings mid-projection suggest unusual reinvestment activity. `swap_net_income_monthly` will flip sign at the rate at which the swap's fixed leg crosses the floating leg.

### Cross-run earned-rate comparison

The asset-portfolio equivalent of the liability variance query. Reveals which months the ALM is allocating differently between two runs (e.g., a rates-up scenario vs. a rates-down scenario).

```sql
SELECT
    a.month,
    round(a.earned_rate_monthly * 12, 4) AS rate_run_a,
    round(b.earned_rate_monthly * 12, 4) AS rate_run_b,
    round((b.earned_rate_monthly - a.earned_rate_monthly) * 12, 4) AS rate_delta
FROM block_asset_monthly a
INNER JOIN block_asset_monthly b
    USING (block_id, month)
WHERE a.run_id   = 'run-a-uuid'
  AND b.run_id   = 'run-b-uuid'
  AND a.block_id = 'your-block-id-here'
ORDER BY a.month;
```

## 12. Block liability rollup (tracestore)

`v_block_liability_monthly` is a `SummingMergeTree` materialized view over `policy_monthly_period`. It aggregates the liability-side fields per (run, block, month). Note `total_policy_charges` is what the **policyholder** paid — revenue to the company — while `total_expenses_by_category` is what the **company** spent, per category. It was a single column named `total_expenses` holding the first under the second's name until migration 22. Requires migration `09_v_block_liability_monthly.sql`. Because it is a materialized view, it is populated automatically as `policy_monthly_period` rows arrive — no separate insert is needed.

### Premium, claims, and surrenders by block-month

The primary liability roll-up view. Compare across blocks or runs to find where the aggregate liability position is changing.

```sql
SELECT
    block_id,
    month,
    round(total_premium, 2)            AS premium,
    round(total_death_claims, 2)       AS death_claims,
    round(total_surrender_benefits, 2) AS surrenders,
    round(total_policy_charges, 2)     AS policy_charges,
    total_expenses_by_category         AS company_expense,
    round(inforce_count, 2)            AS inforce
FROM v_block_liability_monthly
WHERE run_id = 'your-run-uuid-here'
ORDER BY block_id, month;
```

`inforce_count` is `sum(eom_inforce)` over policies in the block — it is a fractional headcount (policies scaled by their inforce fraction) rather than a whole-number policy count. Divide by the block's starting policy count to get the retention rate.

### Sanity check: view sum vs. direct GROUP BY

The materialized view uses `SummingMergeTree`, which merges duplicate keys by summing. ClickHouse may not merge all parts immediately after insertion, so a `FINAL` modifier or explicit cross-check is prudent after a fresh run. This query compares the view's aggregated premium to the direct group-by result from the source table:

```sql
SELECT
    v.month,
    round(v.total_premium, 2)                          AS view_premium,
    round(d.direct_premium, 2)                         AS direct_premium,
    round(v.total_premium - d.direct_premium, 4)       AS discrepancy
FROM v_block_liability_monthly v
INNER JOIN (
    SELECT month, sum(premium) AS direct_premium
    FROM policy_monthly_period
    WHERE run_id   = 'your-run-uuid-here'
      AND block_id = 'your-block-id-here'
    GROUP BY month
) d USING (month)
WHERE v.run_id   = 'your-run-uuid-here'
  AND v.block_id = 'your-block-id-here'
ORDER BY v.month;
```

`discrepancy` should be zero or within floating-point rounding noise (< 0.01). A non-zero discrepancy after a few minutes indicates that ClickHouse has not yet merged the `SummingMergeTree` parts. Re-run after a short wait or add `FINAL` to the `v_block_liability_monthly` query to force a synchronous merge:

```sql
SELECT * FROM v_block_liability_monthly FINAL
WHERE run_id = 'your-run-uuid-here' AND block_id = 'your-block-id-here'
ORDER BY month;
```

### Drop tracestore data for a single run

See [§7 — Drop everything for a single run](#drop-everything-for-a-single-run). The tracestore tables (`policy_monthly_period`, `policy_reserve_breakdown`, `policy_calculation_trace`, `block_asset_monthly`) and the `v_block_liability_monthly` view are included in the consolidated cleanup recipe there.
