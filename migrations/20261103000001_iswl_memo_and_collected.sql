-- Interest-sensitive whole life: insurance and surrender value in force, memo,
-- and uncollected charges collected (actuary, 2026-11-03).
--
-- Apply with:  psql ... -f <this>
--
-- Until now an ISWL block posted these two exhibit quantities to UL's
-- 30616020 / 30616530 through the [alm.accounts] overlay. They get the
-- whole-life family's own codes:
--
--   20616020  insurance in force, inforce-weighted, memo against 00619590;
--   20616531  surrender value in force, max(GCV, fund), inforce-weighted, memo
--             against 00619590. DD = 31 because 20616530 already holds the
--             guaranteed cash value, which is not the surrender value once
--             the fund exceeds it.
--
-- And the collection of uncollected charges (actuary, 2026-11-03):
--
--   20417545  what a later premium collects of 20214090 when it pays down a
--             negative fund, as UL's 30417545: DR 20214090 / CR 20417545
--             (posted as DR 20214010 / CR 20417545 and DR 20214090 / CR
--             20214010, so the fund itself does not move). Under an annual
--             premium and a monthly COI a fund can dip below zero between
--             premiums and the next premium restores it.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '20616020', 'Memo - Insurance In Force - ISWL', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20616531', 'Memo - Surrender Value In Force - ISWL', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20417545', 'Uncollected Side Fund Charges Collected - ISWL', 'Revenue', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
