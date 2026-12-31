-- Every product posts its memos to its own accounts (actuary, 2026-11-12),
-- none to UL's 30616020 / 30616530 / 30619500. The VA and the fixed annuity
-- get their own insurance, surrender-value and lives-in-force memos; term,
-- plain WL, ISWL and par WL, which already had their own insurance and
-- surrender-value memos, get their own lives in force.
--
-- The VA holds the annuity family's canonical DDs and the fixed annuity takes
-- the next pair, as for its other codes. In the whole-life family the lives DD
-- follows each product's insurance-in-force code (ISWL 20616020 -> 00, par WL
-- 20616024 -> 04, plain WL 20616025 -> 05).
--
-- Apply with:  psql ... -1 -f <this>

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '10619500', 'Memo - Lives In Force - Term', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20619500', 'Memo - Lives In Force - ISWL', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20619504', 'Memo - Lives In Force - Par Whole Life', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20619505', 'Memo - Lives In Force - Whole Life', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40616020', 'Memo - Insurance In Force - Variable Annuity', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40616530', 'Memo - Surrender Value In Force - Variable Annuity', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40619500', 'Memo - Lives In Force - Variable Annuity', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40616021', 'Memo - Insurance In Force - Fixed Annuity', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40616531', 'Memo - Surrender Value In Force - Fixed Annuity', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40619501', 'Memo - Lives In Force - Fixed Annuity', 'Asset', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
