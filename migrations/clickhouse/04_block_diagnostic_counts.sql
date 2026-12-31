-- ClickHouse Migration: Block-aggregated per-policy diagnostic counts
--
-- Persists block-level rollups of per-policy diagnostics emitted by the
-- engine's `DiagnosticCollector` (see insurance-core/src/diagnostics.rs).
-- The `direction_changes` table (migration 03) handles per-block-month
-- direction-change events; this table covers the parallel surface for
-- per-policy diagnostics: NegativeAccountValue, ReserveCalculationFailed,
-- PolicyStepFailed, etc.
--
-- Cardinality consideration: per-policy diagnostics fire at
-- (policy_id, month) granularity, which is roughly O(policies × months)
-- per run — too high for cross-run fingerprinting where the same
-- natural key needs to recur. We aggregate to the block level
-- (block × month × category) before persisting, which gives ~10 ×
-- 600 × 5 ≈ 30K rows per run worst case and keeps the natural key
-- coarse enough that the same (block, month, category) recurs across
-- runs — same shape that makes direction-change pattern fingerprinting
-- work.
--
-- We keep up to 5 sample policy_ids per (block, month, category) for
-- in-run drill-down — auditors who need the exact policy list go to
-- the run's diagnostic snapshot in memory or the trace JSONL; this
-- table is for cross-run patterns, not exhaustive per-policy history.
--
-- Date: 2026-04-26

CREATE TABLE IF NOT EXISTS block_diagnostic_counts
(
    run_id            UUID,
    block_id          String,
    month             UInt32,
    -- Discriminator: matches `DiagnosticCategory::variant_name()` from
    -- insurance-core/src/diagnostics.rs. LowCardinality keeps the
    -- dictionary tiny — the persisted set is intentionally small (the
    -- engine filters to per-policy categories at aggregation time).
    category          LowCardinality(String),
    -- Highest severity seen across the aggregated diagnostics in this
    -- (run, block, month, category) tuple. Persisted as the enum's
    -- variant name (Info | Warning | Error | Critical).
    severity          LowCardinality(String),
    -- Count of distinct (policy_id, month) diagnostics rolled up into
    -- this row. Indexed-friendly for ORDER BY and threshold filters.
    count             UInt32,
    -- Up to 5 sample policy_ids — comma-separated, no quoting (policy
    -- ids are alphanumeric / UUID-shaped). When the aggregation has
    -- more than 5 trips, the remainder are dropped; auditors who need
    -- the full list go to the in-memory snapshot or the trace JSONL.
    sample_policy_ids String,

    insert_time       DateTime64(3) DEFAULT now64(3)
)
ENGINE = MergeTree()
-- Primary index: same shape as direction_changes — single-run viewer
-- range-scans on `run_id`, cross-run patterns range-scan on the
-- `(block_id, month, category)` tail.
ORDER BY (run_id, block_id, month, category);
