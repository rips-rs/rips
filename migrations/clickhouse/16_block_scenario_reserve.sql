-- ClickHouse Migration: Computed scenario-based reserve (CALM / Bermuda SBA)
--
-- A post-process output: for a configured block, at a short window of valuation
-- months (default: the first year), the scenario-based reserve is the present
-- value of the block's net liability cash-flow tail at the binding prescribed
-- scenario's net earned rate — the closed-form CALM / SBA short-cut. One row per
-- (run, block, valuation_month, name).
--
-- This is a CANDIDATE value (whether it is the binding reserve is decided
-- downstream); it does not alter projected reserves. See
-- `spec/scenario-based-reserve/` and `insurance-core/src/alm/scenario_reserve.rs`.
--
-- Columns:
--   valuation_month   the firing date the reserve is computed as-of
--   reserve_value     reported value per consumption_mode (level, or top-up)
--   consumption_mode  'report_only' | 'adjustment_top_up'
--   binding_scenario  label of the prescribed scenario that maximised the PV
--   r_base            formula reserve netted against (0 for report_only)
--   truncated         1 when the projection did not reach liability runoff
--
-- ORDER BY (run_id, block_id, valuation_month): per-block "unfolding" series.
-- PARTITION BY run_id: DROP PARTITION cleanup matching the other tracestore tables.

CREATE TABLE IF NOT EXISTS block_scenario_reserve (
    run_id           UUID,
    block_id         LowCardinality(String),
    valuation_month  UInt32,
    name             LowCardinality(String),

    reserve_value    Float64,
    consumption_mode LowCardinality(String),
    binding_scenario LowCardinality(String),
    r_base           Float64,
    truncated        UInt8,

    insert_time DateTime64(3) DEFAULT now64(3)
) ENGINE = MergeTree()
ORDER BY (run_id, block_id, valuation_month, name)
PARTITION BY run_id
SETTINGS index_granularity = 8192
COMMENT 'Computed scenario-based reserve (CALM/SBA) per (run, block, valuation_month). Post-process candidate value; does not alter projected reserves.';
