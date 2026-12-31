-- Run-sets group multiple related projection jobs submitted in a single
-- atomic batch — typically a sensitivity sweep where a "base" run config
-- is varied along one or two parameters (mortality multiplier, rate shock,
-- etc.) and the actuary wants the whole sweep queued as one named unit.
--
-- Each row is a named container; the actual job rows live in `jobs` and
-- reference this table via `jobs.run_set_id`. The `description` column is
-- reserved for future audit notes (left empty by the current submit form).
--
-- FK behavior asymmetry vs `jobs.parent_job_id`:
--   `parent_job_id` (migration 004) uses the default RESTRICT — sensitivity
--   children must be deleted before their parent because the parent's
--   completed projection is the audit trail those children inherit.
--   `run_set_id` here uses ON DELETE SET NULL — a run-set is a
--   *housekeeping* container; deleting the run_sets row should preserve
--   the per-job audit history (run_id, projection results, etc.) intact
--   on the orphaned child jobs.
CREATE TABLE IF NOT EXISTS run_sets (
    id          UUID PRIMARY KEY,
    name        TEXT NOT NULL,
    owner       TEXT NOT NULL,
    description TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

ALTER TABLE jobs
    ADD COLUMN IF NOT EXISTS run_set_id UUID
        REFERENCES run_sets(id) ON DELETE SET NULL;

-- Partial index — most jobs (single-job submissions) leave run_set_id NULL,
-- and indexing those would just bloat the B-tree. Mirrors the partial
-- index pattern from idx_jobs_parent_job_id (migration 004).
CREATE INDEX IF NOT EXISTS idx_jobs_run_set_id
    ON jobs (run_set_id)
    WHERE run_set_id IS NOT NULL;
