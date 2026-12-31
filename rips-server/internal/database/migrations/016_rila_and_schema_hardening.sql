-- Add 'RILA' to inforce_policies_product_type_chk, widen jobs.total_transactions
-- to BIGINT, enforce jobs.status CHECK constraint, and drop redundant
-- idx_inforce_policies_load (covered by leading column of PK (load_id, policy_id)) (#490).

ALTER TABLE inforce_policies
    DROP CONSTRAINT IF EXISTS inforce_policies_product_type_chk;

ALTER TABLE inforce_policies
    ADD CONSTRAINT inforce_policies_product_type_chk
        CHECK (
            product_type IS NULL
            OR product_type = ''
            OR product_type IN (
                'UL', 'GUL', 'SUL', 'VUL', 'IUL',
                'Term', 'WL', 'ISWL', 'PAR_WL',
                'VA', 'FA', 'MYGA', 'FIA', 'RILA',
                'External'
            )
        );

ALTER TABLE jobs
    ALTER COLUMN total_transactions TYPE BIGINT;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'jobs_status_chk'
          AND conrelid = 'jobs'::regclass
    ) THEN
        ALTER TABLE jobs
            ADD CONSTRAINT jobs_status_chk
                CHECK (status IN ('pending', 'queued', 'running', 'completed', 'failed', 'cancelled'));
    END IF;
END
$$;

DROP INDEX IF EXISTS idx_inforce_policies_load;
