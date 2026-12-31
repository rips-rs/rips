-- Migration 07: policy_calculation_trace
--
-- Narrow value-only Stage-2 trace table. Stores one row per
-- (run_id, policy_id, month, field, basis, phase) for every
-- CalculationRecord emitted during a projection run when
-- write_calculation_trace = true (opt-in, default false).
--
-- No formula, inputs, or note columns — those live in the formula
-- catalog at data/calculation_formulas/{engine_version}/catalog.toml.
-- engine_version links this table to the correct catalog file.
--
-- Per-row size ≈ 76 bytes uncompressed; ≈ 15-20 bytes compressed
-- under LZ4 + LowCardinality dictionary encoding.
--
-- Variance-analysis query shape:
--   SELECT a.value, b.value, b.value - a.value AS delta
--   FROM policy_calculation_trace a
--   INNER JOIN policy_calculation_trace b
--     USING (policy_id, month, field, basis, phase)
--   WHERE a.run_id = ? AND b.run_id = ?
--
-- PARTITION BY run_id enables O(1) DROP PARTITION cleanup:
--   ALTER TABLE policy_calculation_trace DROP PARTITION '<run_id>'

CREATE TABLE IF NOT EXISTS policy_calculation_trace
(
    run_id          UUID,
    engine_version  LowCardinality(String),  -- git SHA from BuildInfo.engine_version_key()
    policy_id       String,
    month           UInt32,
    field           LowCardinality(String),  -- CalculationRecord.field
    basis           LowCardinality(String),  -- ProjectionBasis variant name
    phase           LowCardinality(String),  -- CyclePhase variant name
    value           Float64,
    insert_time     DateTime64(3) DEFAULT now64(3)
) ENGINE = MergeTree()
ORDER BY (run_id, policy_id, month, field, basis, phase)
PARTITION BY run_id
SETTINGS index_granularity = 8192
COMMENT 'Narrow value-only Stage-2 trace. No formula/inputs inline — those live in the formula catalog keyed on engine_version.';
