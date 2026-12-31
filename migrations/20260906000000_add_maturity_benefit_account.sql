-- X5050, Maturity Benefits Paid — the ledger account for the maturity
-- endowment, plus its system-wide default mapping.
--
-- The engine now endows a contract for its account value on the cycle that
-- reaches maturity_age (ALM march, cash-flow method, legacy inner loops, GPU
-- kernels, commutation) and emits the payout as
-- CashFlowCategory::MaturityBenefit from both ledger bridges. Until an account
-- exists for it the bridges skip the category (resolve_extensible_mappings /
-- generate_transactions_from_cash_flows drop an unmapped category), so the
-- endowment left the asset portfolio through net_cash_flow with no posting.
--
-- Statutory reporting keeps "matured endowments" as its own benefit line,
-- distinct from death claims (X5010) and surrenders; X5050 is the next free
-- code in the 5000 expense block (X5040 is G&A). The deployed engine builds
-- its chart in memory from standard_accounts(), which carries X5050 from the
-- same commit; this row keeps the books of record in step so a persisted
-- journal entry referencing X5050 satisfies the chart_of_accounts foreign key.
--
-- Values match standard_accounts() and util.rs FALLBACK_ALM_ACCOUNTS /
-- [alm.accounts] exactly. Re-runnable.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), 'X5050', 'Maturity Benefits Paid', 'Expense', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;

INSERT INTO default_account_mappings (id, transaction_type, account_code)
VALUES
    (gen_random_uuid(), 'maturity_benefit', 'X5050')
ON CONFLICT (transaction_type) DO NOTHING;
