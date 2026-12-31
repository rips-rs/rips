-- The fixed annuity's accounts (spec/fixed-annuity D-9, DQ-1; actuary,
-- 2026-11-10). Each product type within a family is kept apart so it can be
-- identified: every item that moves a fixed annuity's fund value has its own
-- account in AA = 40, none shared with the variable annuity. The VA holds the
-- canonical DDs, so these take the next free pair beside each.
--
-- Apply with:  psql ... -f <this>
--
--   40214011  the account value, the policy_liability counterpart
--   40411011  the single consideration
--   40517546  interest credited (the declared rate, then the block's, >= GMIR)
--   40516535  partial withdrawals
--   40417546  the surrender charge on a withdrawal's excess
--   40514051  the account value released at death and surrender
--   40516026  death benefits, max(AV, MGSV)
--   40516536  surrender benefits, and the MGSV paid when the account empties
--   40614011  memo: account value in force

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '40214011', 'Policyholder Account Values - Fixed Annuity', 'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40411011', 'Premium - Fixed Annuity - Single', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40517546', 'Interest Credited - Fixed Annuity', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40516535', 'Partial Withdrawals - Fixed Annuity', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40417546', 'Surrender Charge Income - Fixed Annuity', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40514051', 'Increase in Aggregate Reserves - Fixed Annuity', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40516026', 'Death Benefits - Fixed Annuity', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40516536', 'Surrender Benefits - Fixed Annuity', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40614011', 'Memo - Account Value In Force - Fixed Annuity', 'Asset', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
