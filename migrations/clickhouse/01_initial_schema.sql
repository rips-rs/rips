-- ClickHouse Schema for RIPS Working Ledger
-- This schema is optimized for high-volume write operations and analytical queries
-- Date: 2025-01-18
--
-- Runs against the target database selected via clickhouse-client --database
-- (never hardcode CREATE DATABASE or USE projections; here).

-- Projection Runs Metadata
-- Stores high-level information about each projection run
CREATE TABLE IF NOT EXISTS projection_runs_metadata
(
    id UUID,
    run_started_at DateTime64(3),
    run_completed_at Nullable(DateTime64(3)),
    status String,
    projection_parameters String, -- JSON stored as String
    run_name Nullable(String),
    owner_id String,
    description Nullable(String),
    projection_start_date Date,
    
    -- ClickHouse specific columns for optimization
    insert_time DateTime64(3) DEFAULT now64(3)
)
ENGINE = MergeTree()
ORDER BY (run_started_at, id)
PARTITION BY toYYYYMM(run_started_at)
COMMENT 'Metadata for projection runs';

-- Projection Transactions
-- High-volume transaction data generated during projections
CREATE TABLE IF NOT EXISTS projection_transactions
(
    -- Transaction header
    transaction_id UUID,
    projection_run_id UUID,
    policy_id UUID,
    projection_date Date,
    transaction_timestamp DateTime64(3),
    source String, -- e.g., 'Rust'
    description Nullable(String),
    
    -- Journal entry data (denormalized for performance)
    account_code String,
    account_type Enum8('Asset' = 1, 'Liability' = 2, 'Equity' = 3, 'Revenue' = 4, 'Expense' = 5),
    debit Decimal128(4),
    credit Decimal128(4),
    entry_description Nullable(String),
    
    -- Projection context
    policy_number String,
    product_type String,
    projection_month UInt32, -- Months from projection start
    
    -- ClickHouse optimization columns
    insert_time DateTime64(3) DEFAULT now64(3)
)
ENGINE = MergeTree()
ORDER BY (projection_run_id, projection_date, policy_id, transaction_id, account_code)
-- One partition per run, like every other run table. It was
-- (toYYYYMM(projection_date), projection_run_id) until 2026-09-28: a
-- partition per projected month per run, which hit ClickHouse's
-- 100,000-part cap. Existing installs are converted by
-- 30_projection_transactions_by_run.sh.
PARTITION BY projection_run_id
SETTINGS index_granularity = 8192
COMMENT 'High-volume transaction data from projections';

-- Policy Snapshots
-- Periodic snapshots of policy state during projections
CREATE TABLE IF NOT EXISTS policy_snapshots
(
    projection_run_id UUID,
    policy_id UUID,
    snapshot_date Date,
    projection_month UInt32,
    
    -- Policy state
    policy_status String,
    face_amount Decimal128(2),
    cash_value Decimal128(2),
    reserve_amount Decimal128(2),
    death_benefit Decimal128(2),
    
    -- Rates and factors
    mortality_rate Decimal64(8),
    lapse_rate Decimal64(8),
    interest_rate Decimal64(8),
    
    -- Counts
    lives_count Decimal64(4),
    
    -- Additional metrics as JSON
    additional_metrics String,
    
    insert_time DateTime64(3) DEFAULT now64(3)
)
ENGINE = MergeTree()
ORDER BY (projection_run_id, snapshot_date, policy_id)
PARTITION BY (toYYYYMM(snapshot_date), projection_run_id)
COMMENT 'Policy state snapshots at each projection period';

-- Aggregated Results
-- Pre-computed aggregations for fast reporting
CREATE TABLE IF NOT EXISTS projection_results_summary
(
    projection_run_id UUID,
    summary_date Date,
    summary_type String, -- 'monthly', 'annual', 'total'
    
    -- Aggregated metrics
    total_premium Decimal128(2),
    total_claims Decimal128(2),
    total_expenses Decimal128(2),
    total_reserves Decimal128(2),
    total_cash_value Decimal128(2),
    
    -- Policy counts
    active_policies UInt64,
    lapsed_policies UInt64,
    death_claims UInt64,
    
    -- Profitability metrics
    net_income Decimal128(2),
    
    -- Additional aggregations as JSON
    additional_aggregations String,
    
    insert_time DateTime64(3) DEFAULT now64(3),
    
    PRIMARY KEY (projection_run_id, summary_type, summary_date)
)
ENGINE = SummingMergeTree()
ORDER BY (projection_run_id, summary_type, summary_date)
PARTITION BY toYYYYMM(summary_date)
TTL insert_time + INTERVAL 3 MONTH DELETE
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 0
COMMENT 'Pre-aggregated results for reporting';

-- Create views for common queries

-- View: Transaction balances by account
CREATE VIEW IF NOT EXISTS v_transaction_balances AS
SELECT 
    projection_run_id,
    projection_date,
    account_code,
    account_type,
    sum(debit) as total_debit,
    sum(credit) as total_credit,
    sum(debit) - sum(credit) as net_balance
FROM projection_transactions
GROUP BY 
    projection_run_id,
    projection_date,
    account_code,
    account_type;

-- View: Policy projection summary
CREATE VIEW IF NOT EXISTS v_policy_projection_summary AS
SELECT
    projection_run_id,
    policy_id,
    policy_number,
    product_type,
    min(projection_date) as start_date,
    max(projection_date) as end_date,
    count(DISTINCT projection_month) as months_projected,
    sum(debit) as total_debits,
    sum(credit) as total_credits
FROM projection_transactions
GROUP BY
    projection_run_id,
    policy_id,
    policy_number,
    product_type;

-- Indexes for common query patterns
-- ClickHouse creates indexes automatically based on ORDER BY, but we can add data skipping indexes

-- Index for policy lookups
ALTER TABLE projection_transactions
    ADD INDEX IF NOT EXISTS idx_policy_number policy_number TYPE bloom_filter GRANULARITY 1;

-- Index for account code lookups
ALTER TABLE projection_transactions
    ADD INDEX IF NOT EXISTS idx_account_code account_code TYPE bloom_filter GRANULARITY 1;