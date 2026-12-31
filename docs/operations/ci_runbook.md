# Tracestore Integration Test Runbook

How to seed a ClickHouse tracestore run and execute the Go ClickHouse audit
integration test (`internal/catalog/audit_equivalence_test.go::TestBuildAuditFromClickhouseHandlesMissingCatalog`).

> **Post-PR-#359 status:** `write_trace_jsonl` was retired in PR #359, and both
> the audit endpoint (`/runs/{id}/audit`) and the Stage 3 policy trace viewer
> (`trace_dispatch.go`) are strictly ClickHouse-only. The legacy JSONL-vs-ClickHouse
> equivalence tests (`TestPolicyTraceEquivalence_JSONLvsClickhouse`,
> `TestAuditEquivalence_TraceVsClickhouse`) have been retired.

## Why a dedicated inforce seed

The seed contract file [`data/contracts/integration_seed.csv`](../../data/contracts/integration_seed.csv)
is in the **inforce** format — its header starts with `policy_id`, which
`src/bin/rips-engine/contracts.rs::load_contracts` auto-detects, so each row gets
an explicit **unique** `policy_id` with a distinct profile (gender / risk class /
issue age) so block-affinity grouping does not collapse them.

## Prerequisites

- A `rips-engine` binary built from current `master`:
  `cargo build --release --bin rips-engine`.
- ClickHouse connection in the environment (`CLICKHOUSE_URL`,
  `CLICKHOUSE_DATABASE`, `CLICKHOUSE_USERNAME`, `CLICKHOUSE_PASSWORD` from `.env`)
  and native client config in `~/.clickhouse-client/config.xml` (mode `0600`).
  See root `AGENTS.md` §6 (Database access); never hardcode credentials in scripts.

```bash
set -a && source .env && set +a
```

The engine checks ClickHouse reachability before projecting and fails fast when
unreachable. Use `--dry-run` to project without ClickHouse.

## Step 1 — Seed a ClickHouse tracestore run

Run the engine with [`integration_seed_run.json`](../../rips-server/internal/catalog/testdata/integration_seed_run.json).
It enables `tracestore.write_monthly_periods`, `write_reserve_breakdowns`,
`write_block_asset_monthly`, and `write_calculation_trace` (`sample_rate: 1.0`):

```bash
# from the repo root
target/release/rips-engine run \
  --config rips-server/internal/catalog/testdata/integration_seed_run.json \
  --data-dir data
```

Note the `run_id` from the `run_completed` event.

## Step 2 — Run the ClickHouse integration tests

```bash
cd rips-server
go test -tags integration ./internal/catalog/ -v
```

## Cleanup (optional)

Prefer `rips-prune` to remove old runs cleanly across PostgreSQL, ClickHouse
(including all run-partitioned tables and materialized view inner tables), and
disk manifests. For an ad-hoc unmanaged run with no PostgreSQL `jobs` row, see
[`clickhouse_queries.md`](clickhouse_queries.md) §7 (Maintenance).
