-- ClickHouse Migration: Block-level liability roll-up materialized view
--
-- Derives per-block liability aggregates from policy_monthly_period via a
-- SummingMergeTree materialized view. The view is insert-triggered: every
-- new policy_monthly_period row fires the view's SELECT and contributes to
-- the sum. Background merges keep the physical row count bounded.
--
-- POPULATE backfills from any rows already in policy_monthly_period so this
-- migration is safe to apply after runs have already written the base table.
--
-- Column mapping:
--   sum(premium)            → total_premium
--   sum(death_claims)       → total_death_claims
--   sum(surrender_benefits) → total_surrender_benefits
--   sum(expense_charges)    → total_expenses
--   sum(eom_inforce)        → inforce_count
--
-- READ-3 contract: view values must be within 0.01 of a direct GROUP BY
-- against policy_monthly_period on the same dataset.
--
-- SCHEMA-6: SummingMergeTree with ORDER BY (run_id, block_id, month);
-- PARTITION BY run_id for DROP PARTITION cleanup.
-- SCHEMA-7: IF NOT EXISTS for re-runnable migration.

CREATE MATERIALIZED VIEW IF NOT EXISTS v_block_liability_monthly
ENGINE = SummingMergeTree()
ORDER BY (run_id, block_id, month)
PARTITION BY run_id
TTL insert_time + INTERVAL 3 MONTH DELETE
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1
POPULATE AS
SELECT
    run_id,
    block_id,
    month,
    sum(premium)            AS total_premium,
    sum(death_claims)       AS total_death_claims,
    sum(surrender_benefits) AS total_surrender_benefits,
    sum(expense_charges)    AS total_expenses,
    sum(eom_inforce)        AS inforce_count,
    now()                   AS insert_time
FROM policy_monthly_period
GROUP BY run_id, block_id, month;
