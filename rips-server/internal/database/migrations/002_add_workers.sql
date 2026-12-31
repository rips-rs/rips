-- Worker registry and distributed job execution support.
-- Workers self-register, heartbeat, and claim jobs via FOR UPDATE SKIP LOCKED.

CREATE TABLE IF NOT EXISTS workers (
    id              UUID PRIMARY KEY,
    name            VARCHAR(255) NOT NULL,
    hostname        VARCHAR(255),
    os              VARCHAR(50),
    arch            VARCHAR(50),
    capacity        INT NOT NULL DEFAULT 1,
    active_jobs     INT NOT NULL DEFAULT 0,
    status          VARCHAR(20) NOT NULL DEFAULT 'online',
    heartbeat_at    TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    registered_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    version         VARCHAR(50)
);

CREATE INDEX IF NOT EXISTS idx_workers_status ON workers(status);

-- Extend jobs table for distributed execution
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS worker_id UUID REFERENCES workers(id);
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS cancelled_at TIMESTAMPTZ;

CREATE INDEX IF NOT EXISTS idx_jobs_worker_id ON jobs(worker_id);
