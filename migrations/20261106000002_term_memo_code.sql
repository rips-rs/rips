-- Term: insurance in force, memo (2026-11-06).
--
-- Apply with:  psql ... -f <this>
--
-- Until now a term block (TERM_10, TERM_20, TERM_30) posted its insurance in
-- force to UL's 30616020 through the [alm.accounts] overlay. It gets the term
-- family's own code:
--
--   10616020  insurance in force, inforce-weighted, memo against 00619590.
--             DD = 20, as ISWL's 20616020.
--
-- Term carries no cash value, so it has no surrender-value memo; lives in
-- force stays on the shared 30619500.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '10616020', 'Memo - Insurance In Force - Term', 'Asset', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
