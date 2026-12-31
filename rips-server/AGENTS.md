# rips-server — Go Coordination Service + Audit Evidence Portal

Multi-user job management with PostgreSQL-backed state, distributed worker architecture, and consolidated audit evidence portal.

For per-slice implementation history, see [docs/implementation/completed_features.md](../docs/implementation/completed_features.md) and [docs/migrations/audit-source-default-flip.md](../docs/migrations/audit-source-default-flip.md).

## Building & Running
```bash
cd rips-server && go build -o ../target/rips-server ./cmd/server/
cd rips-server && go build -o ../target/rips-worker ./cmd/worker/

# Server
RIPS_ENGINE_BINARY=target/release/rips-engine RIPS_DATA_DIR=data RIPS_OUTPUT_DIR=output ./target/rips-server

# Worker
RIPS_SERVER_URL=http://server:8080 RIPS_ENGINE_BINARY=rips-engine DB_HOST=dbhost ./target/rips-worker
```

## Configuration
- PostgreSQL: `DB_HOST`, `DB_PORT`, `DB_NAME`, `DB_USERNAME`, `DB_PASSWORD` (`.env`)
- Worker: `RIPS_WORKER_MODE` (`local` | `remote` | `hybrid`), `RIPS_WORKER_CONCURRENCY`, `RIPS_WORKER_CAPACITY`, `RIPS_WORKER_NAME`, `RIPS_INTERNAL_API_KEY`
- ClickHouse: `CLICKHOUSE_URL`, `CLICKHOUSE_DATABASE`, `CLICKHOUSE_USERNAME`, `CLICKHOUSE_PASSWORD`
- Aggregation: `RIPS_AGGREGATION_ENABLED=true` (async ClickHouse → PostgreSQL ledger rollup after job completion)

## Architecture & Core Surfaces
- **Distributed dispatch**: PostgreSQL `FOR UPDATE SKIP LOCKED` + `pg_notify`, 45s stale-worker reaper, tar.gz data bundle with ETag caching, SSE progress streaming, multipart result upload, `/api/internal/*` bearer auth.
- **Engine provenance & drift check**: workers probe `rips-engine version --json` at startup (`workers.engine_build`; nil/dash on failure so rolling upgrades aren't blocked). `/runs/{id}/verify` compares `RunManifest.engine_build` against server startup probe (`classifyEngineDrift`). Pinned across Go/Rust by `TestEngineBuildJSONRoundTrip` ↔ `build_info_serializes_as_stable_json_shape`.
- **Job & Run-Set API**: `/api/jobs*` (create, list, detail, cancel, SSE events, live-results), `/api/jobs/run-set`, `/api/jobs/run-set/preview`, `/jobs/new-set/upload` (TOML upload, cap 100 vs manual form cap 5), `/api/jobs/run-sets/{id}/cancel`, `/api/workers`.
- **DIRSA shocks**: `internal/engine/dirsa.go` is the single source of truth for the canned shock catalog shared by DIRSA multi-select and scenario `rate_shock`.
- **Contract data sources (`internal/contractsource/`)**: `CSVSource` (`data/contracts/`) and `PostgresSource` (`pgxpool` valuation snapshots); Go lists metadata, Rust reads directly.
- **Audit Portal & Trace Viewer (`internal/catalog/`, `internal/web/`)**: startup metadata loaded via `rips-engine inspect` (single source of truth). `BundleView.section_status` comes from Rust (`flexible_engine::assumption_bundle::section_statuses`) — do not re-declare consumed/schema-only maps in Go.

## Cross-Language & Operational Invariants

1. **Go↔Rust `RunConfig` parity**: pinned by `tests/golden/run_config_full.json` ↔ `run_config_golden_is_exhaustive` (`src/engine.rs`) ↔ `TestRunConfigGoldenRoundTrip` (`internal/jobs/runconfig_golden_test.go`). Any new Rust `RunConfig` field must update all three. Fresh JSON intake (`POST /api/jobs`, run-set create/preview, TOML upload) uses `DisallowUnknownFields`; stored-blob re-reads stay lenient for backward compatibility.
2. **Non-zero / `true` Rust defaults & `u64` seeds across JSON**: Any Go `RunConfig` field whose Rust serde default is non-zero or `true` (including `TracestoreConfig` booleans `write_monthly_periods`, `write_reserve_breakdowns`, `write_block_asset_monthly`, `write_block_liability_monthly`, `write_block_scenario_reserve`, plus numeric/config defaults such as `premium_factor`, `credit_spread_grading_months`, and `direction_change_detection`) must use a pointer type (no value-type `omitempty`) so explicit `0`/`false` survives serialization. Pass-through JSON rewrites (e.g., worker `writeConfig`) must use `map[string]json.RawMessage` rather than `map[string]any` so `uint64` seeds `> 2^53` are not corrupted via `float64`.
3. **Audit & trace source routing**: ClickHouse-only (`BuildAuditFromClickhouseWithOptions`, `LoadPolicyTraceFromClickhouseInDir`, `LoadPolicyTraceMonthsFromClickhouseInDir`). Both `/runs/{id}/audit` and the Stage 3 trace viewer return **HTTP 503** if `chClient == nil` rather than silently hiding misconfiguration. PR #359 retired `write_trace_jsonl` and there is no policy JSONL fallback (on-disk JSONL remains only for block/holding traces via `LoadBlockTrace`/`LoadHoldingTrace`).
   - `policy_monthly_period` / `policy_reserve_breakdown` are gated by `AuditConfig` (`sample_rate` / `policy_ids`); `block_asset_monthly` / `block_liability_monthly` are ungated.
   - Do not emit `premium_refund` flat records in `trace_clickhouse.go` (CH column is pool-level vs per-contract trace record).
4. **Run-sets (`runset_store.go`, `merge.go`)**: RFC 7396 merge-patch capped at depth 32, followed by strict typed unmarshal (`DisallowUnknownFields`). `CreateRunSetTx` inserts the run-set and child jobs directly as `queued` in a single `pgx.Batch` transaction and commits before `pg_notify` wakes workers. `jobs.run_set_id` uses `ON DELETE SET NULL`.
5. **Error capture & subprocess failure ladder**:
   - HTTP middleware `errorCaptureRecoverer` records panics (`http_handler_panic`) and non-panic 5xx responses (`system_errors`); CH unavailability renders `/errors/runs` at HTTP 200 with a banner.
   - Subprocess failure priority in `jobs.buildFailureMessage`: `run_failed` event → `LastValidationError` → stderr 8KB tail → generic fallback (`manager.executeJob` prefers stderr tail on non-ExitError crashes/signals).
   - New engine pre-flight errors in `src/bin/rips-engine/*.rs` must call `writer.validation_error(...)` and return non-zero `ExitCode` (1) so Go surfaces them automatically.
6. **Testing notes**:
   - Live ClickHouse integration tests (e.g. `TestBuildAuditFromClickhouseHandlesMissingCatalog`) are `//go:build integration` (`cd rips-server && go test -tags=integration ./internal/catalog/ -v`).
   - Standalone `go test ./...` uses whichever of `target/{release,debug}/rips-engine` has the newer mtime — rebuild `rips-engine` after `RunConfig` changes.
7. **Real-binary contract tests**: Every Rust↔Go JSON surface (`inspect`, `ProgressEvent`, `RunConfig`, `gpu-info`) must have a round-trip test against actual `rips-engine` output — never rely solely on hand-constructed Go structs.
8. **Exit-code & panic telemetry parity (local & remote)**: Route every non-zero, non-cancelled engine exit code other than validation (`1`) — including Rust panic (`101`) and signals (`-1`) — through the failure handler (`buildFailureMessage` + `engine_panic` persistence). Preserve `{job_id}_panic.json` (or send `PanicInfo` in-band) until remote `uploadOutputs` completes; never delete it before upload.
9. **No HTTP 200 / silent success on failed I/O, upload, or render**: Buffer HTML template execution into a `bytes.Buffer` before writing HTTP headers (never stream `ExecuteTemplate(w, ...)` directly to `w`). Fail or retry on remote artifact upload and terminal progress POST errors (using a dedicated streaming/upload timeout separate from short RPC timeouts), write uploads atomically via temp file + rename, wrap all JSON handlers in `http.MaxBytesReader`, and enforce `uuid.Parse` / identifier sanitization on all path- and `Content-Disposition`-interpolated IDs.
10. **Single form/runner/client path & product-enum lockstep**: Share one strict form parser (`strconv`, escaped errors), one subprocess runner, and one ClickHouse/PostgreSQL client initializer across `cmd/server`, `cmd/worker`, and `cmd/audit-workbook` (closing connections on `Ping` failure). Keep PostgreSQL product-type `CHECK` constraints and Go `productFamilyFromType` updated in lockstep when adding a product family.
