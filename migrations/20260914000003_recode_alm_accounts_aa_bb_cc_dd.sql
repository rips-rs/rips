-- The rest of the ALM path recoded to AA-BB-CC-DD.
--
-- Apply with:  psql ... -f <this>
--
-- Every row here is a 1:1 RENAME of a letter-coded account, not a new economic
-- thing. Verified as a pure recode before applying: on both gate configs the
-- per-account amounts are byte-identical and only the codes move.
--
--   A1010  -> 00110100  cash                    corporate/asset/cash-clearing
--   A1090  -> 00110190  suspense                        ... /adjustment
--   L2010  -> 00214000  policy reserves         unallocated/liability/reserves
--   R4010  -> 00411000  undifferentiated premium
--   R4030  -> 00413500  realized capital G/L    corporate/revenue/investments
--   X5070  -> 00514050  increase in reserves    unallocated
--             30514050                          universal life
--   X5010  -> 00516020  death benefits          unallocated
--             30516020                          universal life
--   X5060  -> 00516530  surrender benefits      unallocated / universal life
--   X5050  -> 00516532  maturity benefits       unallocated / universal life
--   X5040  -> 00518500  block overhead          corporate/expense/general
--   A1150  -> 30112500  policy loans            UL/asset/policy loans
--   L2060  -> 30214010  policyholder AV         UL/liability/reserves/fund
--   G44450 -> 30417541  cost of insurance       UL/revenue/charges/COI
--   G44470 -> 30417542  policy charge income    UL/revenue/charges/expense
--
-- `00` is UNALLOCATED, and it is the honest answer rather than a placeholder: a
-- run that names no mapping file has said nothing about which product family
-- anything belongs to, and term/whole-life products have no inforce here so
-- their benefits have no family to claim them yet. Adding `10516020` when term
-- inforce appears is a one-line change.
--
-- THE LETTER-CODED ACCOUNTS ARE NOT RETIRED. The reinsurance bridge still
-- reaches for X5310, R4330, L2015, A1210 and R4310 by code, and
-- `default_account_mappings` still points ten transaction types at them. They
-- also carry every posting made before today, which a ledger does not rewrite.
-- Retiring them is a separate change that has to deal with those callers first.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '00110100', 'Cash and Cash Equivalents', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00110190', 'Suspense - Unclassified Cash Flows', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00214000', 'Policy Reserves - Unallocated', 'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00411000', 'Premium - Unallocated - Total', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00413500', 'Realized Capital Gains (Losses)', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00514050', 'Increase in Aggregate Reserves - Unallocated', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00516020', 'Death Benefits - Unallocated', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00516530', 'Surrender Benefits - Unallocated', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00516532', 'Maturity Benefits - Unallocated', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00518500', 'General and Administrative Expense', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '30112500', 'Policy Loans', 'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '30214010', 'Policyholder Account Values', 'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '30417541', 'Cost of Insurance Charges', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '30417542', 'Policy Charge Income', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '30514050', 'Increase in Aggregate Reserves', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '30516020', 'Death Benefits - Universal Life', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '30516530', 'Surrender Benefits - Universal Life', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '30516532', 'Maturity Benefits - Universal Life', 'Expense', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
