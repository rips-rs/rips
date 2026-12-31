-- ClickHouse Migration: Per-policy per-basis reserve components + CG waterfall detail
--
-- Persists two kinds of data into a single table (per SCHEMA-10):
--
--   1. Per-basis reserve totals  — one row per (run_id, policy_id, month, basis_name)
--      with component = 'total' and value = MonthlyPeriod.reserves[basis_name].
--
--   2. CG bucket waterfall detail — when MonthlyPeriod.cg_detail is Some, emit
--      ~31 component rows per policy-month with basis_name = 'cg_detail'.
--      See design.md §8 for the full component enumeration.
--
-- ORDER BY (run_id, policy_id, month, basis_name, component): supports per-policy
-- reserve lookups and per-basis drilldown without additional indexes.
--
-- PARTITION BY run_id: enables DROP PARTITION cleanup matching the existing
-- projection_transactions pattern.
--
-- basis_name = 'cg_detail' is a special-case marker, not a real actuarial basis.
-- It re-uses this table for CG waterfall data (same row shape: component + value)
-- avoiding a sixth table. See design.md §2.2 and §8.

CREATE TABLE IF NOT EXISTS policy_reserve_breakdown (
    run_id     UUID,
    policy_id  String,
    month      UInt32,
    basis_name LowCardinality(String),  -- 'statutory' | 'tax' | 'cg_detail' | ...
    component  LowCardinality(String),  -- 'total' for basis rows; field name for cg_detail rows
    value      Float64,
    insert_time DateTime64(3) DEFAULT now64(3)
) ENGINE = MergeTree()
ORDER BY (run_id, policy_id, month, basis_name, component)
PARTITION BY run_id
SETTINGS index_granularity = 8192
COMMENT 'Per-basis reserve component values + CG waterfall detail per policy-month.';
