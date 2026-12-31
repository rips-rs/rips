-- Separate 8-digit AA-BB-CC-DD reserve accounts for GAAP (DD=01/51) and Tax
-- (DD=02/52) alongside Statutory (00214000 / 00514050, DD=00/50).
--
-- Distinct reserve bases must never share the same account code via sub_account
-- (sub_account is for intra-account drill-down that rolls up to the account
-- total) and must never use basis-letter prefixes (AGENTS.md §7).

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '00214001', 'Policy Reserves - Unallocated - GAAP',                'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00514051', 'Increase in Aggregate Reserves - Unallocated - GAAP', 'Expense',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00214002', 'Policy Reserves - Unallocated - Tax',                 'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00514052', 'Increase in Aggregate Reserves - Unallocated - Tax',  'Expense',   TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
