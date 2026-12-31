-- Premium accounts recoded to AA-BB-CC-DD, and the first four retired.
--
-- 20260914000001 introduced 40100001/40100002/40200001/40200002 under an ad-hoc
-- scheme (major group, line of business, reserved, detail). It is superseded by
-- a fuller one:
--
--     AA  product family    00 unallocated, 10 term, 20 whole life,
--                           30 universal life, 40/45 annuity
--     BB  statement element 11 asset, 21 liability, 31 equity, 41 revenue,
--                           51 benefits+expenses, 61 MEMO / statistical
--     CC  account family    01 cash/clearing/suspense, 10 premiums,
--                           25 policy loans, 40 reserves + account values,
--                           75 charges, 85 general expense, 90 reinsurance
--     DD  subtype           01 first year, 02 renewal, 20 death, 30 surrender,
--                           40 interest credited, 41 COI, 42 expense charge
--
-- So 30411001 reads UL / revenue / premium / first year. The old scheme had no
-- statement-element segment and a reserved third pair with nothing in it; this
-- one is product-first, which matches how the mappings resolve, and its BB=61
-- gives memo and statistical quantities a home that is not "excluded".
--
-- Stored BARE. `30-41-10-01` and `R4010` are both semantic layers over these
-- digits — one segments them, the other speaks conventional accounting
-- language — and either renders from the code. Storing a presentation makes it
-- the fact, which is how a type letter came to bake one basis's answer into an
-- identifier that has more than one.
--
-- AA is the product FAMILY. All five UL product files carry 30: a family earns
-- its own account when the TREATMENT differs, and theirs do not differ.
--
-- `00` is the unallocated default that `[[items]]` names; each product
-- overrides with its own family. Premium landing there is premium nobody
-- claimed — more informative than suspense, because the kind is still known.
--
-- RETIRING THE OLD FOUR, not deleting them. They carry no journal entries in
-- this database (verified: 0), but ClickHouse holds 23,190 postings to 40200002
-- from runs already made. A ledger does not rewrite history, so those runs keep
-- their codes and the rows stay resolvable; the accounts simply stop being
-- available to new ones.
--
-- Apply with:  psql ... -f <this>

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '00411001', 'Premium - Unallocated - First Year',    'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '00411002', 'Premium - Unallocated - Renewal',       'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '10411001', 'Premium - Term Life - First Year',      'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '10411002', 'Premium - Term Life - Renewal',         'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20411001', 'Premium - Whole Life - First Year',     'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '20411002', 'Premium - Whole Life - Renewal',        'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '30411001', 'Premium - Universal Life - First Year', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '30411002', 'Premium - Universal Life - Renewal',    'Revenue', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;

UPDATE chart_of_accounts
   SET is_active = FALSE, updated_at = NOW()
 WHERE account_code IN ('40100001', '40100002', '40200001', '40200002')
   AND is_active;
