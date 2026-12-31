-- ClickHouse Migration: Per-policy per-month flat MonthlyPeriod storage
--
-- Persists the flat `MonthlyPeriod` fields from the ALM projection engine
-- into ClickHouse for cross-run variance analysis. One row per
-- (run_id, policy_id, month).
--
-- Column list derived from `MonthlyPeriod` in
-- actuarial-math/src/flexible/output.rs. Excluded per design.md §2.1:
--   - reserves: HashMap<String, f64>       → policy_reserve_breakdown (Slice 2)
--   - bucket_detail: Vec<BucketPeriodDetail> → future per-bucket table
--   - cg_detail: Option<CgBucketPeriodDetail> → policy_reserve_breakdown (Slice 2)
--   - shadow_account_values: Vec<f64>      → future shadow-account table
--   - snapshot: Option<PeriodSnapshot>     → already in policy_snapshots
--
-- ORDER BY (run_id, policy_id, month): dominant query pattern is per-policy
-- timeline. Variance analysis joins two runs on (policy_id, month); partition
-- pruning on run_id collocates the right rows on disk.
--
-- PARTITION BY run_id: enables DROP PARTITION cleanup matching the existing
-- projection_transactions pattern.
--
-- NOTE: Migration 05 contains two statements (CREATE TABLE + ADD INDEX).
-- The run_migrations.sh HTTP path sends each statement separately to avoid
-- the multi-statement rejection on the production ClickHouse HTTP endpoint.

CREATE TABLE IF NOT EXISTS policy_monthly_period (
    run_id     UUID,
    policy_id  String,
    block_id   LowCardinality(String),
    month      UInt32,

    -- Account-value flow (Float64, dollars)
    bom_account_value           Float64,
    bom_inforce                 Float64,
    premium                     Float64,
    coi_charge                  Float64,
    expense_charges             Float64,
    interest_credited           Float64,
    death_benefit               Float64,
    death_claims                Float64,
    surrender_value             Float64,
    surrender_benefits          Float64,
    eom_account_value           Float64,
    eom_inforce                 Float64,

    -- Rates and decrements (Float64, decimal fractions)
    mortality_rate              Float64,
    lapse_rate                  Float64,
    av_released_at_death        Float64,
    av_released_at_lapse        Float64,
    present_value               Float64,

    -- NLG
    nlg_active                  UInt8,      -- 0/1

    -- Loan
    loan_balance                Float64,
    loan_new_borrowing          Float64,
    loan_repayment              Float64,
    loan_interest               Float64,
    overloan                    UInt8,      -- 0/1

    -- Maturity / withdrawal
    maturity_benefit            Float64,
    withdrawal_amount           Float64,
    withdrawal_surrender_charge Float64,
    withdrawal_fee              Float64,

    -- 7702 tax compliance
    tax_7702_qualifies          UInt8,      -- 0/1
    tax_7702_limit              Float64,
    tax_7702_actual             Float64,
    tax_7702_excess             Float64,
    premium_refund              Float64,
    cvat_db_increase            Float64,

    insert_time DateTime64(3) DEFAULT now64(3)
) ENGINE = MergeTree()
ORDER BY (run_id, policy_id, month)
PARTITION BY run_id
SETTINGS index_granularity = 8192
COMMENT 'Per-policy per-month flat MonthlyPeriod fields. The variance-analysis table.';
