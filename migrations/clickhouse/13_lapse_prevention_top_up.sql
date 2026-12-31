-- ClickHouse Migration 13: Add lapse_prevention_top_up column to policy_monthly_period.
--
-- This column captures the additional gross premium computed by the lapse-prevention
-- feature for a given policy-month. When the feature is off (lapse_prevention = None
-- on FlexibleAssumptions), the value is zero. When enabled, it records the CAPPED
-- top-up amount actually applied to the cycle (not the uncapped gap). Source field:
-- MonthlyPeriod.lapse_prevention_top_up in actuarial-math/src/flexible/output.rs.
--
-- ADD COLUMN with DEFAULT 0 ensures backward compatibility (NFR-005): existing
-- partition data returns 0 for the new column without a partition rewrite or
-- DROP/RECREATE. Historical rows correctly return 0 because the feature was not
-- present in those runs.
--
-- IF NOT EXISTS makes the migration idempotent — safe to re-run on a replicated
-- cluster where one replica already applied it.
--
-- Date: 2026-05-14

ALTER TABLE policy_monthly_period
    ADD COLUMN IF NOT EXISTS lapse_prevention_top_up Float64 DEFAULT 0
    COMMENT 'Additional gross premium applied above stated premium to prevent lapse (backward-walk linear solve). Zero when feature is off or no top-up was needed. Populated from MonthlyPeriod.lapse_prevention_top_up.';
