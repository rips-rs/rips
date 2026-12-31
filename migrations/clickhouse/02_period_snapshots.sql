-- ClickHouse Migration: Enhanced Period State Snapshots
-- Extends the initial policy_snapshots table with detailed state fields
-- for point-in-time queries and mid-projection checkpointing.
-- Date: 2026-04-02

-- Drop the initial skeleton table and recreate with full state fields.
-- The original table was a placeholder; no production data exists yet.
DROP TABLE IF EXISTS policy_snapshots;

CREATE TABLE IF NOT EXISTS policy_snapshots
(
    projection_run_id UUID,
    policy_id String,
    policy_month UInt32,

    -- Core balances
    account_value Float64,
    cumulative_premiums Float64,
    tax_basis Float64,
    death_benefit Float64,
    surrender_value Float64,
    inforce Float64,

    -- Loan state
    loan_balance Float64 DEFAULT 0,
    loaned_av Float64 DEFAULT 0,

    -- NLG state
    nlg_active UInt8 DEFAULT 1,
    nlg_ever_failed UInt8 DEFAULT 0,
    nlg_accumulated_value Float64 DEFAULT 0,

    -- Tax qualification
    tax_7702_qualifies UInt8 DEFAULT 1,
    tax_7702_cumulative_glp Float64 DEFAULT 0,

    -- Bucket values (JSON array of {bucket_id, kind, value})
    bucket_values String DEFAULT '[]',

    -- Full snapshot as JSON (for fields not in dedicated columns)
    snapshot_json String DEFAULT '{}',

    -- Metadata
    attained_age_months UInt32 DEFAULT 0,
    insert_time DateTime64(3) DEFAULT now64(3)
)
ENGINE = MergeTree()
ORDER BY (projection_run_id, policy_month, policy_id)
PARTITION BY (projection_run_id)
SETTINGS index_granularity = 8192
COMMENT 'Per-policy per-month state snapshots for point-in-time queries and checkpointing';

-- Index for policy-level timeline queries
ALTER TABLE policy_snapshots
    ADD INDEX IF NOT EXISTS idx_policy_id policy_id TYPE bloom_filter GRANULARITY 1;
