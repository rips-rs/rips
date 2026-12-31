-- ClickHouse Migration: System-level error capture (no run_id)
--
-- Persists errors that occur outside a projection context: HTTP handler
-- panics / 5xx responses, template render failures, pre-projection
-- validation errors (engine events before any progress event), stale-worker
-- reaper events, aggregation failures, and prune failures.
--
-- PARTITION BY toYYYYMM(occurred_at) enables monthly partition management
-- and efficient time-range queries -- appropriate for out-of-projection
-- events that have a natural time axis.
--
-- TTL: 3 months (quarterly cycle). No run_id column by design (explicit
-- boundary in scope.md REQ-NFR-006).
--
-- Date: 2026-05-11

CREATE TABLE IF NOT EXISTS system_errors
(
    occurred_at     DateTime64(3)             COMMENT 'Wall-clock time of the error.',
    source          LowCardinality(String)    COMMENT 'Origin: http_handler_panic | http_handler_5xx | template_render_failure | pre_projection_validation | worker_registration | worker_heartbeat_stale | aggregation_failure | prune_failure',
    severity        LowCardinality(String)    COMMENT 'warning | error | critical. Panics -> critical; non-fatal background errors -> warning.',
    message         String                    COMMENT 'Human-readable error description.',
    details         String DEFAULT '{}'       COMMENT 'JSON object with supplementary fields.',
    component       LowCardinality(String)    COMMENT 'Server subsystem: web | jobs | ledger | prune | reaper',
    insert_time     DateTime64(3) DEFAULT now64(3) COMMENT 'Server-side insertion timestamp.'
)
ENGINE = MergeTree()
ORDER BY (occurred_at, source)
PARTITION BY toYYYYMM(occurred_at)
TTL occurred_at + INTERVAL 3 MONTH DELETE
SETTINGS index_granularity = 8192
COMMENT 'System-level errors with no run context. Time-partitioned for efficient range queries.';
