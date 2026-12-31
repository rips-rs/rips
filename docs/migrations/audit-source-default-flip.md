# Migration: `audit_source` Default Change to `"clickhouse"` (v0.3.0)

> **Historical note (superseded by PR #359):** This guide documented the v0.3.0
> transition when JSONL fallback was still active. PR #359 subsequently retired
> `write_trace_jsonl`, and `rips-server` now serves `/runs/{id}/audit` and the
> Stage 3 policy trace viewer exclusively from ClickHouse (HTTP 503 if
> ClickHouse is unconfigured; no JSONL fallback). The legacy `BuildAuditFromTrace`
> and `LoadPolicyTrace` Go readers have been retired.

## What Changed

Starting with v0.3.0, the `TracestoreConfig::default()` in the Rust engine sets
`audit_source` to `"clickhouse"` instead of `"trace"`. This means new runs
submitted after deploying this version will use ClickHouse as the read path for
the Stage 3 formula trace viewer (all four `runTrace*` handlers in `rips-server`)
and the audit endpoint (`GET /runs/{id}/audit`).

The prior default was `"trace"`, which routed all audit and trace reads to
on-disk JSONL files in `output/runs/{run_id}_trace/`.

## Are You Affected?

You are affected if any of the following apply:

1. **You have scripts or tools that read JSONL files directly for audit data.**
   If you parse `output/runs/{run_id}_trace/policy_*.jsonl` to get per-policy
   calculation values, those files are still written (see "JSONL files remain
   durable" below), but new runs will default to ClickHouse as the viewer's data
   source. Your scripts continue to work — the on-disk files are unchanged.

2. **You have a deployment where ClickHouse is not configured.** If `rips-server`
   starts without a ClickHouse connection (`chClient == nil`), runs that request
   the trace viewer or audit endpoint with `audit_source = "clickhouse"` will
   receive HTTP 503 instead of silently falling back to JSONL. Set
   `"audit_source": "trace"` explicitly for all new runs, or configure a
   ClickHouse connection.

3. **You submit runs that have a `tracestore` block without an explicit
   `audit_source` field.** Those runs previously defaulted to `"trace"`;
   after this change they default to `"clickhouse"`.

## Pre-Existing Runs Are Unaffected

Runs created before this version was deployed are not affected:

- If the stored run config has no `tracestore` block, `auditSourceForRun` in
  `rips-server` returns `""`, which routes to the JSONL path.
- If the stored run config has `"audit_source": "trace"` explicitly, it continues
  to use the JSONL path.
- If the stored run config has `"audit_source": "clickhouse"` explicitly, it
  already used ClickHouse and continues to do so.

No data migration, no re-running of projections, and no config changes are needed
for runs that already exist.

## How to Keep New Runs on the JSONL Path

If you want new runs to use the JSONL path even after this version is deployed,
set `"audit_source": "trace"` in the `tracestore` block of the run config:

```json
{
  "projection_date": "2026-01-01",
  "tracestore": {
    "write_monthly_periods": true,
    "audit_source": "trace"
  }
}
```

This per-run override takes precedence over the compiled-in default and is fully
reversible — remove the field or change it to `"clickhouse"` at any time.

## Historical Note on JSONL Files (Retired in PR #359)

During v0.3.0, on-disk policy JSONL files (`write_trace_jsonl`) were temporarily
retained alongside ClickHouse. PR #359 later retired `write_trace_jsonl` in favor
of ClickHouse-only policy tracing (`policy_monthly_period`,
`policy_reserve_breakdown`, `policy_calculation_trace`). Setting
`"audit_source": "trace"` is retained only for schema compatibility on stored
run configs and no longer routes the audit or policy trace UI to disk JSONL.

## Rollback

To roll back the default for new runs without redeploying the binary, set
`"audit_source": "trace"` in the `tracestore` block of run configs (per-run
override, as described above). To roll back the compiled-in default in the
binary, revert the `#[default]` attribute change in `src/engine.rs` and
`TracestoreConfig::default()` in the same file — a two-line revert.
