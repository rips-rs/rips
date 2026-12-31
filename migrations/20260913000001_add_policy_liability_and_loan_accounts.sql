-- L2060 Policyholder Account Values and A1150 Policy Loans — the two
-- counterparts a UL projection needs and the chart did not have.
--
-- About twenty money flows per policy per month reach the transaction
-- generator (spec/transaction-account-mapping PR-3). Most of them are not cash
-- on either leg:
--
--   * A COI charge, an expense charge, loan interest, a withdrawal fee, a
--     surrender charge and credited interest all move against the
--     POLICYHOLDER ACCOUNT VALUE. The company books revenue (or expense) and
--     simultaneously owes the policyholder less (or more). No money moves.
--   * Account value released with a dying or lapsing life is the same
--     liability falling.
--   * A policy loan advanced or repaid moves the POLICY-LOAN ASSET.
--
-- Without these rows those flows would have to settle against A1010 Cash,
-- which would move the cash line by amounts that were never payments —
-- av_released_at_death alone is the account value of every dying life.
--
-- L2060 is DISTINCT from L2010 Policy Reserves and does not replace it. The
-- reserve is a valuation the company computes; the account value is the
-- balance the contract itself defines. A UL contract has both, and they differ.
--
-- A1150: SSAP No. 49 treats policy loans as an admitted asset. The model
-- already carries the balance (MonthlyPeriod::loan_balance); the chart simply
-- had nowhere to put it.
--
-- Values match standard_accounts(), FALLBACK_ALM_ACCOUNTS and [alm.accounts]
-- exactly. No default_account_mappings rows: like `cash` and `suspense`, these
-- are counterparts rather than transaction types.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), 'L2060', 'Policyholder Account Values', 'Liability', TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'A1150', 'Policy Loans', 'Asset', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
