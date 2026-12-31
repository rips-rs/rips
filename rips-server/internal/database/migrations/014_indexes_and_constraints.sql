-- Add jobs(run_id) lookup index, queued-job partial claim index, and expand
-- inforce_policies_product_type_chk to cover all engine product families (#299, SRV-8).

CREATE INDEX IF NOT EXISTS idx_jobs_run_id
    ON jobs(run_id)
    WHERE run_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_jobs_queued_claim
    ON jobs(created_at ASC)
    WHERE status = 'queued';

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
                'VA', 'FA', 'MYGA', 'FIA',
                'External'
            )
        );
