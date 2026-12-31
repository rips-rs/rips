-- Track active and finalized execution attempts on jobs for atomic finalization
-- and stale-worker fencing (#848).
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS active_attempt_id UUID;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS finalized_attempt_id UUID;
