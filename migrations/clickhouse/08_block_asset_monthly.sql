-- ClickHouse Migration: Asset-portfolio aggregates per (run, block, month)
--
-- Each row captures the computed income and portfolio state for one ALM block
-- in one month. These fields are derived from the asset side of the ALM loop
-- (Phase 6 mark-to-market and Phase 3 earnings), NOT rolled up from liability
-- policy rows.
--
-- The 9 aggregate fields mirror what `emit_block_trace` computes in
-- `insurance-core/src/alm/mod.rs`:
--   - coupon_income_bonds_monthly  Σ (par × coupon_rate / 12) across bond holdings
--   - coupon_income_mbs_monthly    Σ (balance × coupon_rate / 12) across MBS holdings
--   - swap_net_income_monthly      Σ monthly_net_income() across IRS positions
--   - earning_base                 bond_par + mbs_balance (excludes cash, policy loans)
--   - earned_rate_monthly          total_monthly_income / earning_base (0 when base ≈ 0)
--   - portfolio_cash               AssetPortfolio.cash at month-end
--   - portfolio_book_value         AssetPortfolio.book_value at month-end
--   - portfolio_market_value       AssetPortfolio.market_value at month-end
--   - mtm_delta                    market_value(month N) − market_value(month N−1)
--
-- ORDER BY (run_id, block_id, month): supports per-block time-series queries
-- and per-run full-portfolio dumps.
--
-- PARTITION BY run_id: enables DROP PARTITION cleanup matching the existing
-- projection_transactions pattern.

CREATE TABLE IF NOT EXISTS block_asset_monthly (
    run_id    UUID,
    block_id  LowCardinality(String),
    month     UInt32,

    coupon_income_bonds_monthly Float64,
    coupon_income_mbs_monthly   Float64,
    swap_net_income_monthly     Float64,
    earning_base                Float64,
    earned_rate_monthly         Float64,
    portfolio_cash              Float64,
    portfolio_book_value        Float64,
    portfolio_market_value      Float64,
    mtm_delta                   Float64,

    insert_time DateTime64(3) DEFAULT now64(3)
) ENGINE = MergeTree()
ORDER BY (run_id, block_id, month)
PARTITION BY run_id
SETTINGS index_granularity = 8192
COMMENT 'Asset-portfolio aggregates per (run, block, month). NOT roll-ups of policies — these come from the ALM asset side.';
