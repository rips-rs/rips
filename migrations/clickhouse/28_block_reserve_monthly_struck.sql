-- spec/reserve-carry-path follow-up (2026-09-16): every block reserve row
-- names its source. A basis the carry does not cover — a MaxOf reported
-- reserve and its npr / dr / sr parts, a block stochastic reserve, a fixed
-- product's schedule, a block adjustment, a remote or fan-out dispatch, a
-- derived basis reading more than one parent — used to be written with
-- source '' and zero movement, indistinguishable from a row written before
-- migration 27. The engine now writes 'struck' for those: the value was
-- computed this month outside the carry and the movement columns are 0,
-- not a split. A derived basis with one parent (the tax multiple) takes its
-- parent's movement, scaled to its own total, and its parent's source.
--
-- No column changes; the comment is the contract.

ALTER TABLE block_reserve_monthly
    MODIFY COMMENT 'Per-basis block reserve per (run, block, month), with provenance and the movement split (spec/reserve-carry-path, migrations 27-28). DENSE per in-force block-month for a basis the carry covers: source = fired | carried | carried_flat, and release + accrual + true_up = reserve − previous month. A basis the carry does not cover (a reported max and its parts, a block stochastic reserve, a schedule, an adjustment, a dispatch) is written with source = struck and zero movement; it is sparse on a schedule with gaps, and an absent row for such a basis is NOT a zero reserve. Rows written before migration 27 read as source empty.';
