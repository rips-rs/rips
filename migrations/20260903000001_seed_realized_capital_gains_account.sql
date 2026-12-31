-- Seed R4030, Realized Capital Gains (Losses).
--
-- The account has been defined in standard_accounts() since 2026-06-12
-- (0b6d516, "reinvest-liquidation PR-2 — R4030 ledger wiring") but was never
-- inserted into the books of record. A diff of standard_accounts() against the
-- live chart found it as the single point of drift: 23 accounts in code, 22 in
-- the database, everything else matching exactly on description and type.
--
-- It is not decorative. build_alm_account_mappings maps
-- CashFlowCategory::RealizedCapitalGainLoss to R4030 for ALM forced-sale gains
-- and losses (REQ-432, sign-aware: gain = DR Cash / CR R4030, loss = DR R4030 /
-- CR Cash).
--
-- The deployed rips-engine has not been affected, because it builds its chart
-- in memory from ChartOfAccounts::from_standard_accounts() rather than loading
-- it from PostgreSQL, and the Rust list has always contained R4030. The gap
-- matters for anything that reads the chart from the database, and
-- journal_entries.account_id carries a foreign key onto chart_of_accounts — so
-- persisting a realized-G/L entry that referenced a missing R4030 row would
-- fail the insert outright rather than degrade quietly.
--
-- Values match standard_accounts() exactly.

INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)
VALUES
    (gen_random_uuid(), 'R4030', 'Realized Capital Gains (Losses)', 'Revenue', TRUE, NOW(), NOW())
ON CONFLICT (account_code) DO NOTHING;
