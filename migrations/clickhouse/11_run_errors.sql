-- ClickHouse Migration: Per-projection-run error capture
--
-- Persists errors that occur while a projection run is executing, keyed
-- by run_id. Sources: Rust engine panics (via panic-file post-mortem read
-- in runner.go), run_failed and validation_error events emitted during
-- the projection loop, and distributed-worker dispatch failures.
--
-- PARTITION BY run_id enables O(1) DROP PARTITION cleanup matching the
-- projection_transactions / block_asset_monthly pattern.
--
-- TTL: 3 months covers a quarterly actuarial review cycle.
-- source and severity are LowCardinality -- dictionary is bounded by the
-- fixed enum set; the encoding halves storage on these columns.
--
-- Date: 2026-05-11

CREATE TABLE IF NOT EXISTS run_errors
(
    run_id          UUID                      COMMENT 'Groups all errors for a single projection run.',
    job_id          UUID                      COMMENT 'PostgreSQL jobs.id for cross-system correlation.',
    occurred_at     DateTime64(3)             COMMENT 'Wall-clock time of the error, millisecond precision.',
    source          LowCardinality(String)    COMMENT 'Origin: engine_panic | engine_run_failed | engine_validation_error | worker_dispatch_failure',
    phase           LowCardinality(String)    COMMENT 'Lifecycle position: in_projection | post_run',
    severity        LowCardinality(String)    COMMENT 'error | critical. critical for panics and hard runtime failures.',
    message         String                    COMMENT 'Human-readable error description. Empty string when unavailable.',
    details         String DEFAULT '{}'       COMMENT 'JSON object with supplementary fields. Default empty object.',
    engine_version  LowCardinality(String)    COMMENT 'BuildInfo::engine_version_key(). Empty for Go-side errors without engine version.',
    worker_id       LowCardinality(String)    COMMENT 'Worker name/ID. Empty for coordinator-side errors.',
    insert_time     DateTime64(3) DEFAULT now64(3) COMMENT 'Server-side insertion timestamp.'
)
ENGINE = MergeTree()
ORDER BY (run_id, occurred_at)
PARTITION BY run_id
TTL occurred_at + INTERVAL 3 MONTH DELETE
SETTINGS index_granularity = 8192
COMMENT 'Per-run error events captured during projection execution. Keyed by run_id; DROP PARTITION for cleanup.';
