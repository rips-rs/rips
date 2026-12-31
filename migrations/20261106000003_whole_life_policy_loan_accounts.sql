-- Whole-life policy loans: the loan asset, its interest, the opening balance,
-- the loss, and the memo (spec/policy-loans T-301; actuary, 2026-11-06).
--
-- Apply with:  psql ... -f <this>
--
-- One set for plain WL, ISWL and par WL, beside UL's 30112500 / 30412540 /
-- 30612500:
--
--   20112500  the loans, an invested asset settled in cash (O-3);
--   20412540  loan interest, capitalised onto the asset (O-6);
--   20412500  the loans in force at the extract, on the block's first row,
--             funded from P&L as ISWL's opening fund (20514011) and par WL's
--             opening deposits (20514013) are;
--   20512500  the loan a benefit was too small to settle (Q-2);
--   20612500  the loans in force, memo against 00619590 (DQ-7).

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '20112500', 'Policy Loans - Whole Life', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20412540', 'Policy Loan Interest Income - Whole Life', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20412500', 'Policy Loans Opening Balance - Whole Life', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20512500', 'Loss on Policy Loans - Whole Life', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20612500', 'Memo - Policy Loan Balance - Whole Life', 'Asset', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
