-- Add frozen control catalog version, orthogonal result quality and publication
-- status axes, widened aggregation_status, and append-only job_control_attempts
-- (#628 Track 2A PR 4, #631 CTL-01..03, #632 QLT-02).

ALTER TABLE jobs ALTER COLUMN aggregation_status TYPE VARCHAR(32);
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS control_catalog_version VARCHAR(32);
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS result_quality VARCHAR(32);
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS publication_status VARCHAR(32);

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'jobs_result_quality_chk' AND conrelid = 'jobs'::regclass) THEN
        ALTER TABLE jobs ADD CONSTRAINT jobs_result_quality_chk
            CHECK (result_quality IS NULL OR result_quality IN ('completed', 'completed_with_warnings', 'incomplete', 'failed'));
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'jobs_publication_status_chk' AND conrelid = 'jobs'::regclass) THEN
        ALTER TABLE jobs ADD CONSTRAINT jobs_publication_status_chk
            CHECK (publication_status IS NULL OR publication_status IN ('eligible', 'eligible_with_disclosures', 'research_only', 'blocked'));
    END IF;
END $$;

CREATE TABLE IF NOT EXISTS job_control_attempts (
    attempt_id              BIGSERIAL PRIMARY KEY,
    job_id                  UUID NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    run_id                  UUID,
    control_catalog_version VARCHAR(32) NOT NULL,
    control_catalog_hash    VARCHAR(64),
    result_quality          VARCHAR(32) NOT NULL CHECK (result_quality IN ('completed', 'completed_with_warnings', 'incomplete', 'failed')),
    publication_status      VARCHAR(32) NOT NULL CHECK (publication_status IN ('eligible', 'eligible_with_disclosures', 'research_only', 'blocked')),
    control_report          JSONB NOT NULL DEFAULT '{}'::jsonb,
    diagnostic_rollup       JSONB NOT NULL DEFAULT '{}'::jsonb,
    recorded_at             TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_job_control_attempts_job_id ON job_control_attempts (job_id, attempt_id ASC);
