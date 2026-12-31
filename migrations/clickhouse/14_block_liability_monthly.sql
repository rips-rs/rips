-- ClickHouse Migration 14: block-level liability detail (block-liability-detail / #89)
--
-- Two tables emitted directly by the engine from `MonthlyBlockResult`, ungated
-- by audit (contrast `v_block_liability_monthly`, the audited-subset view over
-- `policy_monthly_period`). This is the always-on, assumption-sensitive
-- block-level liability data that makes run-set sweep variants comparable.
--
-- One row per (run_id, block_id, month) for scalars; one row per
-- (run_id, block_id, month, basis_name) for reserves. Plain MergeTree (NOT
-- SummingMergeTree): the engine emits one already-aggregated row per
-- block-month, mirroring `block_asset_monthly`.
--
-- Cardinality: blocks × months (scalars) + blocks × months × bases (reserves) —
-- negligible vs the per-policy tables. PARTITION BY run_id for O(1)
-- DROP PARTITION cleanup. IF NOT EXISTS for re-runnable migration.

CREATE TABLE IF NOT EXISTS block_liability_monthly (
    run_id                   UUID,
    block_id                 LowCardinality(String),
    month                    UInt32,
    total_premium            Float64,
    total_death_claims       Float64,
    total_surrender_benefits Float64,
    total_expenses           Float64,
    net_cash_flow            Float64,
    total_account_value      Float64,
    total_policy_loans       Float64,
    inforce                  Float64,
    policy_count             UInt32,
    credited_rate            Float64,
    earned_rate              Float64,
    insert_time              DateTime64(3) DEFAULT now64(3)
) ENGINE = MergeTree()
ORDER BY (run_id, block_id, month)
PARTITION BY run_id
SETTINGS index_granularity = 8192
COMMENT 'All-policy block liability roll-up per (run, block, month), emitted by the engine (ungated by audit). `inforce` is fractional surviving lives (Σ eom_inforce); `policy_count` is the integer record count. Contrast v_block_liability_monthly = audited-subset SummingMergeTree view over policy_monthly_period.';

CREATE TABLE IF NOT EXISTS block_reserve_monthly (
    run_id      UUID,
    block_id    LowCardinality(String),
    month       UInt32,
    basis_name  LowCardinality(String),
    reserve     Float64,
    insert_time DateTime64(3) DEFAULT now64(3)
) ENGINE = MergeTree()
ORDER BY (run_id, block_id, month, basis_name)
PARTITION BY run_id
SETTINGS index_granularity = 8192
COMMENT 'Per-basis block reserve totals per (run, block, month). SPARSE: a row exists only for a basis present in MonthlyBlockResult.total_reserves for that block-month (reserves run at the inner-loop valuation cadence). An ABSENT (block, month, basis) is NOT a zero reserve — consumers must not read missing rows as 0.';
