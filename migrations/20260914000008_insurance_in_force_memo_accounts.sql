-- Insurance in force and surrender value in force, as memo accounts (BB = 61).
--
-- Apply with:  psql ... -f <this>
--
--   30616020  Memo - Insurance In Force
--   30616530  Memo - Surrender Value In Force
--
-- These are the two quantities 20260914000006 said it could not post, for the
-- reason stated there: face amount and surrender value did not survive
-- aggregation onto MonthlyBlockResult. They do now — the block month computes
-- both and carries them as `total_face_amount` and `total_surrender_value`.
--
-- WEIGHTED BY INFORCE, which is the whole of the change and the only part that
-- can be got wrong quietly. `MonthlyPeriod` does not use one convention for its
-- levels: `eom_account_value` is already pool-level, while `death_benefit` and
-- `surrender_value` are PER POLICY. A plain sum of `death_benefit` is a
-- reasonable-looking line of code that reports a cohort which is 40% lapsed at
-- full face. `inforce_weighted_exposure` is a named function with a test
-- against it for that reason alone.
--
-- POSTED AS THE MONTHLY CHANGE against 00619590, like the rest of the series,
-- so the running balance equals the level at any month and a memo entry still
-- balances on its own.
--
-- CC = 60 is the death family and CC = 65 the surrender family, which is why
-- face amount reads 6020 and surrender value 6530: the memo tracks the exposure
-- that each benefit family is measured against.
--
-- With these, the classic statutory in-force exhibit — lives, face amount,
-- account value, cash value — is available from the ledger alone.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '30616020', 'Memo - Insurance In Force',      'Asset', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '30616530', 'Memo - Surrender Value In Force', 'Asset', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
