-- ClickHouse Migration 22: correct the roll-up view's expense naming, and add
-- the per-category company expense.
--
-- WHAT WAS WRONG
--
-- `v_block_liability_monthly` computed `sum(expense_charges) AS total_expenses`.
-- `expense_charges` is the UL charge DEDUCTED FROM ACCOUNT VALUE — revenue to
-- the company, not a company expense on either basis (statutory sees neither
-- revenue nor benefit per SSAP 51R; GAAP sees revenue per ASC 944-605-25-5).
--
-- Migration 18 removed exactly this mislabel from `block_liability_monthly`,
-- where the charges became `total_policy_charges` and `total_expenses` was left
-- meaning block overhead alone. The materialized view never got that fix, so
-- the same column name has meant two different things in two places since
-- 2026-09-12. This applies migration 18's vocabulary to the view.
--
-- `total_expenses` is NOT kept on the view under any meaning. The view's source
-- is `policy_monthly_period`, which holds no block-level overhead, so there is
-- nothing here for that name to point at — and leaving it would preserve the
-- trap in the other direction.
--
-- WHAT IS ADDED
--
-- `total_expenses_by_category` — the per-category company expense (migration
-- 21) rolled up key-wise. `sumMap` is required: plain `sum()` on a
-- `Map(String, Float64)` is rejected with ILLEGAL_TYPE_OF_ARGUMENT.
-- SummingMergeTree merges Map columns key-wise natively, so background merges
-- are correct without further work. Empty for every run whose assumptions were
-- authored as expense rows rather than categories.
--
-- WHY THIS IS A DROP AND WHAT IT COSTS
--
-- A materialized view's SELECT cannot be ALTERed, and a column rename changes
-- its structure, so the only path is DROP + CREATE ... POPULATE.
--
-- POPULATE rebuilds from `policy_monthly_period`. THIS IS LOSSY: at the time of
-- writing the view held 42,346 rows across 158 runs while the source held
-- 19,766 across 133. The 22,580-row difference is 25 runs whose
-- `policy_monthly_period` partitions were pruned and whose view rows were left
-- behind — those rows do not come back. Confirmed disposable (dead test runs)
-- by the actuary before this was applied.
--
-- That gap also falsifies a documented claim, corrected in the same change:
-- `docs/implementation/tracestore_v01.md` said dropping a
-- `policy_monthly_period` partition "also removes the corresponding rows from
-- the materialized view". It does not. A materialized view owns its inner
-- table and its own partitions, so `rips-prune` leaves the roll-up behind.
--
-- RE-APPLYING THIS FILE ON A LIVE SYSTEM WILL DISCARD ANY VIEW ROWS WHOSE
-- SOURCE PARTITIONS HAVE SINCE BEEN PRUNED. It is not idempotent in the way the
-- ADD COLUMN migrations are.
--
-- APPLIED 2026-09-13 against the production `projections` database. 42,346 rows
-- across 158 runs became 19,766 across 133; the surviving totals reproduced
-- exactly (premium 6,795,555.00 and charges 1,844,986.73 before and after), so
-- the rename preserved every value and changed only the name.
--
-- Date: 2026-09-13

-- POPULATE AND THE PARTITION LIMIT — this bit out of order will drop the view
-- and leave it empty.
--
-- The view is PARTITION BY run_id, so POPULATE inserts one partition per run in
-- a single block. `max_partitions_per_insert_block` defaults to 100 and this
-- database already held 133 runs, so the first attempt failed with TOO_MANY_PARTS
-- AFTER the DROP had already committed: view dropped, view recreated empty,
-- history gone until backfilled by hand.
--
-- The SET below lifts the limit for this session. It is a session setting, so it
-- must be issued in the SAME client invocation as the CREATE — which
-- `clickhouse-client --queries-file <this file>` does.

SET max_partitions_per_insert_block = 0;

DROP VIEW IF EXISTS v_block_liability_monthly;

CREATE MATERIALIZED VIEW IF NOT EXISTS v_block_liability_monthly
ENGINE = SummingMergeTree()
ORDER BY (run_id, block_id, month)
PARTITION BY run_id
TTL insert_time + INTERVAL 3 MONTH DELETE
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1
POPULATE AS
SELECT
    run_id,
    block_id,
    month,
    sum(premium)                 AS total_premium,
    sum(death_claims)            AS total_death_claims,
    sum(surrender_benefits)      AS total_surrender_benefits,
    sum(expense_charges)         AS total_policy_charges,
    sumMap(expenses_by_category) AS total_expenses_by_category,
    sum(eom_inforce)             AS inforce_count,
    now()                        AS insert_time
FROM policy_monthly_period
GROUP BY run_id, block_id, month;
