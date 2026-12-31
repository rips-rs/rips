# Migrating from JSONL/CSV Trace Artifacts to Tracestore

## Summary

The tracestore feature (shipped across Slices 1–6 in `v0.1.0`) lands per-policy trace and audit data into ClickHouse, replacing the file-based artifacts that the engine previously wrote to `output/{run_id}/trace/`. The old writers — `write_trace_csvs` and `write_trace_jsonl` in `actuarial_math::common::manifest` — were deprecated as of `v0.1.0` and have been resolved in `v0.3.0`. The primary motivation is to make cross-run variance analysis possible as a single SQL rather than requiring a filesystem walk and in-process JSONL join. See `spec/tracestore/scope.md` for the full problem statement.

> **Current status (post-PR-#359):** Both `write_trace_csvs` and
> `write_trace_jsonl` have been **removed** (PR #359). The audit endpoint
> (`GET /runs/{id}/audit`) and Stage 3 policy trace viewer (`trace_dispatch.go`)
> read exclusively from ClickHouse tracestore tables (returning HTTP 503 if
> ClickHouse is not configured; there is no JSONL policy fallback). The sections
> below preserve the original `v0.1.0`–`v0.3.0` migration history for context.

## What Stays the Same During the Grace Period (v0.1.0 – v0.2.0)

The items below describe behavior during the v0.1.0–v0.2.0 grace period. In v0.3.0 the
grace period ended. See the status update callout above for the v0.3.0 outcome.

- **JSONL files are still emitted** when `tracestore.write_calculation_trace` is not explicitly enabled. The engine's dual-write path writes both ClickHouse rows and on-disk files during the deprecation window.
- **The audit endpoint (`GET /runs/{id}/audit`) still reads JSONL files by default (v0.1.0–v0.2.0).** The `tracestore.audit_source` field defaulted to `"trace"`, so the existing JSONL-backed `BuildAuditFromTrace` path was active unless you opted in to `"clickhouse"`. **In v0.3.0 this default flipped to `"clickhouse"` — see the migration guide.**
- **`write_trace_csvs` and `write_trace_jsonl` remain callable (v0.1.0–v0.2.0)** but emit a compiler deprecation warning. Internal callers that must stay on the old path during the transition carry `#[allow(deprecated)]`.
- **Existing runs on disk are not affected.** No backfill from existing `output/{run_id}/trace/` directories into ClickHouse is attempted. Old runs stay in their JSONL form permanently.

## What's New

The five new ClickHouse artifacts added by the tracestore feature:

| Artifact | Table / Object | What it replaces |
|---|---|---|
| Per-policy-month flat data | `policy_monthly_period` | Stage 1 `policy_{id}.csv` files |
| Per-basis reserve components + CG waterfall | `policy_reserve_breakdown` | Reserve sections of Stage 2 `policy_{id}.jsonl` |
| Narrow value-only trace (opt-in) | `policy_calculation_trace` | Stage 2 `policy_{id}.jsonl` full record stream |
| Asset-portfolio block aggregates | `block_asset_monthly` | Asset sections of `block_{id}.jsonl` |
| Liability roll-up (materialized view) | `v_block_liability_monthly` | Liability sections of `block_{id}.jsonl` |

Each artifact is documented in detail in `spec/tracestore/design.md`. The full DDL is in `migrations/clickhouse/05_policy_monthly_period.sql` through `09_v_block_liability_monthly.sql`.

Additionally, a per-engine-version formula catalog is written to `data/calculation_formulas/{engine_version}/catalog.toml` whenever `write_calculation_trace = true`. The catalog separates the formula templates and structural input references (which don't vary per row) from the value data (which does), so the value table stays narrow. See the "Reading the formula catalog" section below.

## Migration Recipes

### "I was reading `output/{run_id}/trace/policy_{id}.csv`"

The Stage 1 CSV has one row per projection month with the flat `MonthlyPeriod` fields: account value, premium, COI charge, interest credited, decrements, and so on. The equivalent ClickHouse query against `policy_monthly_period`:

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
    mortality_rate,
    lapse_rate,
    nlg_active,
    loan_balance,
    tax_7702_qualifies,
    tax_7702_limit,
    tax_7702_actual
FROM policy_monthly_period
WHERE run_id = 'your-run-uuid-here'
  AND policy_id = 'your-policy-id-here'
ORDER BY month;
```

This returns one row per projection month in the same order as the CSV. The full column list mirrors `flexible-engine/src/output.rs::MonthlyPeriod` minus the `reserves`, `cg_detail`, and `snapshot` fields (which live in separate tables). For the complete column reference, see the DDL in `migrations/clickhouse/05_policy_monthly_period.sql`.

### "I was reading `output/{run_id}/trace/policy_{id}.jsonl`" (Stage 2 trace)

The Stage 2 JSONL emits one `CalculationRecord` per line with `field`, `basis`, `phase`, `value`, `formula`, `inputs`, and `note`. In the new schema the value data lives in `policy_calculation_trace` and the formula/inputs/note live in the formula catalog. The equivalent query for all calculation values for a policy and month:

```sql
SELECT
    field,
    basis,
    phase,
    value
FROM policy_calculation_trace
WHERE run_id     = 'your-run-uuid-here'
  AND policy_id  = 'your-policy-id-here'
  AND month      = 42
ORDER BY field, basis, phase;
```

To recover the formula and structural inputs for any row, look up the catalog by `(engine_version, field, basis, phase)` — see "Reading the formula catalog" below for the exact pattern.

**Note:** `policy_calculation_trace` is opt-in. If the run was submitted without `tracestore.write_calculation_trace = true`, no rows will be present for that run. The JSONL files will still be on disk in that case if the run was run with the Stage 2 trace enabled.

### "I was reading `output/{run_id}/trace/block_{id}.jsonl`"

Block-level JSONL aggregates contain both asset-portfolio fields and liability roll-up fields. These are now split across two artifacts:

**Asset-portfolio fields** — query `block_asset_monthly`:

```sql
SELECT
    month,
    coupon_income_bonds_monthly,
    coupon_income_mbs_monthly,
    swap_net_income_monthly,
    earning_base,
    earned_rate_monthly,
    portfolio_cash,
    portfolio_book_value,
    portfolio_market_value,
    mtm_delta
FROM block_asset_monthly
WHERE run_id   = 'your-run-uuid-here'
  AND block_id = 'your-block-id-here'
ORDER BY month;
```

**Liability roll-up fields** — query `v_block_liability_monthly` (the materialized view over `policy_monthly_period`):

```sql
SELECT
    month,
    total_premium,
    total_death_claims,
    total_surrender_benefits,
    total_policy_charges,
    total_expenses_by_category,
    inforce_count
FROM v_block_liability_monthly
WHERE run_id   = 'your-run-uuid-here'
  AND block_id = 'your-block-id-here'
ORDER BY month;
```

`v_block_liability_monthly` is a `SummingMergeTree` materialized view that is populated automatically as `policy_monthly_period` rows arrive. If you need the full set of per-policy fields aggregated by block, query `policy_monthly_period` directly with a `GROUP BY block_id, month`.

`total_policy_charges` is the UL charge **deducted from account value** — revenue to the company, not a company expense on either basis. It was called `total_expenses` until migration 22, which is the same mislabel migration 18 removed from `block_liability_monthly`. `total_expenses_by_category` is the company's own attributable expense per category, rolled up key-wise with `sumMap`; plain `sum()` on a `Map` is rejected.

### "I was rendering the audit endpoint"

No migration is required for consumers of `GET /runs/{id}/audit`. The default behavior is unchanged: the endpoint reads the on-disk JSONL files via `BuildAuditFromTrace` and produces the same `AuditOutput` structure it always has.

When you are ready to switch a specific run to the ClickHouse-backed implementation, add the following to that run's config:

```json
{
  "tracestore": {
    "audit_source": "clickhouse"
  }
}
```

The `"clickhouse"` backend reads from `policy_monthly_period`, `policy_reserve_breakdown`, and the formula catalog to reconstruct `AuditOutput`. The two backends have been validated to produce equivalent output (see `rips-server/internal/catalog/audit_equivalence_test.go`). The switchover is fully reversible — remove or revert the field to return to JSONL-backed audits.

### "I was emitting reserve breakdowns to CSV"

Reserve component data (total per basis, NSL floor, scenario reserve, deficiency, selected reserve and selection reason, CG bucket waterfall) now lives in `policy_reserve_breakdown`. The component names used by the recipe dispatcher are:

| Component | Notes |
|---|---|
| `crvm_reserve` | CRVM base reserve |
| `floor_0`, `floor_1`, `floor_2` | Indexed floor values |
| `nsl` | Net single life reserve |
| `offset_0` | DPA or other offsets |
| `selected` | Final selected reserve (the reported figure) |
| `selected_reason_floor_1` | Indicator: floor_1 bound |
| `selected_reason_nsl` | Indicator: NSL bound |

CG waterfall detail is stored with `basis_name = 'cg_detail'`. For a complete list of CG component names, see `spec/tracestore/design.md` §8 and the DDL in `migrations/clickhouse/06_policy_reserve_breakdown.sql`.

Query for all components of one policy-month on the statutory basis:

```sql
SELECT component, value
FROM policy_reserve_breakdown
WHERE run_id     = 'your-run-uuid-here'
  AND policy_id  = 'your-policy-id-here'
  AND month      = 42
  AND basis_name = 'statutory'
ORDER BY component;
```

## Reading the Formula Catalog

The formula catalog lives at `data/calculation_formulas/{engine_version}/catalog.toml`, where `engine_version` matches the `engine_version` column in `policy_calculation_trace`. On a clean build, `engine_version` is the full git SHA. On a dirty build it is `{sha}-dirty-{build_timestamp}`.

The catalog file is TOML with one `[[entry]]` block per `(field, basis, phase)` tuple:

```toml
[[entry]]
field = "coi_charge"
basis = "current"
phase = "DeductCoi"
formula_template = "coi_charge = {nar} * {coi_rate} / {scale}"
note_template = ""

  [[entry.structural_inputs]]
  name = "nar"
  source_kind = "calc"
  source_field = "net_amount_at_risk"

  [[entry.structural_inputs]]
  name = "coi_rate"
  source_kind = "assumption"
  source_group = "coi"
  source_key_template = "age_{attained_age}_year_{policy_year}"

  [[entry.structural_inputs]]
  name = "scale"
  source_kind = "literal"
  source_value = 1000.0
```

The `(field, basis, phase)` triple is the natural key. Entries are sorted alphabetically so diffs across engine versions are readable.

**Reconstructing a `CalculationRecord` from ClickHouse + catalog:**

```python
import toml, clickhouse_driver

engine_version = "abc123def456..."  # from policy_calculation_trace row

# 1. Get the value from ClickHouse.
client = clickhouse_driver.Client('clickhouse-host')
rows = client.execute(
    "SELECT field, basis, phase, value "
    "FROM policy_calculation_trace "
    "WHERE run_id = %(run_id)s AND policy_id = %(policy_id)s "
    "  AND month = %(month)s AND field = %(field)s",
    {'run_id': run_id, 'policy_id': 'POL-12345',
     'month': 42, 'field': 'coi_charge'}
)
field, basis, phase, value = rows[0]

# 2. Load the catalog for this engine version.
catalog = toml.load(f"data/calculation_formulas/{engine_version}/catalog.toml")
entry = next(
    e for e in catalog["entry"]
    if e["field"] == field and e["basis"] == basis and e["phase"] == phase
)

# Reconstruct: value + formula_template + structural_inputs == CalculationRecord
print(f"value={value}, formula={entry.get('formula_template', '')}")
print(f"inputs={entry.get('structural_inputs', [])}")
```

## Removal Timeline

| Version | Status |
|---|---|
| `v0.1.0` (current) | Deprecation introduced. Both old and new APIs available. JSONL files still emitted by default. `write_trace_csvs` / `write_trace_jsonl` emit compiler warnings. |
| `v0.2.0` | Grace period. Deprecated APIs still available. Recommended to migrate readers and remove `#[allow(deprecated)]` from application code. |
| `v0.3.0` | **`write_trace_csvs` removed**; **`audit_source` default flipped to `"clickhouse"`**. |
| Post-`#359` (current) | **`write_trace_jsonl` removed** (PR #359); policy audit and Stage 3 policy trace viewer are strictly ClickHouse-only (`BuildAuditFromClickhouseWithOptions` / `LoadPolicyTraceFromClickhouseInDir`), and dead `BuildAuditFromTrace`/`LoadPolicyTrace` JSONL readers have been retired. |

See `CHANGELOG.md` under `[Unreleased]` for the full v0.3.0 breaking changes, reverted
deprecations, and migration notes. See `docs/migrations/audit-source-default-flip.md` for
the audit-source operator guide.

## Operational FAQ

### What if the catalog file for an old run's `engine_version` is not present?

Catalog files are checked into git and are never deleted. Any `engine_version` ever produced has its catalog recoverable from git history with `git show {sha}:data/calculation_formulas/{sha}/catalog.toml`. If you cannot access git, the `GET /runs/{id}/audit` endpoint with `audit_source = "clickhouse"` will return the value data but will include a non-blocking warning banner: `"catalog version {engine_version} not available — values are correct, formula reconstruction is not"`. The `AuditOutput.CatalogStatus` field will be `"Missing"` rather than `"Available"`.

For production regulated deployments, the engine binary ships with its catalog file as a release artifact alongside the binary. Check the GitHub release assets for `catalog-{sha}.toml` if you need it without a git clone.

### How do I drop all ClickHouse data for a single run?

Each of the four tables is partitioned by `run_id`, so partition drops are O(1) and do not scan other runs' data. Run each statement separately:

```sql
ALTER TABLE policy_monthly_period      DROP PARTITION 'your-run-uuid-here';
ALTER TABLE policy_reserve_breakdown   DROP PARTITION 'your-run-uuid-here';
ALTER TABLE policy_calculation_trace   DROP PARTITION 'your-run-uuid-here';
ALTER TABLE block_asset_monthly        DROP PARTITION 'your-run-uuid-here';
```

**The `v_block_liability_monthly` materialized view needs its own partition drop.** A materialized view owns an inner table with its own partitions, so dropping a `policy_monthly_period` partition does **not** remove the corresponding view rows.

This page previously said the opposite. It was wrong, and the evidence was sitting in the data: before migration 22 the view held 42,346 rows across 158 runs while `policy_monthly_period` held 19,766 across 133 — 25 runs whose source partitions had been pruned and whose roll-up rows were left behind.

So a prune that is meant to remove a run must also:

```sql
ALTER TABLE v_block_liability_monthly DROP PARTITION 'your-run-uuid-here';
```

This matters beyond disk: a run an operator believes deleted stays queryable in the view.

### How do I verify equivalence between the JSONL-backed and ClickHouse-backed audit outputs on my own runs?

Run the integration equivalence test against a run that has both JSONL files on disk and ClickHouse tracestore data:

```bash
cd rips-server && go test -tags=integration \
    -run TestAuditEquivalence \
    ./internal/catalog/... \
    -count=1
```

The test compares `BuildAuditFromTrace` against `BuildAuditFromClickhouse` field-by-field and reports the first divergent `(policy_id, month, field)` path if any mismatch is found. A passing test means the two backends are byte-identical on that run and you can safely flip `audit_source = "clickhouse"` for production.

### Can two projection runs write to the tracestore concurrently?

Yes. `PARTITION BY run_id` on each table means concurrent runs with different `run_id` values write to isolated partitions. ClickHouse handles concurrent inserts cleanly — the existing `projection_transactions` table has been written by 5 concurrent runs simultaneously without issue. There is no locking or coordination overhead between runs.

### What happens if ClickHouse is unreachable when the engine tries to flush?

The tracestore writers are non-fatal. Each writer independently logs a `tracing::warn!` with the run ID, writer name, and error message, then allows the run to complete. The run's JSONL files are still written to disk (during the grace period). The run manifest will record `ok: false` for the failed writer. You can re-run the projection once ClickHouse is available; drop the partial partition first (see above) to avoid duplicate rows.

### My tool reads specific field names from the Stage 1 CSV header. Are the column names identical in `policy_monthly_period`?

Yes, the column names match the `MonthlyPeriod` field names from `flexible-engine/src/output.rs` directly (snake_case). The only exception is that the CSV did not include `block_id` (which was added specifically for the ClickHouse table to support the `v_block_liability_monthly` materialized view). The `insert_time` column is also ClickHouse-only — it is not in the CSV.
