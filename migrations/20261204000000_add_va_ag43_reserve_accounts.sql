-- Separate 8-digit AA-BB-CC-DD reserve accounts for Variable Annuity (AA=40)
-- AG 43 / VM-21 stochastic reserve bases: CTE70 (DD=03/53) and CTE95 (DD=04/54).
--
-- Distinct reserve bases must never share the same account code via sub_account
-- and must never use basis-letter prefixes (AGENTS.md §7; audit item B9).

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '40214003', 'Policy Reserves - Variable Annuity - AG 43 CTE70',                'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40514053', 'Increase in Aggregate Reserves - Variable Annuity - AG 43 CTE70', 'Expense',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40214004', 'Policy Reserves - Variable Annuity - AG 43 CTE95',                'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40514054', 'Increase in Aggregate Reserves - Variable Annuity - AG 43 CTE95', 'Expense',   TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
