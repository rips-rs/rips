-- Participating whole life accounts (spec/par-wl T-301, REQ-508, Q-13;
-- actuary, 2026-11-06).
--
-- Apply with:  psql ... -f <this>
--
-- Whole-life family (AA = 20); CC = 80 is the new policyholder-dividend
-- family (ASC 944-50: 2310, 2320, 5410, 5430). The statutory reserve (base,
-- PUA, OYT) books on the whole-life reserve through ReserveChange, as whole
-- life's does. The actual acquisition expense posts to 00518500 for par WL
-- (statutory expenses it as incurred). Beside it:
--
--   dividends   DR 20518000, tagged by option, / CR
--                 cash      00110100   (dividend_paid_cash)
--                 deposit   20218010   (dividend_to_deposit)
--                 pua, oyt  20411003   (dividends applied buy insurance:
--                                       statutory counts them as premium)
--                 accrual   20218000   (the change in the dividend earned so
--                                       far; dividends incurred = paid or
--                                       applied + this change)
--   deposits    20218010, a deposit-type liability:
--                 interest  DR 20518040 / CR 20218010
--                 paid out  DR 20218010 / CR 00110100   (deposit_paid)
--                 premium   DR 20218010 / CR 00110100   (premium_from_fund:
--                           nets the cash the gross premium booked)
--                 opening   DR 20514013 / CR 20218010   (deposit_opening, the
--                           deposits in force on the block's first row)
--   memo        against 00619590: the deposits in force (20614010), the
--               PUA face in force (20616023), and par WL's own insurance
--               in force (20616024: base + PUA + OYT) and surrender value
--               (20616533: GCV + PUA cash value) as levels; the PUA face and OYT
--               bought, the floored components and the expected expense as
--               flows. None reaches a statement line.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '20218000', 'Dividend Liability - Par WL', 'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20218010', 'Dividend Accumulations - Par WL', 'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20518000', 'Dividends to Policyholders - Par WL', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20518040', 'Interest on Dividend Accumulations - Par WL', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20411003', 'Premium - Dividends Applied - Par WL', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20514013', 'Dividend Accumulations Opening Balance - Par WL', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20614010', 'Memo - Dividend Accumulations In Force - Par WL', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20616021', 'Memo - PUA Face Purchased - Par WL', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20616022', 'Memo - OYT Amount Purchased - Par WL', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20616023', 'Memo - PUA Insurance In Force - Par WL', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20616024', 'Memo - Insurance In Force - Par WL', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20616533', 'Memo - Surrender Value In Force - Par WL', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20618040', 'Memo - Dividend Interest Component - Par WL', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20618041', 'Memo - Dividend Mortality Component - Par WL', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20618042', 'Memo - Dividend Expense Component - Par WL', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20618500', 'Memo - Expected Expense (Dividend Basis) - Par WL', 'Asset', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
