-- Tier 2 (C3): Reconcile PostgreSQL migrations with canonical
-- `config/chart_of_accounts.toml` so `migrations/*.sql` and
-- `config/chart_of_accounts.toml` match bidirectionally.
--
-- Inserts the 20 foundational accounts originally seeded only by Rust's
-- `initialize_standard_accounts()` plus the 2 VA/GLWB rider accounts
-- (`40417544`, `40517000`) that lacked a SQL migration. Idempotent via
-- `ON CONFLICT (account_code) DO NOTHING`.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), 'A1010',    'Cash and Cash Equivalents',                    'Asset',     TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'A1020',    'Investments',                                  'Asset',     TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'A1030',    'Deferred Acquisition Costs',                   'Asset',     TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'A1040',    'Premiums Receivable',                          'Asset',     TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'A1050',    'Accrued Investment Income',                    'Asset',     TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'L2010',    'Policy Reserves',                              'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'L2020',    'Claims Payable',                               'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'L2030',    'Unearned Premiums',                            'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'E3010',    'Retained Earnings',                            'Equity',    TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'R4010',    'Premium Revenue',                              'Revenue',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'R4020',    'Investment Income',                            'Revenue',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40417544', 'Rider Fee Income - Annuity',                   'Revenue',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40517000', 'Guaranteed Living Benefit Payments - Annuity', 'Expense',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'X5010',    'Claims Expense',                               'Expense',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'X5020',    'Commission Expense',                           'Expense',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'X5030',    'DAC Amortization',                             'Expense',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'X5040',    'General and Administrative Expense',           'Expense',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'A1210',    'Reinsurance Recoverables',                     'Asset',     TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'L2430',    'Reinsurance Premiums Payable',                 'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'R4310',    'Ceding Commission Income',                     'Revenue',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'R4330',    'Reinsurance Recoveries',                       'Revenue',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'X5310',    'Reinsurance Premiums Ceded',                   'Expense',   TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
