-- Adds the per-policy Minimum Monthly Premium for the basic no-lapse
-- guarantee (`[basic_no_lapse_guarantee]` on a product).
--
-- The amount is company- and product-specific and printed on each policy's
-- schedule, so it is policy-level data: when present it overrides the
-- product's per-$1,000 rate table. NULL means "not stated" and the product
-- table governs; a policy with neither has no basic guarantee.
--
-- Additive and nullable: existing rows and loads behave exactly as before.
ALTER TABLE inforce_policies ADD COLUMN IF NOT EXISTS minimum_monthly_premium NUMERIC NULL;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint WHERE conname = 'inforce_policies_mmp_nonneg_chk'
    ) THEN
        ALTER TABLE inforce_policies ADD CONSTRAINT inforce_policies_mmp_nonneg_chk
            CHECK (minimum_monthly_premium >= 0);
    END IF;
END $$;
