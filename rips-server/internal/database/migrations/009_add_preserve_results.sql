-- Adds a per-job flag that excludes the job's results from automatic
-- pruning by `rips-prune`. Used to mark baseline runs (variance-analysis
-- starting points, regression-baseline runs) that should survive
-- "keep last N" sweeps.
--
-- Default false: existing rows participate in pruning normally.
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS preserve_results BOOLEAN NOT NULL DEFAULT false;
