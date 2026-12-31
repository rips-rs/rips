-- The sub-account dimension: `R4040` + 'coi' reads as `R4040-001`-style detail.
--
-- Apply with:  clickhouse-client --database projections --queries-file <this>
-- The table name is unqualified, following every other migration here, so the
-- DATABASE IS THE CALLER'S JOB.
--
-- A TAG, not an account code. No chart row, no foreign key, no migration to the
-- chart of accounts — which is the whole reason it is a dimension. Real
-- sub-accounts would mean a chart row per bucket, inserted, migrated and
-- FK-validated, and adding a bucket would be a schema change with an approval
-- attached. Adding a bucket here is a line in config/product_mappings.toml.
--
-- The trade is that an accounting TREATMENT cannot attach to a bucket, only to
-- its parent account. That is the right constraint: a treatment that differs is
-- a different account, and saying so out loud beats letting two treatments hide
-- under one code (spec/transaction-account-mapping D-7).
--
-- ROLL-UP IS INHERITED, NOT IMPLEMENTED. v_run_account_monthly is a
-- SummingMergeTree keyed on (projection_run_id, month_start, account_code,
-- account_type). This column is deliberately NOT in that key, so the view sums
-- it away exactly as if it were not there: every existing ledger query, portal
-- page and Go aggregator keeps returning today's numbers, with no migration to
-- the view and no code change. The detail is one GROUP BY away in this table.
--
-- Distinct from emitter_kind/emitter_id, added in migration 24. The sub-account
-- says what KIND of thing this is within its account; the emitter says WHO
-- produced it. Independent axes, both useful.

ALTER TABLE projection_transactions
    ADD COLUMN IF NOT EXISTS sub_account LowCardinality(String) DEFAULT '' AFTER emitter_id;
