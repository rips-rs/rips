-- Adds a whole-life policy loan's accrued interest and its own loan terms
-- (spec/policy-loans REQ-503, REQ-105, design DQ-6).
--
-- `loan_balance` already exists: the principal with the interest capitalised
-- at past anniversaries. `loan_accrued_interest` is the interest since the
-- last anniversary. `loan_rate` and `loaned_fund_spread` are the policy's own
-- terms, which replace the product's wholesale: the rate alone for whole life
-- and par WL, both for ISWL. NULL means "not stated": no accrued interest, and
-- the product's terms.
--
-- Additive and nullable: existing rows and loads behave exactly as before.
ALTER TABLE inforce_policies ADD COLUMN IF NOT EXISTS loan_accrued_interest DECIMAL(18, 2) NULL;
ALTER TABLE inforce_policies ADD COLUMN IF NOT EXISTS loan_rate DECIMAL(9, 6) NULL;
ALTER TABLE inforce_policies ADD COLUMN IF NOT EXISTS loaned_fund_spread DECIMAL(9, 6) NULL;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint WHERE conname = 'inforce_policies_loan_terms_chk'
    ) THEN
        ALTER TABLE inforce_policies ADD CONSTRAINT inforce_policies_loan_terms_chk
            CHECK (
                (loan_accrued_interest IS NULL OR loan_accrued_interest >= 0)
                AND (loan_rate IS NULL OR (loan_rate >= 0 AND loan_rate < 1))
                AND (loaned_fund_spread IS NULL OR loaned_fund_spread >= 0)
            );
    END IF;
END $$;
