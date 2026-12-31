-- Plain whole life: insurance and surrender value in force, memo (actuary,
-- 2026-11-06).
--
-- Apply with:  psql ... -f <this>
--
-- Until now a plain whole-life block (WL_20PAY, WL_LIFE) posted these two
-- exhibit quantities to UL's 30616020 / 30616530 through the [alm.accounts]
-- overlay, as ISWL did before 20261103000001. They get the whole-life
-- family's own codes:
--
--   20616025  insurance in force, inforce-weighted, memo against 00619590;
--   20616534  surrender value in force (the guaranteed cash value),
--             inforce-weighted, memo against 00619590.
--
-- ISWL holds DD = 20 / 30 / 31, par WL 21-24 and 33, and DD = 32 is maturity,
-- so plain WL takes the next free subtypes, 25 and 34.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '20616025', 'Memo - Insurance In Force - Whole Life', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20616534', 'Memo - Surrender Value In Force - Whole Life', 'Asset', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
