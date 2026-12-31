# ClickHouse Schema and Configuration Implementation

## Date: 2025-01-18
## Status: Completed

## Overview
Implemented ClickHouse configuration management and created the schema for the high-volume "Working Ledger" that complements PostgreSQL's "Books of Record" in the RIPS dual-database architecture.

## Implementation Details

### 1. Configuration Management

#### Environment-Based Credentials
Extended `clickhouse_client.rs` with secure configuration:

```rust
#[derive(Debug, Clone)]
pub struct ClickhouseConfig {
    pub url: String,
    pub database: String,
    pub username: String,
    pub password: String,
}
```

**Features:**
- Loads from environment variables
- Never logs passwords
- Consistent with PostgreSQL configuration pattern
- Supports both `from_env()` and manual construction

#### Environment Variables
```bash
CLICKHOUSE_URL=http://localhost:8123
CLICKHOUSE_DATABASE=projections
CLICKHOUSE_USERNAME=rips_app_user
CLICKHOUSE_PASSWORD=<secure_password>
```

### 2. Schema Design

Created comprehensive schema optimized for insurance projections workload.

#### Core Tables

##### `projection_runs_metadata`
- Mirrors PostgreSQL's projection_runs table
- Partitioned by month for lifecycle management
- Primary key on run ID for fast lookups

##### `projection_transactions`
```sql
CREATE TABLE projection_transactions (
    transaction_id UUID,
    projection_run_id UUID,
    policy_id UUID,
    projection_date Date,
    account_code String,
    account_type Enum8(...),
    debit Decimal128(4),
    credit Decimal128(4),
    -- Additional fields
)
ENGINE = MergeTree()
ORDER BY (projection_run_id, projection_date, policy_id, transaction_id, account_code)
PARTITION BY (toYYYYMM(projection_date), projection_run_id)
```

**Design Decisions:**
- Denormalized journal entries for performance
- Partitioned by month AND projection_run_id
- Optimized ORDER BY for common query patterns
- Bloom filter indexes on policy_number and account_code

##### `policy_snapshots`
- Point-in-time policy state during projections
- Enables cohort analysis
- Stores rates, factors, and calculated values

##### `projection_results_summary`
- Uses SummingMergeTree for automatic aggregation
- Pre-computed metrics for dashboards
- Reduces query complexity for reporting

### 3. Query Optimization

#### Created Views
```sql
-- Transaction balances by account
CREATE VIEW v_transaction_balances AS
SELECT 
    projection_run_id,
    projection_date,
    account_code,
    sum(debit) - sum(credit) as net_balance
FROM projection_transactions
GROUP BY projection_run_id, projection_date, account_code;

-- Policy projection summary
CREATE VIEW v_policy_projection_summary AS
SELECT
    projection_run_id,
    policy_id,
    min(projection_date) as start_date,
    max(projection_date) as end_date,
    sum(debit) as total_debits,
    sum(credit) as total_credits
FROM projection_transactions
GROUP BY projection_run_id, policy_id, policy_number, product_type;
```

### 4. Migration Infrastructure

#### Directory Structure
```
migrations/
├── clickhouse/
│   ├── 01_initial_schema.sql
│   ├── README.md
│   └── run_migrations.sh
└── (postgresql migrations)
```

#### Migration Runner Script
Created `run_migrations.sh` that:
- Loads credentials from .env
- Supports both clickhouse-client and HTTP interface
- Provides colored output for success/failure
- Tests connection after migrations
- Shows created tables

### 5. Performance Considerations

#### Partitioning Strategy
- By month for time-based queries
- By projection_run_id for easy cleanup
- Target partition size: 1-10GB

#### Engine Choice
- MergeTree for most tables (optimal for OLAP)
- SummingMergeTree for automatic aggregations
- Considered ReplacingMergeTree for snapshots (future)

#### Index Strategy
- Primary key carefully ordered for common queries
- Bloom filters for high-cardinality lookups
- Granularity tuned for projection workload

### 6. Security Implementation

#### Credential Management
- Passwords never hardcoded
- .env file for local development (gitignored)
- .env.example template provided
- Support for external secret managers (future)

#### User Permissions (Recommended)
```sql
-- Create dedicated user (to be run by DBA)
CREATE USER rips_app_user IDENTIFIED BY 'password';
GRANT SELECT, INSERT ON projections.* TO rips_app_user;
```

## Testing

### Connection Test
```rust
// Test the configuration loads correctly
let config = ClickhouseConfig::from_env()?;
assert!(!config.password.is_empty());

// Test client creation
let client = ClickhouseClientImpl::from_env().await?;
```

### Schema Validation
After running migrations:
```bash
./run_migrations.sh
# Shows all created tables and their engines
```

## Code Locations
- Configuration: `insurance-core/src/clickhouse_client.rs`
- Schema: `migrations/clickhouse/01_initial_schema.sql`
- Documentation: `migrations/clickhouse/README.md`
- Runner: `migrations/clickhouse/run_migrations.sh`

## Design Rationale

### Why Denormalize?
Unlike PostgreSQL's normalized design, ClickHouse thrives on denormalization:
- Eliminates JOINs during queries
- Leverages columnar compression
- Optimizes for write-once, read-many pattern

### Why Partition by Run AND Month?
- Easy to drop entire projection runs
- Efficient time-range queries
- Balanced partition sizes

### Why Views?
- Standardize common calculations
- Reduce query complexity
- Ensure consistent business logic

## Next Steps
- Implement bulk insert methods for transaction data
- Create materialized views for complex aggregations
- Add monitoring for partition sizes
- Implement data retention policies
- Performance test with million-row inserts