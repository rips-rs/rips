-- ClickHouse Migration 42: 3-month TTL on projection_results_summary.
--
-- `projection_results_summary` (created in 01_initial_schema.sql) is
-- partitioned by `toYYYYMM(summary_date)` rather than run_id, so parts mix
-- runs of different ages. Set `ttl_only_drop_parts = 0` BEFORE adding the
-- TTL (matching `block_diagnostic_counts` in migration 26 and
-- `direction_changes`/`projection_runs_metadata` in migration 37).
ALTER TABLE projection_results_summary
    MODIFY SETTING ttl_only_drop_parts = 0;
ALTER TABLE projection_results_summary
    MODIFY TTL insert_time + INTERVAL 3 MONTH DELETE;
