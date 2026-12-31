-- UL policy loans, cash-settled like whole life's: the opening balance and
-- the loss (spec/ul-loans O-1, O-2; actuary, 2026-11-07).
--
-- Apply with:  psql ... -f <this>
--
-- Beside UL's existing 30112500 loans / 30412540 interest / 30612500 memo,
-- and the whole-life set's 20412500 / 20512500:
--
--   30412500  the UL loans in force at the extract, on the block's first row,
--             DR 30112500 / CR here;
--   30512500  a loan a benefit was too small to settle (REQ-304), or that a
--             policy carried off the books with no benefit (REQ-404).

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '30412500', 'Policy Loans Opening Balance - UL', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '30512500', 'Loss on Policy Loans - UL', 'Expense', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
