-- Memo / statistical accounts (BB = 61), and the offset they pair against.
--
-- Apply with:  psql ... -f <this>
--
-- Quantities that belong in reporting and must never reach the trial balance as
-- economics: exposure, counts, in-force totals. `BB = 61` is what makes
-- "exclude these from the financials" a property of the CODE rather than a
-- special case bolted onto the balance check.
--
--   30614000  Memo - Account Value In Force
--   30619500  Memo - Lives In Force
--   00619590  Memo - Statistical Offset
--
-- POSTED AS THE MONTHLY CHANGE, NOT THE LEVEL. A ledger accumulates and a level
-- does not, so posting total_account_value every month would make the balance
-- the sum of 360 monthly levels. Posting the change makes the running balance
-- EQUAL the level at any month — verified end to end: 6,455,005.68 in the
-- ledger against 6,455,005.68 summed from the final-month block results.
--
-- EACH PAIRS AGAINST THE OFFSET, so a memo posting balances like any other and
-- `is_balanced` needs no exception. That is the point. The alternative —
-- single-sided entries the balance check knows to skip — couples the balance
-- rule to a list of accounts, and a rule with a list in it is one rename from
-- being wrong.
--
-- OPT-IN. Remove `memo_offset` from [alm.accounts] and nothing posts at all, so
-- a run that says nothing about memo accounts gets exactly the ledger it had.
--
-- Only two quantities so far, and the reason is the same defect this spec was
-- written for: of the exposure measures worth carrying, only total_account_value
-- and total_eom_inforce survive aggregation onto MonthlyBlockResult. Face amount
-- in force and surrender value in force are per-policy and dropped, so they need
-- aggregating before they can be posted.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '30614000', 'Memo - Account Value In Force', 'Asset',     TRUE, NOW(), NOW()),
    (gen_random_uuid(), '30619500', 'Memo - Lives In Force',         'Asset',     TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00619590', 'Memo - Statistical Offset',     'Liability', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
