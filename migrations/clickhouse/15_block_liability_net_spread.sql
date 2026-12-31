-- ClickHouse Migration: net interest spread on block_liability_monthly
--
-- Adds a materialized `net_spread` column (the carrier's gross interest
-- margin, earned_rate − credited_rate) to the block-level liability table, so
-- the margin can be queried/charted directly instead of being recomputed from
-- the two rate columns each time.
--
-- Additive and backward-compatible: ADD COLUMN ... DEFAULT 0 leaves existing
-- partitions readable (pre-feature rows report 0). Apply before deploying the
-- engine build that writes the column (the Rust `ClickhouseBlockLiability`
-- insert names `net_spread`, so the column must exist on a tracestore-on run).
--
-- IF NOT EXISTS keeps the migration re-runnable.

ALTER TABLE block_liability_monthly
    ADD COLUMN IF NOT EXISTS net_spread Float64 DEFAULT 0 AFTER earned_rate;
