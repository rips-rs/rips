-- Job tracking table for the Go coordination service.
-- Manages the full lifecycle of projection runs (pending → running → completed/failed).
-- Links to the Rust engine's projection_runs table via run_id once the engine reports it.

CREATE TABLE IF NOT EXISTS jobs (
    id                  UUID PRIMARY KEY,
    run_id              UUID,
    status              VARCHAR(20) NOT NULL DEFAULT 'pending',
    run_name            VARCHAR(255),
    owner               VARCHAR(100) NOT NULL,
    projection_date     DATE NOT NULL,
    run_config          JSONB NOT NULL,
    current_phase       VARCHAR(50),
    blocks_total        INT,
    blocks_completed    INT DEFAULT 0,
    policies_total      INT,
    policies_completed  INT DEFAULT 0,
    error_message       TEXT,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    started_at          TIMESTAMPTZ,
    completed_at        TIMESTAMPTZ,
    elapsed_ms          BIGINT,
    successful_policies INT,
    failed_policies     INT,
    total_transactions  INT,
    manifest_path       VARCHAR(500),
    pid                 INT
);

CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs(status);
CREATE INDEX IF NOT EXISTS idx_jobs_owner ON jobs(owner);
CREATE INDEX IF NOT EXISTS idx_jobs_created_at ON jobs(created_at DESC);
