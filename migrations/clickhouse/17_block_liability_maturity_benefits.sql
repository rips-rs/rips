-- ClickHouse Migration 17: maturity benefits on block_liability_monthly
--
-- The ALM march now endows a contract for its account value (net of any
-- loan) on the cycle that reaches `maturity_age` and retires it
-- (insurance-core `step_one_policy`; found building the maturity golden on
-- `ul_maturity_demo`). `BlockCashFlows.maturity_benefits_paid` carries the
-- payout into `net_cash_flow`; this column carries it into the block-level
-- liability row so the outflow is visible per (run, block, month) alongside
-- death claims and surrenders. Per-policy detail already exists as
-- `policy_monthly_period.maturity_benefit` (migration 05).
--
-- Additive and backward-compatible: ADD COLUMN ... DEFAULT 0 leaves existing
-- partitions readable (pre-feature rows report 0 — every run before the
-- maturity golden; the golden's own first persisted run `20de1d1b…` also
-- reads 0 here because it was written before the column existed). Apply
-- before deploying the engine build that writes the column (the Rust
-- `ClickhouseBlockLiability` insert names it). Applied to the production
-- cluster 2026-09-05 (CH 26.6.1).
--
-- `v_block_liability_monthly` (the audited-subset SummingMergeTree view over
-- policy_monthly_period) is deliberately NOT changed: its consumer
-- (rips-server fetchBlockLiability) sources maturity directly from
-- policy_monthly_period, the same way it already sources total_account_value.
--
-- IF NOT EXISTS keeps the migration re-runnable.

ALTER TABLE block_liability_monthly
    ADD COLUMN IF NOT EXISTS total_maturity_benefits Float64 DEFAULT 0 AFTER total_surrender_benefits;
