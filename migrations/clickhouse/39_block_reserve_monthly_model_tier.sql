-- Post-Wave-4 Tier 2 (A5): persist the reserve model tier (`full_engine` vs
-- `simplified_kernel`) on every `block_reserve_monthly` row so ClickHouse and
-- the Go web/audit readers can distinguish full-mechanics engine valuations
-- from GPU/simplified-kernel valuations (including horizon-switched runs).
--
-- Pre-existing rows default cleanly to `'full_engine'`.

ALTER TABLE block_reserve_monthly
    ADD COLUMN IF NOT EXISTS model_tier LowCardinality(String) DEFAULT 'full_engine' AFTER true_up;
