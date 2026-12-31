-- The annuity family (AA = 40): the variable annuity's accounts.
--
-- Apply with:  psql ... -f <this>
--
-- spec/variable-annuity D-5. A family earns its own accounts when the
-- TREATMENT differs, and an annuity's does: the single consideration is a
-- policyholder deposit on every basis (a [[presentation]] row says so per
-- basis), the growth credited is the separate account's and is SIGNED (a
-- falling month posts DR account values / CR growth credited, the VUL swap),
-- the contract charges (M&E, admin, the GMDB rider fee) are fee income
-- against the account value, and there is no cost of insurance.
--
--   consideration      DR 00110100 cash          / CR 40214010 account values
--   growth, positive   DR 40517540 growth        / CR 40214010
--   growth, negative   DR 40214010               / CR 40517540
--   contract charges   DR 40214010               / CR 40417542 (sub-accounts me / admin / gmdb_fee)
--   withdrawal         DR 40214010 (gross)       / CR 00110100 (net) + CR 40417543 (charge on the excess)
--   death claim        DR 40516020               / CR 00110100;  DR 40214010 / CR 40514050 (the release)
--   surrender          DR 40516530 (net)         / CR 00110100;  DR 40214010 / CR 40514050
--
-- 40417543 activates DD = 43 (surrender charge), reserved until now: the
-- charge on a withdrawal's excess over the free allowance is income the UL
-- family folds into its account-value release, and a statement should show
-- it. The charge on a FULL surrender stays inside the release, as for UL.
--
-- 40614000 is the memo account-value level for the family (BB = 61).

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '40411001', 'Premium - Variable Annuity - Single',        'Revenue',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40214010', 'Policyholder Account Values - Annuity',      'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40517540', 'Fund Growth Credited - Variable Annuity',    'Expense',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40417542', 'Contract Charge Income - Annuity',           'Revenue',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40417543', 'Surrender Charge Income - Annuity',          'Revenue',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40516020', 'Death Benefits - Annuity',                   'Expense',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40516530', 'Surrender Benefits - Annuity',               'Expense',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40514050', 'Increase in Aggregate Reserves - Annuity',   'Expense',   TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40614000', 'Memo - Account Value In Force - Annuity',    'Asset',     TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
