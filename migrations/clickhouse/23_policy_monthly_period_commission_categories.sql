-- ClickHouse Migration 23: per-category commission on policy_monthly_period.
--
-- The sibling of migration 21. A commission category is a set of commission
-- payments sharing an accounting treatment — first year, renewal — which is to
-- say sharing a ledger account. Unlike the expense side, the codes already
-- exist: X5210 Commission Expense - First Year, X5220 Renewal.
--
-- Policy-level calculations expand this table rather than getting their own;
-- see .claude/skills/add-policy-period-field. Commissions are dense — computed
-- every month for every inforce policy, from the same cycle as premium — and a
-- missing value genuinely means zero.
--
-- A Map for the same reason as expenses: category names are author-defined in
-- the assumption TOML, so a column each would demand a migration every time an
-- actuary names a new one.
--
--   Reading:    commissions_by_category['first_year']
--   Rolling up: sumMap(commissions_by_category)   -- plain sum() is rejected
--
-- NOTE ON HISTORY: an empty map is correct for every row written before this,
-- and also for every row written before commissions had a calculator at all.
-- `[commissions]` was schema-only until 2026-09-13 — parsed, validated,
-- surfaced in the portal with a SCHEMA-ONLY chip, and computed by nothing. So
-- an empty map here does NOT mean a policy paid no commission; it means the
-- run predates commissions being modelled.
--
-- ALTER ... ADD COLUMN is metadata-only; no rewrite of existing parts.
--
-- Date: 2026-09-13

ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS commissions_by_category Map(String, Float64)
    COMMENT 'Commission per category, per policy-month. One entry per [[commissions.categories]] in the resolved assumption; a category is one accounting treatment, hence one ledger account (X5210 first year, X5220 renewal). EMPTY DOES NOT MEAN ZERO COMMISSION on runs before 2026-09-13: commissions were schema-only and computed by nothing. Roll up with sumMap(). Populated from MonthlyPeriod.commissions_by_category.';
