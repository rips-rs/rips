//! Block-level financial adjustments: overhead expenses and reserve additions
//! that cannot be meaningfully attributed to individual policies.

use serde::{Deserialize, Serialize};

/// All block-level adjustments for one block, keyed by block_id in the
/// orchestrator's `block_adjustments` map.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockAdjustments {
    /// Monthly flat-amount expense adjustments (e.g. general overhead).
    #[serde(default)]
    pub expense_adjustments: Vec<ExpenseAdjustment>,
    /// Reserve additions reported as separately-named bases (e.g. asset adequacy).
    #[serde(default)]
    pub reserve_adjustments: Vec<ReserveAdjustment>,
}

/// A block-level, non-attributable expense: overhead that cannot be pushed down
/// to a policy. Added to `expenses_paid` and flowing through the existing
/// `CashFlowCategory::Custom("block_overhead")` ledger path, so double-entry is
/// preserved automatically.
///
/// # Why there is a schedule
///
/// This kind of cost is a handful of **known, finite commitments** — a capital
/// project that needs funding for the next few years and then ends. There will
/// probably be another project afterwards, but nothing is known about it (how
/// big, how long), so it is not modelled. The assumption only has to make the
/// first few projected periods look reasonable against current reality; nobody
/// reads a projected income statement thirty years out.
///
/// A flat amount running forever models the wrong thing twice: the project
/// never ends, and on a block that is running off the overhead per policy rises
/// without limit — which is the company modelling its own graceful end.
///
/// So the shape is [`ReserveAdjustment`]'s, with **one deliberate difference**:
/// past the last entry this goes to **zero**, where a reserve holds its last
/// value. A project that ended stops costing money.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpenseAdjustment {
    /// What this cost is. Non-attributable overhead is negotiated and
    /// apportioned across blocks, so the name is what makes the apportionment
    /// auditable afterwards — whose dollars landed where.
    pub name: String,
    /// Flat monthly dollar amount, used when `schedule` is empty (positive =
    /// expense). The degenerate case of a schedule: one amount, forever.
    #[serde(default)]
    pub amount: f64,
    /// Run-off schedule: `(projection_month, dollar_amount)` pairs sorted
    /// ascending by month. Amounts between entries are linearly interpolated;
    /// **zero before the first entry and zero after the last**. Empty means
    /// "use `amount`", so existing configs are unchanged.
    #[serde(default)]
    pub schedule: Vec<ScheduleEntry>,
}

impl ExpenseAdjustment {
    /// This adjustment's amount at `month`.
    ///
    /// No schedule ⇒ the flat `amount`, every month, as before. With a
    /// schedule, interpolated between entries and **zero outside them** —
    /// including after the last, which is where this differs from a reserve
    /// run-off and is the whole point: the project ends.
    pub fn amount_at(&self, month: u32) -> f64 {
        if self.schedule.is_empty() {
            return self.amount;
        }
        let first = &self.schedule[0];
        if month < first.month {
            return 0.0;
        }
        let last = &self.schedule[self.schedule.len() - 1];
        if month > last.month {
            return 0.0; // the commitment has ended — NOT hold-last
        }
        for pair in self.schedule.windows(2) {
            let (lo, hi) = (&pair[0], &pair[1]);
            if month >= lo.month && month <= hi.month {
                if hi.month == lo.month {
                    return hi.amount;
                }
                let t = f64::from(month - lo.month) / f64::from(hi.month - lo.month);
                return lo.amount + (hi.amount - lo.amount) * t;
            }
        }
        last.amount
    }
}

/// A reserve addition that appears as its own named basis in
/// `block_reserve_monthly`. Applied on reserve-firing months only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReserveAdjustment {
    /// Basis name used as the key in `total_reserves` (e.g. `"asset_adequacy"`).
    pub name: String,
    /// Run-off schedule: `(projection_month, dollar_amount)` pairs sorted
    /// ascending by month. Amounts between entries are linearly interpolated;
    /// zero before the first entry; the last entry's value is held beyond it.
    pub schedule: Vec<ScheduleEntry>,
}

/// One point on a `ReserveAdjustment` run-off schedule.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleEntry {
    pub month: u32,
    pub amount: f64,
}

impl ReserveAdjustment {
    /// Dollar amount at `month`, linearly interpolated from the schedule.
    ///
    /// - Empty schedule → `0.0`
    /// - Before first entry → `0.0`
    /// - Between entries → linear interpolation
    /// - After last entry → hold last value
    pub fn amount_at(&self, month: u32) -> f64 {
        let s = &self.schedule;
        if s.is_empty() {
            return 0.0;
        }
        if month < s[0].month {
            return 0.0;
        }
        if month >= s[s.len() - 1].month {
            return s[s.len() - 1].amount;
        }
        // Linear interpolation between surrounding pair
        let idx = s.partition_point(|e| e.month <= month) - 1;
        let lo = &s[idx];
        let hi = &s[idx + 1];
        let t = (month - lo.month) as f64 / (hi.month - lo.month) as f64;
        lo.amount + t * (hi.amount - lo.amount)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adj(schedule: Vec<(u32, f64)>) -> ReserveAdjustment {
        ReserveAdjustment {
            name: "test".to_string(),
            schedule: schedule
                .into_iter()
                .map(|(month, amount)| ScheduleEntry { month, amount })
                .collect(),
        }
    }

    #[test]
    fn schedule_empty_returns_zero() {
        assert_eq!(adj(vec![]).amount_at(0), 0.0);
        assert_eq!(adj(vec![]).amount_at(100), 0.0);
    }

    #[test]
    fn schedule_before_first_entry_returns_zero() {
        let a = adj(vec![(10, 5_000_000.0), (120, 0.0)]);
        assert_eq!(a.amount_at(0), 0.0);
        assert_eq!(a.amount_at(9), 0.0);
    }

    #[test]
    fn schedule_single_entry_returns_its_amount() {
        let a = adj(vec![(0, 3_000_000.0)]);
        assert_eq!(a.amount_at(0), 3_000_000.0);
        assert_eq!(a.amount_at(50), 3_000_000.0);
        assert_eq!(a.amount_at(200), 3_000_000.0);
    }

    #[test]
    fn schedule_interpolates_between_entries() {
        let a = adj(vec![(0, 5_000_000.0), (60, 2_500_000.0), (120, 0.0)]);
        // Exact on endpoints
        assert_eq!(a.amount_at(0), 5_000_000.0);
        assert_eq!(a.amount_at(60), 2_500_000.0);
        assert_eq!(a.amount_at(120), 0.0);
        // Mid-first-segment: month 30 → halfway between 5M and 2.5M = 3.75M
        assert!((a.amount_at(30) - 3_750_000.0).abs() < 1.0);
        // Mid-second-segment: month 90 → halfway between 2.5M and 0 = 1.25M
        assert!((a.amount_at(90) - 1_250_000.0).abs() < 1.0);
    }

    #[test]
    fn schedule_holds_last_after_end() {
        let a = adj(vec![(0, 5_000_000.0), (60, 0.0)]);
        assert_eq!(a.amount_at(60), 0.0);
        assert_eq!(a.amount_at(100), 0.0);
        assert_eq!(a.amount_at(360), 0.0);

        let b = adj(vec![(0, 5_000_000.0), (60, 1_000_000.0)]);
        assert_eq!(b.amount_at(120), 1_000_000.0);
        assert_eq!(b.amount_at(360), 1_000_000.0);
    }
}

#[cfg(test)]
mod expense_schedule_tests {
    use super::*;

    fn sched(pairs: &[(u32, f64)]) -> ExpenseAdjustment {
        ExpenseAdjustment {
            name: "Core system replacement".into(),
            amount: 0.0,
            schedule: pairs
                .iter()
                .map(|(month, amount)| ScheduleEntry {
                    month: *month,
                    amount: *amount,
                })
                .collect(),
        }
    }

    /// No schedule is the old behaviour exactly: a flat amount, every month.
    /// Existing configs must be unchanged.
    #[test]
    fn no_schedule_is_the_flat_amount_forever() {
        let flat = ExpenseAdjustment {
            name: "Allocated overhead".into(),
            amount: 5_000.0,
            schedule: vec![],
        };
        for m in [0, 1, 120, 359] {
            assert_eq!(flat.amount_at(m), 5_000.0);
        }
    }

    /// The difference from a reserve run-off, and the reason the schedule
    /// exists: a project that ended stops costing money. `ReserveAdjustment`
    /// holds its last value; this must not.
    #[test]
    fn a_finished_project_costs_nothing_after_it_ends() {
        // 50k/month for three years, then done.
        let project = sched(&[(0, 50_000.0), (36, 50_000.0)]);
        assert_eq!(project.amount_at(0), 50_000.0);
        assert_eq!(project.amount_at(36), 50_000.0);
        assert_eq!(
            project.amount_at(37),
            0.0,
            "past the last entry the commitment is over — not held forever"
        );
        assert_eq!(project.amount_at(240), 0.0);
    }

    /// Nothing before it starts, either: a project funded from year 2.
    #[test]
    fn a_project_not_yet_started_costs_nothing() {
        let later = sched(&[(24, 10_000.0), (48, 10_000.0)]);
        assert_eq!(later.amount_at(0), 0.0);
        assert_eq!(later.amount_at(23), 0.0);
        assert_eq!(later.amount_at(24), 10_000.0);
    }

    /// Between entries, linear — so a wind-down can be stated as two points
    /// rather than one row per month.
    #[test]
    fn amounts_interpolate_between_entries() {
        let winding_down = sched(&[(0, 12_000.0), (12, 0.0)]);
        assert_eq!(winding_down.amount_at(0), 12_000.0);
        assert_eq!(winding_down.amount_at(6), 6_000.0);
        assert_eq!(winding_down.amount_at(12), 0.0);
    }

    /// A negative amount is a credit, which the flat field already allowed.
    #[test]
    fn a_negative_amount_is_a_credit() {
        let credit = sched(&[(0, -2_000.0), (12, -2_000.0)]);
        assert_eq!(credit.amount_at(6), -2_000.0);
    }

    #[test]
    fn a_single_entry_is_one_month_only() {
        let one_off = sched(&[(10, 900.0)]);
        assert_eq!(one_off.amount_at(9), 0.0);
        assert_eq!(one_off.amount_at(10), 900.0);
        assert_eq!(one_off.amount_at(11), 0.0);
    }
}
