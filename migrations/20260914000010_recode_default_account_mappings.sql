-- `default_account_mappings` recoded to AA-BB-CC-DD, and three accounts it
-- needed that did not exist.
--
-- Apply with:  psql ... -f <this>
--
-- This is the LAST holder of letter codes outside the chart itself. Unlike
-- every other step of the recode it is DATA, not Rust: ten rows in a Postgres
-- table that `BlockRegistry` loads at startup.
--
--   cash              A1010 -> 00110100
--   premium           R4010 -> 00411000
--   death_claim       X5010 -> 00516020
--   surrender         X5060 -> 00516530
--   maturity_benefit  X5050 -> 00516532
--   reserve_change    L2010 -> 00214000
--   reserve_expense   X5070 -> 00514050
--   commission        X5020 -> 00515500   (new)
--   dac_amort         X5030 -> 00513000   (new)
--   investment_income R4020 -> 00413512   (new)
--
-- THREE HAD NO 8-DIGIT HOME. The ALM recode covered the seven that the item
-- path also posts through; commissions, DAC and investment income are posted
-- by nothing today, so nothing had created a code for them.
--
--   00515500  CC = 55, the commission family. First-year and renewal split as
--             DD = 01 / 02 on the day the split is needed.
--   00513000  CC = 30, deferred acquisition cost. This is the AMORTIZATION
--             expense; the DAC asset itself would be 00113000, and nothing
--             computes one yet.
--   00413512  DD = 12 is "Net", and net investment income is the statutory
--             line by that name. It does NOT take 00413500, the natural
--             "investment, total" slot, because R4030 Realized Capital Gains
--             already recoded there and moving a live account would move the
--             ledger for no gain. From scratch the realized line would be the
--             subtype and this the total. It is the wrong way round, and
--             saying so is cheaper than churning a posted account.
--
-- NOT VERIFIED BY `make ledger-gate`, for a blunter reason than the
-- reinsurance bridge had. `rips-engine` never constructs a `BlockRegistry` at
-- all — only the older `rips` binary does — and the `blocks` table is EMPTY, so
-- `resolve_extensible_account_mappings` has no block to resolve against. Its
-- one production call site discards the result and checks `.is_none()` as a
-- precondition. This table therefore controls nothing that runs today.
--
-- SO THE MIGRATION GATES ITSELF. `resolve_extensible_account_mappings` SILENTLY
-- SKIPS any non-cash mapping whose code is absent from the chart, which means a
-- typo here would drop a transaction type with no error anywhere — the same
-- silent-drop class this spec has spent its life closing. The DO block below
-- refuses to commit unless every row resolves to an active account and all ten
-- transaction types are present. A companion test,
-- `every_default_account_mapping_target_is_in_the_chart`, mirrors these pairs
-- so the Rust side fails too.

BEGIN;

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '00515500', 'Commission Expense',   'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00513000', 'DAC Amortization',     'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00413512', 'Net Investment Income', 'Revenue', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;

UPDATE default_account_mappings AS d
SET account_code = v.new_code
FROM (VALUES
    ('cash',              '00110100'),
    ('premium',           '00411000'),
    ('death_claim',       '00516020'),
    ('surrender',         '00516530'),
    ('maturity_benefit',  '00516532'),
    ('reserve_change',    '00214000'),
    ('reserve_expense',   '00514050'),
    ('commission',        '00515500'),
    ('dac_amort',         '00513000'),
    ('investment_income', '00413512')
) AS v(txn_type, new_code)
WHERE d.transaction_type = v.txn_type;

-- Refuse to commit on anything the runtime would swallow.
DO $$
DECLARE
    unresolved TEXT;
    missing    TEXT;
BEGIN
    SELECT string_agg(d.transaction_type || ' -> ' || d.account_code, ', ')
      INTO unresolved
      FROM default_account_mappings d
      LEFT JOIN chart_of_accounts c
             ON c.account_code = d.account_code AND c.is_active
     WHERE c.id IS NULL;

    IF unresolved IS NOT NULL THEN
        RAISE EXCEPTION
            'default_account_mappings points at accounts that are absent or inactive: %',
            unresolved;
    END IF;

    SELECT string_agg(t, ', ')
      INTO missing
      FROM unnest(ARRAY[
            'cash', 'premium', 'death_claim', 'surrender', 'maturity_benefit',
            'reserve_change', 'reserve_expense', 'commission', 'dac_amort',
            'investment_income'
      ]) AS t
     WHERE t NOT IN (SELECT transaction_type FROM default_account_mappings);

    IF missing IS NOT NULL THEN
        RAISE EXCEPTION 'default_account_mappings is missing transaction types: %', missing;
    END IF;

    IF (SELECT count(*) FROM default_account_mappings WHERE account_code !~ '^[0-9]{8}$') > 0 THEN
        RAISE EXCEPTION 'a default mapping is still on a letter code';
    END IF;
END $$;

COMMIT;
