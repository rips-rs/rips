-- Dedicated 8-digit AA-BB-CC-DD maturity benefit accounts for Variable/Index
-- Annuities (40516532) and Fixed Annuities (40516537) so annuity maturity
-- payouts no longer post to surrender-benefits accounts (audit item C10).

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '40516532', 'Maturity Benefits - Annuity',       'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40516537', 'Maturity Benefits - Fixed Annuity', 'Expense', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
