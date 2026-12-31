-- Add engine_build column to workers for build provenance reporting.
-- Phase 2 of the build-info plan: workers shell out to
-- `rips-engine version --json` at startup and ship the result here so
-- the dashboard can show short SHA + dirty flag per worker, and so a
-- future drift check can compare an in-flight job's engine to the
-- coordinator's currently-deployed engine.
--
-- jsonb (not text) so the dashboard can index/filter on subfields like
-- git_dirty without parsing the blob server-side, and so the schema
-- stays additive when build_info gains fields in later phases.
-- DEFAULT '{}' covers existing rows during deployment; the worker
-- registration writes the real value on next heartbeat.
ALTER TABLE workers
    ADD COLUMN IF NOT EXISTS engine_build JSONB NOT NULL DEFAULT '{}'::jsonb;
