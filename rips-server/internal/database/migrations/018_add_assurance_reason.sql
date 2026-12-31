-- Persist explicit assurance block/unavailable reason across restarts (#847).

ALTER TABLE jobs ADD COLUMN IF NOT EXISTS assurance_reason TEXT;
ALTER TABLE job_control_attempts ADD COLUMN IF NOT EXISTS assurance_reason TEXT;
