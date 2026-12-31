-- Add missing projection_run_id index and partial unique index for idempotent
-- ClickHouse -> PostgreSQL ledger aggregation (#299, SRV-8).

WITH dup_txns AS (
    SELECT id
    FROM (
        SELECT id,
               ROW_NUMBER() OVER (
                   PARTITION BY projection_run_id, projection_date
                   ORDER BY transaction_date ASC, id ASC
               ) AS rn
        FROM transactions
        WHERE source = 'ledger-aggregation'
          AND projection_run_id IS NOT NULL
    ) ranked
    WHERE rn > 1
),
deleted_entries AS (
    DELETE FROM journal_entries
    WHERE transaction_id IN (SELECT id FROM dup_txns)
)
DELETE FROM transactions
WHERE id IN (SELECT id FROM dup_txns);

CREATE INDEX IF NOT EXISTS idx_transactions_projection_run_id
    ON transactions(projection_run_id);

CREATE UNIQUE INDEX IF NOT EXISTS idx_transactions_ledger_agg_uniq
    ON transactions(projection_run_id, projection_date)
    WHERE source = 'ledger-aggregation';
