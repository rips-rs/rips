-- 40100001/40100002/40200001/40200002 — premium at the grain the statements need, and the
-- first accounts in this chart coded the way a real general ledger codes them.
--
-- PLAIN NUMBERS, no type letter, grouped by leading digits: 401x is traditional
-- premium, 402x is universal-life premium, the last digit is the duration.
--
-- The letter is omitted deliberately. A type prefix bakes ONE basis's
-- classification into the identifier, and these accounts do not have one answer:
--
--   40200001 universal-life first-year premium
--     statutory — Premium Income, REVENUE (SSAP No. 51R: UL premium is premium
--                 income like any other product)
--     GAAP      — Policyholder Deposits, LIABILITY (FAS 97 / ASC 944-825: the
--                 policyholder is handing the company money it owes back, so it
--                 belongs on the balance sheet and never touches income)
--
-- Same posting, two statements. The difference lives in the [[presentation]]
-- section of config/product_mappings.toml, not in the account code and not in
-- `account_type` — which is why this is not a pair of G-prefixed accounts
-- posted to twice.
--
-- `account_type` below is the STATUTORY answer, which is what the ALM ledger is
-- otherwise a view of, and what an account with no presentation entry falls
-- back to. It is not the whole truth for 40200001/40200002 and is not meant to be.
--
-- Which of these a product uses is per-product mapping: the item is
-- `first_year_premium` on a term contract and a UL contract alike, and the
-- product's [products.<CODE>.accounts] section decides where it lands.
--
-- Values match standard_accounts() and config/product_mappings.toml exactly.
-- No default_account_mappings rows: these are reached through the item
-- mapping, not through a transaction type.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '40100001', 'Premium - First Year - Traditional',    'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40100002', 'Premium - Renewal - Traditional',       'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40200001', 'Premium - First Year - Universal Life', 'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), '40200002', 'Premium - Renewal - Universal Life',    'Revenue', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
