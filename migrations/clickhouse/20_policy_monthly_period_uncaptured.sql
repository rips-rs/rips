-- ClickHouse Migration 20: the four MonthlyPeriod fields nothing stored.
--
-- `policy_monthly_period` is described in its own comment as "the
-- variance-analysis table" — the per-policy, per-month mirror of the cycle's
-- output. It mirrored 34 of 39 fields. This adds the four that are real
-- quantities (the 39th, `month`, is the key).
--
-- Why it matters that these were missing: the far end of a projection is a
-- diagnostic instrument. Nobody reads year 20, but an anomaly there becomes a
-- five-year-window problem in a decade, and you cannot spot an anomaly in a
-- quantity that was never written down. Bigger items are easier to see than
-- smaller ones, which is an argument for storing the smaller ones rather than
-- against it.
--
--   acquisition_expense / maintenance_expense
--     The company's own attributable expense, per policy. These already exist
--     at BLOCK level (migration 19) as the accumulation across policies. What
--     was absent is the attribution: you could see a block's projected expense
--     and not say which policy incurred it. Since the acquisition half is
--     exactly what GAAP asks the DAC question of, per-policy attribution is
--     the prerequisite for answering it per policy.
--
--     Distinct from `expense_charges` (already stored), which is what the
--     POLICYHOLDER paid and is revenue to the company, and from block-level
--     non-attributable overhead, which has no policy-level truth at all and is
--     deliberately absent from this table.
--
--   lapse_prevention_gap
--     The UNCAPPED shortfall. `lapse_prevention_top_up` (stored since
--     migration 13) is the capped amount actually applied. When the cap binds,
--     gap > top_up and the difference is the shortfall the policy ate — which
--     is invisible with only the applied amount stored.
--
--   premium_suspended_share
--     The fraction of scheduled premium suspended. 0.0 = fully paying,
--     1.0 = fully suspended. Without it, a reduced premium in the data is
--     indistinguishable from a policy that simply pays less.
--
-- All four DEFAULT 0, so rows written before this migration read as zero —
-- which is the correct value for every run where the feature was off, and is
-- also what an unconfigured product produces. ClickHouse ALTER ... ADD COLUMN
-- is metadata-only; no rewrite of existing parts.
--
-- Date: 2026-09-12
-- Spec: spec/transaction-account-mapping (the item inventory this completes)

ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS acquisition_expense Float64 DEFAULT 0
    COMMENT 'Projected company expense the company defers under GAAP (deferrable rows). Per policy; the block-level accumulation is block_liability_monthly.acquisition_expense. Zero unless the resolved assumptions carry an expense component. Populated from MonthlyPeriod.acquisition_expense.';

ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS maintenance_expense Float64 DEFAULT 0
    COMMENT 'Projected company expense that is a period cost on both bases (non-deferrable rows). Per policy. Zero unless the resolved assumptions carry an expense component. Populated from MonthlyPeriod.maintenance_expense.';

ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS lapse_prevention_gap Float64 DEFAULT 0
    COMMENT 'Uncapped lapse-prevention shortfall. When the cap binds this exceeds lapse_prevention_top_up, and the difference is the shortfall not made up. Populated from MonthlyPeriod.lapse_prevention_gap.';

ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS premium_suspended_share Float64 DEFAULT 0
    COMMENT 'Fraction of scheduled premium suspended this month: 0.0 = fully paying, 1.0 = fully suspended. Remitted premium is scheduled x (1 - this), before any lapse-prevention top-up. Populated from MonthlyPeriod.premium_suspended_share.';
