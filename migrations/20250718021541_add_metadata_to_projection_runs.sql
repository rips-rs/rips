-- Add metadata columns to the projection_runs table

ALTER TABLE projection_runs
ADD COLUMN run_name VARCHAR(255),
ADD COLUMN owner_id VARCHAR(100) NOT NULL,
ADD COLUMN description TEXT,
ADD COLUMN projection_start_date DATE NOT NULL;

-- Add indexes for faster lookups
CREATE INDEX idx_projection_runs_owner_id ON projection_runs(owner_id);
CREATE INDEX idx_projection_runs_projection_start_date ON projection_runs(projection_start_date);