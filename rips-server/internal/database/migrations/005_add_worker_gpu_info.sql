-- Add gpu_info column to workers table for GPU capability reporting.
ALTER TABLE workers ADD COLUMN IF NOT EXISTS gpu_info VARCHAR(255);
