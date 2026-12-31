-- ClickHouse Migration 19: projected company expense on block_liability_monthly.
--
-- Migration 18 separated the UL policy charges from company overhead. Neither
-- of those is the company's *attributable* expense — the cost of underwriting,
-- issuing and administering the policy — which RIPS did not project at all
-- until spec/projected-company-expenses.
--
-- Two columns, not one. GAAP can only ask the DAC question of the acquisition
-- half (ASC 944-30-25-1A capitalization criteria, amortized per 944-30-35-3A),
-- and a total cannot be decomposed after the fact. Storing the sum would make
-- the DAC answer unrecoverable for any run already written.
--
-- Both are zero unless the product's resolved assumptions carry an expense
-- component, so rows written before this migration and rows from unconfigured
-- products are indistinguishable and both correct.
--
-- These are REPORTED, not spent: they are absent from net_cash_flow, because
-- the policy charges still stand in for company expense in the asset march.
-- See docs/architecture/value_capture.md.
--
-- IF NOT EXISTS keeps the migration re-runnable.

ALTER TABLE block_liability_monthly
    ADD COLUMN IF NOT EXISTS acquisition_expense Float64 DEFAULT 0 AFTER total_policy_charges;

ALTER TABLE block_liability_monthly
    ADD COLUMN IF NOT EXISTS maintenance_expense Float64 DEFAULT 0 AFTER acquisition_expense;
