-- Adds the per-policy UL death-benefit option to the inforce registry.
--
-- The death-benefit option is a contract form the policyholder chose, so it is
-- policy-level data: when present it overrides the product TOML's
-- `default_db_option`, and the engine groups non-default policies into their
-- own affinity block. NULL means "not stated" and the product default governs
-- — the same rule as a blank `db_option` in a contract CSV.
--
-- Values are the engine's canonical names. The CSV loader also accepts the
-- single letters A/B/C; the registry stores only the long form so a query
-- never has to know both spellings.
--
-- Additive and nullable: existing rows and loads that don't set it behave
-- exactly as before.
ALTER TABLE inforce_policies ADD COLUMN IF NOT EXISTS db_option TEXT NULL;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint WHERE conname = 'inforce_policies_db_option_chk'
    ) THEN
        ALTER TABLE inforce_policies ADD CONSTRAINT inforce_policies_db_option_chk
            CHECK (db_option IN ('LevelA', 'IncreasingB', 'ReturnOfPremiumC'));
    END IF;
END $$;
