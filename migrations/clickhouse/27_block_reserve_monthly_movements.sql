-- spec/reserve-carry-path PR-4 (2026-09-16): provenance and the movement
-- split on the per-basis block reserve.
--
-- Before this, a row existed only for a block-month in which the inner loop
-- fired, and the table comment told every reader that an absent row is not
-- a zero. The carry (PR-3) reports a reserve every month a policy is in
-- force: fired on a firing month, otherwise the last firing's per-unit path
-- × actual in force. Rows are now dense per in-force block-month, and each
-- row says which it is and how the reserve moved.
--
--   source   'fired' | 'carried' | 'carried_flat' | '' (no movement record)
--   release  last month's per-unit reserve × the change in actual in force
--   accrual  the change in per-unit reserve (path or firing) × in force
--   true_up  fired value less the path's value, × in force; firing months only
--
-- release + accrual + true_up = reserve − previous month's reserve. The
-- engine writes every column; rows written before this migration read as
-- source '' and zero movement.

ALTER TABLE block_reserve_monthly
    ADD COLUMN IF NOT EXISTS source LowCardinality(String) DEFAULT '' AFTER reserve,
    ADD COLUMN IF NOT EXISTS release Float64 DEFAULT 0 AFTER source,
    ADD COLUMN IF NOT EXISTS accrual Float64 DEFAULT 0 AFTER release,
    ADD COLUMN IF NOT EXISTS true_up Float64 DEFAULT 0 AFTER accrual;

ALTER TABLE block_reserve_monthly
    MODIFY COMMENT 'Per-basis block reserve per (run, block, month), with provenance and the movement split (spec/reserve-carry-path, migration 27). DENSE per in-force block-month for a basis the carry covers: source = fired | carried | carried_flat. release + accrual + true_up = reserve − previous month. A basis the carry does not cover (scenario fan-out, remote dispatch) is still sparse with source empty; an absent row for such a basis is NOT a zero reserve.';
