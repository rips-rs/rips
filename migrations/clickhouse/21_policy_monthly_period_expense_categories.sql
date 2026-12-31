-- ClickHouse Migration 21: per-category company expense on policy_monthly_period.
--
-- An expense category is a set of costs sharing an accounting treatment —
-- acquisition, maintenance, attributable overhead — which is to say sharing a
-- ledger account. The engine computes one amount per category per policy-month
-- (`MonthlyPeriod.expenses_by_category`); this is where it lands.
--
-- WHY A COLUMN HERE, NOT A TABLE
--
-- Policy-level calculations expand this table. It is the per-policy per-month
-- mirror of the cycle's output — its own comment calls it "the
-- variance-analysis table" — and a separate table would mean every analysis
-- comparing expense against the account value or premium it sits beside needs
-- a join.
--
-- `policy_reserve_breakdown` is separate for a reason that does NOT apply
-- here: reserves fire at the inner-loop valuation cadence, not monthly, and an
-- absent row there is meaningfully different from a zero. Expenses are dense —
-- every month, every inforce policy, from the same cycle as premium and COI —
-- and a missing value genuinely means zero.
--
-- WHY A MAP, NOT A COLUMN PER CATEGORY
--
-- Category names are author-defined in the assumption TOML. A column each
-- would put the category list in the schema and demand a migration every time
-- an actuary names a new one. `Map(String, Float64)` keeps the list in data.
--
-- Reading:   expenses_by_category['maintenance']
-- Rolling up: sumMap(expenses_by_category)   -- key-wise; plain sum() is
--             rejected with ILLEGAL_TYPE_OF_ARGUMENT on a Map.
--
-- An empty map is the correct value for every row written before this and for
-- every bundle authored as `[[expenses.items]]` rows rather than categories.
-- ALTER ... ADD COLUMN is metadata-only; no rewrite of existing parts.
--
-- Date: 2026-09-13

ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS expenses_by_category Map(String, Float64)
    COMMENT 'Projected company expense per category, per policy-month. One entry per [[expenses.categories]] in the resolved assumption; a category is one accounting treatment, hence one ledger account. Empty for rows predating this column and for assumptions authored as expense rows. Roll up with sumMap(); plain sum() is rejected on a Map. Populated from MonthlyPeriod.expenses_by_category.';
