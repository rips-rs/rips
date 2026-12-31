-- 30412540 Policy Loan Interest Income.
--
-- Apply with:  psql ... -f <this>
--
-- `AA-41-25-40` in the taxonomy. Loan interest is the insurer's income and is
-- CAPITALISED onto the loan asset rather than deducted from account value:
--
--   DR 30112500  policy loans     (the balance grows by the interest)
--   CR 30412540  interest income
--
-- That is what the engine does under BOTH interest conventions —
-- `loan.loan_balance += monthly_interest` immediately under Advance, and the
-- same at anniversary under Arrears — and it never debits account value.
--
-- THE ITEM'S COUNTERPART WAS WRONG AND IS CORRECTED IN THE SAME CHANGE.
-- `ProjectionItem::LoanInterest` declared `Counterpart::PolicyLiability`, so
-- mapping it would have posted `DR account value / CR income` — reducing the
-- policyholder's balance by interest the engine charged to the loan. Balanced,
-- silent, and wrong, which is the combination that gets a test.
--
-- 30612500 Memo - Policy Loan Balance resolves what would otherwise be a
-- blocker. The two loan BALANCE flows cannot post to the asset account: a loan
-- advance should be `DR loan asset / CR cash`, but the engine's loan has no
-- funding leg — `loan.loaned_av` PARTITIONS account value without reducing it,
-- and the asset side is `market_value = cash + policy_loans` with policy_loans
-- assigned from the liability total each month. Booking the advance would
-- manufacture a cash movement the model never made.
--
-- Carried as MEMO (BB = 61) the balance is visible and reconcilable without
-- asserting economics that did not happen, which is where the supplied design
-- note puts the closely related collateral figure anyway: "insurers rarely book
-- 'collateral' as a liability or contra-asset". Posted as the monthly change
-- against the statistical offset, like every other memo quantity.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '30412540', 'Policy Loan Interest Income', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '30612500', 'Memo - Policy Loan Balance',   'Asset',   TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
