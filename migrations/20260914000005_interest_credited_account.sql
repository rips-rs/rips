-- 30517540 Interest Credited to Account Value.
--
-- Apply with:  psql ... -f <this>
--
-- An EXPENSE that increases a liability: DR 30517540 / CR 30214010. Crediting
-- interest means the company owes the policyholder more than it did, and that
-- costs it something. The taxonomy puts it at UL / benefits+expenses / charges
-- / interest-credited, and the counterpart follows the ITEM rather than the
-- mapping, so it settles against the account value and never against cash.
--
-- NO `00` UNALLOCATED TWIN, and that is a rule rather than an omission. An item
-- EVERY product has — premium, death claims, maintenance expense — earns an
-- unallocated default so a run that named no product family still posts it
-- somewhere honest. An item only SOME products have does not: a term contract
-- credits no interest, so `00517540` would name a thing that cannot happen.
--
-- The consequence is that `[[items]]` leaves `interest_credited` on
-- `unassigned` and the UL product section supplies the account. That is
-- `unassigned` meaning "no product-neutral answer", not "posts nowhere" — a
-- distinction that only became readable once `[[items]]` actually drove
-- posting.
--
-- Ledger movement: 438,458.37 out of suspense on the per-product path. The
-- fallback path is unchanged and correctly so — it names no product mappings,
-- so there is no UL section for it to read.
--
-- Suspense's DEBIT side is now empty. What remains is the two account-value
-- releases on the credit side, which need a gross-versus-net presentation
-- decision rather than a code.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), '30517540', 'Interest Credited to Account Value', 'Expense', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
