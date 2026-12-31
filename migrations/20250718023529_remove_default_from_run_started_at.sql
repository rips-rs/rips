-- Remove DEFAULT NOW() from run_started_at in projection_runs
ALTER TABLE projection_runs ALTER COLUMN run_started_at DROP DEFAULT;