-- Parent/child relationship for sensitivity (DIRSA) runs.
--
-- A "sensitivity" run is a child job forked from a completed scenario
-- parent. The child inherits the parent's contracts, products, assumptions,
-- holdings, and credit spreads, and layers a single DIRSA shock on top
-- (via the rate_shock modifier). Children run through the normal queue,
-- worker dispatch, and SSE progress path — they're first-class jobs that
-- happen to track their parent so the job detail page can group them.
--
-- parent_job_id is nullable: top-level runs (every baseline, every
-- non-sensitivity run) have no parent.
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS parent_job_id UUID REFERENCES jobs(id);

-- Index for efficient "list children of parent X" lookup on the job
-- detail page's Sensitivity section. Partial index so NULL rows (the
-- overwhelming majority) don't bloat the B-tree.
CREATE INDEX IF NOT EXISTS idx_jobs_parent_job_id
    ON jobs (parent_job_id)
    WHERE parent_job_id IS NOT NULL;
