-- ClickHouse Migration: Direction-change persistent storage
--
-- Persists direction-change events emitted by the ALM orchestrator's
-- DirectionChangeDetector (see insurance-core/src/alm/direction_change.rs).
-- Until now these events were emitted to stdout as JSON-lines progress events
-- and cached in-memory by the Go server (rips-server/internal/jobs/resultcache.go),
-- but evicted on job terminal state — no cross-run history existed.
--
-- This table closes that gap: the rips-engine binary buffers direction-change
-- events during the run and batch-inserts them at completion, alongside the
-- existing projection_transactions and policy_snapshots writes.
--
-- Schema design: hybrid typed-common + JSON-extras. Most variants share a
-- (prev_value, new_value, percentage_change) shape, so those are typed
-- columns. Variant-specific fields live in `extras` JSON, keyed per `kind`.
-- This lets future variants land without a schema migration (VM-21 VA
-- guarantee events, asset-side spikes, inforce data integrity drops, etc.)
-- while keeping the common analytical queries on indexed typed columns.
--
-- Per-kind `extras` shape (kept in sync with the From<&DirectionChange> impl
-- in insurance-core/src/clickhouse_client.rs):
--   reserve_jump         — extras: {} (basis_name lives in `category`)
--   av_collapse          — extras: {}
--   earned_rate_swing    — extras: {}
--   premium_shift        — extras: {}
--   assumption_fallback  — extras: {"original": str, "fallback": str, "reason": str}
--                          (policy_id lives in `category`; block_id="" and month=0
--                           because this variant is detector-independent)
--
-- Date: 2026-04-17

CREATE TABLE IF NOT EXISTS direction_changes
(
    run_id            UUID,
    block_id          String,
    month             UInt32,
    -- Discriminator: "reserve_jump" | "av_collapse" | "earned_rate_swing"
    --              | "premium_shift" | "assumption_fallback" (and future variants).
    -- LowCardinality keeps the dictionary tiny — at most a few dozen distinct
    -- values across the lifetime of the system.
    kind              LowCardinality(String),
    -- Always-populated human-readable one-liner (DirectionChange::detail()).
    detail            String,
    -- Relative magnitude of the change. 0.0 for variants that don't carry one
    -- (assumption_fallback). Indexed-friendly for ORDER BY abs() filters.
    percentage_change Float64,

    -- Common typed scalars: 4 of 5 current variants populate these.
    -- For reserve_jump: prev = expected, new = actual.
    prev_value        Nullable(Float64),
    new_value         Nullable(Float64),

    -- Common categorical: basis_name for reserve_jump, policy_id for
    -- assumption_fallback, asset_class / guarantee_type / etc. for future
    -- variants. NULL when the variant has no natural categorical.
    category          Nullable(String),

    -- Variant-specific overflow as JSON. '{}' when the variant has nothing
    -- variant-specific to record. Schema-stable: new variants extend this
    -- without a column migration. Analytical queries can filter via
    -- JSONExtractFloat / JSONExtractString.
    extras            String DEFAULT '{}',

    insert_time       DateTime64(3) DEFAULT now64(3)
)
ENGINE = MergeTree()
-- Primary index optimizes the two dominant query patterns:
--   1. List one run's events ordered by month       (single-run viewer)
--   2. Compare two runs' events at the same key     (cross-run analyzer)
-- The `(block_id, month, kind)` tail makes the join key for cross-run diffs
-- a co-located range scan rather than a full sort.
ORDER BY (run_id, block_id, month, kind);
