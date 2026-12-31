-- Provenance on a posting: what produced it, as two typed fields.
--
-- Block identity reached the ledger only by being formatted into `source` —
-- `rips-engine:alm:ul_standard_M_NS_age45` — and parsed back out by readers;
-- docs/operations/clickhouse_queries.md documents exactly that. Meanwhile this
-- table carried no `block_id` column at all, and `policy_id` was the nil UUID
-- on every posting of a block-aggregate run: 44,040 of them on the portfolio
-- config. Nil-as-absent was doing the work a real field should do.
--
-- `emitter_kind` is a closed set, so LowCardinality pays. `emitter_id` is not —
-- a per-policy run has one id per policy — so it is a plain String.
--
-- DEFAULT '' rather than Nullable: an empty String reads as "not stated" and
-- costs no null map. Rows written before this column exist read back as ''.
--
-- Not added to v_run_account_monthly's ORDER BY. That view pre-aggregates the
-- ledger for every existing query and portal page; adding a dimension to its
-- key would change every one of them. The detail stays here, one GROUP BY away
-- from whoever needs "which block produced this account's movement" — the
-- question that previously required string surgery on `source`.

-- Apply with:  clickhouse-client --database projections --queries-file <this>
-- The table name is unqualified, following every other migration here, so the
-- DATABASE IS THE CALLER'S JOB. Omit it and the statement targets
-- `default.projection_transactions`, which fails on a missing ALTER grant
-- rather than doing something quieter — but do not rely on that.

ALTER TABLE projection_transactions
    ADD COLUMN IF NOT EXISTS emitter_kind LowCardinality(String) DEFAULT '' AFTER entry_description;

ALTER TABLE projection_transactions
    ADD COLUMN IF NOT EXISTS emitter_id String DEFAULT '' AFTER emitter_kind;
