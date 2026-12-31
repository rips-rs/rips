-- Track ledger aggregation (ClickHouse → PostgreSQL) status per job.
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS aggregation_status VARCHAR(20) DEFAULT 'pending';
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS aggregation_error TEXT;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS aggregation_completed_at TIMESTAMPTZ;
