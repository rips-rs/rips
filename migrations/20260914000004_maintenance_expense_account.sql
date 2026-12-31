-- 30518500 Maintenance Expense - Universal Life, and 00518500 renamed to say
-- what it is.
--
-- Apply with:  psql ... -f <this>
--
-- THE FIRST ITEM TO MOVE OFF `unassigned`. Everything before this was a rename;
-- this one is a real ledger movement — 31,338.60 leaves suspense on both the
-- fallback and the per-product path — which is why it goes on its own, with its
-- own delta to inspect (spec/transaction-account-mapping D-5).
--
-- CC = 85 is the maintenance / general-expense family, and AA carries the whole
-- distinction between the two kinds of it:
--
--   00518500  UNALLOCATED — block overhead. Company expense belonging to no
--             policy, added by the orchestrator on top of the march. There is
--             no product to attribute it to, and `00` says exactly that.
--   30518500  UNIVERSAL LIFE — the maintenance expense the projection
--             attributes to UL policies, item `maintenance_expense`.
--
-- Same family, different attribution. On a run naming no mapping file the two
-- merge into 00518500 — the honest consequence of such a run having said
-- nothing about product family — and the emitter still separates them
-- (`block_adjustment` vs `alm_block`).
--
-- The rename of 00518500 is cosmetic and safe: it carries no postings under the
-- old description, having been created hours earlier in 20260914000003.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '30518500', 'Maintenance Expense - Universal Life', 'Expense', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;

UPDATE chart_of_accounts
   SET description = 'General and Administrative Expense - Unallocated', updated_at = NOW()
 WHERE account_code = '00518500'
   AND description <> 'General and Administrative Expense - Unallocated';
