-- GAAP-only Universal Life charge income accounts.
--
-- Contracts with non-guaranteed elements are accounted on two bases. On the
-- statutory side a UL policy looks like any other product: premium comes in,
-- benefits go out. On the GAAP side the insurer's charge income is tracked in
-- its own accounts, which have no statutory counterpart.
--
-- Codes carry the basis in the account code rather than a column: `G` for GAAP
-- (AGENTS.md, principle 3 — S41010 STAT / G41010 GAAP). The numbers sit in the
-- ASC 944 fee-income block, 4400-4499, alongside Policy Administration Fees
-- and Surrender Charge Income.
--
-- These close a silent failure. config/product_mappings.toml mapped UL_BASIC's
-- coi_charge and expense_charge to R41020 and X53010, codes that exist in no
-- chart and no migration — six-digit numbers carrying account-type letters
-- rather than basis letters, apparently a half-finished scheme change.
-- resolve_extensible_mappings skips a category whose account is missing from
-- the chart, so those two cash flows never reached the ledger: no error, no
-- warning, only a transaction count quietly lower than UL declares it emits.
--
-- Only the two categories the engine actually emits are added. Load Income is
-- part of the same GAAP structure but has no emitter yet, so adding it now
-- would be speculative.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), 'G44450', 'COI Income',            'Revenue', TRUE, NOW(), NOW()),
    (gen_random_uuid(), 'G44470', 'Expense Charge Income', 'Revenue', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
