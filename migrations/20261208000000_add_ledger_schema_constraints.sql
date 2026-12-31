-- Add integrity constraints on core PostgreSQL ledger tables (#490):
--   1. chart_of_accounts.account_type CHECK matching AccountType enum.
--   2. FK from block_account_mappings.account_code and
--      default_account_mappings.account_code to chart_of_accounts(account_code)
--      (safe after 20260914000010 recoded legacy letter codes to canonical 8-digit codes).
--   3. transactions_scope_chk ensuring every transaction is scoped to a policy,
--      a block, or a run-level 'ledger-aggregation' rollup.
--
-- Wrapped in idempotent pg_constraint checks and schema-unqualified so the
-- isolated-schema test harness applies cleanly.

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'chart_of_accounts_account_type_chk'
          AND conrelid = 'chart_of_accounts'::regclass
    ) THEN
        ALTER TABLE chart_of_accounts
            ADD CONSTRAINT chart_of_accounts_account_type_chk
                CHECK (account_type IN ('Asset', 'Liability', 'Equity', 'Revenue', 'Expense'));
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'block_account_mappings_account_code_fk'
          AND conrelid = 'block_account_mappings'::regclass
    ) THEN
        ALTER TABLE block_account_mappings
            ADD CONSTRAINT block_account_mappings_account_code_fk
                FOREIGN KEY (account_code) REFERENCES chart_of_accounts(account_code);
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'default_account_mappings_account_code_fk'
          AND conrelid = 'default_account_mappings'::regclass
    ) THEN
        ALTER TABLE default_account_mappings
            ADD CONSTRAINT default_account_mappings_account_code_fk
                FOREIGN KEY (account_code) REFERENCES chart_of_accounts(account_code);
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'transactions_scope_chk'
          AND conrelid = 'transactions'::regclass
    ) THEN
        ALTER TABLE transactions
            ADD CONSTRAINT transactions_scope_chk
                CHECK (policy_id IS NOT NULL OR block_id IS NOT NULL OR source = 'ledger-aggregation');
    END IF;
END
$$;
