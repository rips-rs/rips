-- X5060, Surrender Benefits Paid — the ledger account for surrender benefits,
-- and the system-wide default mapping moved onto it.
--
-- Surrenders had no account of their own. The in-code defaults
-- (util.rs FALLBACK_ALM_ACCOUNTS, config/product_mappings.toml) posted
-- CashFlowCategory::SurrenderBenefit to X5020, which the chart names
-- "Commission Expense"; the books-of-record seed (20260203000001) mapped the
-- `surrender` transaction type to X5010 "Claims Expense", and the demo seed
-- (20260304000003) to X5020. The same surrender therefore landed in a
-- different account depending on which path resolved the mapping, and in
-- neither case in an account named for it. Statutory reporting keeps
-- surrender benefits as their own line beside death claims and matured
-- endowments; X5060 is the next free code in the 5000 block after X5050.
--
-- Values match standard_accounts(), FALLBACK_ALM_ACCOUNTS and [alm.accounts]
-- exactly. Re-runnable: the UPDATE only touches a `surrender` row still on one
-- of the two legacy codes.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), 'X5060', 'Surrender Benefits Paid', 'Expense', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;

INSERT INTO default_account_mappings (id, transaction_type, account_code)
VALUES
    (gen_random_uuid(), 'surrender', 'X5060')
ON CONFLICT (transaction_type) DO UPDATE
    SET account_code = EXCLUDED.account_code
    WHERE default_account_mappings.account_code IN ('X5010', 'X5020');
