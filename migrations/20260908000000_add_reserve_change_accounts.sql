-- X5070, Increase in Aggregate Reserves, and L2015, Reserve Credit for
-- Reinsurance Ceded — the two accounts a reserve movement posts between,
-- plus the `reserve_expense` default mapping.
--
-- The transaction generator posted every non-income category against cash,
-- ReserveChange included: a reserve increase was DR L2010 / CR A1010, which
-- reduced the liability it meant to raise and took the amount out of cash.
-- Statutory accounting reflects the period change in policy reserves in the
-- summary of operations (SSAP No. 51R ¶35), so the entry is DR X5070 /
-- CR L2010 and cash is untouched. The ceded reserve credit is a reduction
-- of reserves, not an asset (SSAP No. 61R ¶37); it had posted DR L2430
-- Reinsurance Premiums Payable / CR cash and now posts DR L2015 / CR X5070.
--
-- `reserve_expense` is, like `cash`, an "other side" key rather than a
-- transaction type of its own: the block-registry resolver reads it into
-- ExtensibleAccountMappings.reserve_expense_account. Values match
-- standard_accounts() and config/product_mappings.toml. Re-runnable.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), 'X5070', 'Increase in Aggregate Reserves', 'Expense', TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'L2015', 'Reserve Credit for Reinsurance Ceded', 'Liability', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;

INSERT INTO default_account_mappings (id, transaction_type, account_code)
VALUES
    (gen_random_uuid(), 'reserve_expense', 'X5070')
ON CONFLICT (transaction_type) DO NOTHING;
