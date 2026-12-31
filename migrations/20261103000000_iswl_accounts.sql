-- Interest-sensitive whole life accounts (spec/iswl T-301, REQ-307; actuary,
-- 2026-11-03).
--
-- Apply with:  psql ... -f <this>
--
-- Whole-life family (AA = 20). An ISWL policy carries three balances side by
-- side, and comparing them shows which one governs:
--
--   20214000  the statutory reserve, max(CRVM, GCV, fund), booked through
--             ReserveChange on its full monthly change against 00514050, as
--             whole life's is;
--   20214010  the side fund, a deposit-type liability moved by its own flows:
--               COI          DR 20214010 / CR 20417541
--               loads        DR 20214010 / CR 20417542
--               interest     DR 20517540 / CR 20214010
--               released     DR 20214010 / CR 20514010   (death, lapse)
--               fund-paid    DR 20214010 / CR 00110100   (premium_from_fund:
--                            nets the cash the gross premium booked, so the
--                            fund pays the premium, not the policyholder)
--               premium in   DR 20514011 / CR 20214010   (premium_to_fund,
--                            gross, before loads and COI come out)
--               opening      DR 20514011 / CR 20214010   (fund_opening, the
--                            inforce fund on the block's first row)
--               capped COI   DR 20214010 / CR 20214090   (uncollected_fund_charges:
--                            the excess, less a negative fund released)
--             so its running balance is the fund, negative included.
--   20616530  the guaranteed cash value in force, memo against 00619590.
--   20614000  the fund in force, memo against 00619590.
--
-- The COI the fund cannot pay under the cap (REQ-106) posts to no income
-- account: it goes to 20214090, a liability.
-- The fund-track income and expense are GAAP revenue and expense; statutory
-- presents them with the fund, as UL's charges are (see [[presentation]]).

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '20214000', 'Policy Reserves - Interest-Sensitive Whole Life', 'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20214010', 'Side Fund - Interest-Sensitive Whole Life', 'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20417541', 'Cost of Insurance Charges - ISWL', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20417542', 'Load Income - ISWL', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20517540', 'Interest Credited to Side Fund - ISWL', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20514010', 'Side Fund Released - ISWL', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20514011', 'Side Fund Deposits - ISWL', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20214090', 'Uncollected Side Fund Charges - ISWL', 'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20614000', 'Memo - Side Fund In Force - ISWL', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20616530', 'Memo - Guaranteed Cash Value In Force - ISWL', 'Asset', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
