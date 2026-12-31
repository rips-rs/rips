//! Commission categories: durations down, premium-relative rates across.
//!
//! # The same shape as an expense category, and a narrower one
//!
//! A commission category is a set of commission payments sharing an accounting
//! treatment — first year, renewal — which is to say sharing a ledger account.
//! `X5210 Commission Expense - First Year` and `X5220 Commission Expense -
//! Renewal` already exist in the chart for exactly this split, which is one
//! more account than the expense side has.
//!
//! It is narrower than an expense category in two ways, and both simplify it:
//!
//! - **Every column is a rate on a premium quantity.** So there is no inflate
//!   flag and no inflation anchor: a rate does not inflate, its underlying
//!   quantity does. V-08 — "commission rows must use percent bases" — stops
//!   being a validation rule and becomes something the format cannot express.
//! - **`year_range` was already duration banding**, written the long way. The
//!   shipped rows say `[1,1]`, `[2,10]`, `[11,999]`; a category says `from = 1`,
//!   `from = 2`, `from = 11`.
//!
//! # When a commission pays
//!
//! `CommissionItem` has no timing field, and nothing has ever computed a
//! commission, so this was undefined rather than decided. Three of the four
//! columns are unambiguous — a rate on premium is earned when the premium
//! arrives. The fourth is not, which is why it is named for its answer:
//! [`CommissionDurationRow::pct_target_premium_once`] pays a single time, in
//! the first month of its band, because a persistency bonus is one payment and
//! not a rate levied on every receipt in the year.
//!
//! See `flexible-engine/src/expense_category.rs` for the sibling.

use std::sync::Arc;

use serde::Deserialize;

use crate::expenses::ExpenseDrivers;
use actuarial_math::error::{ActuarialError, ActuarialResult};

/// One duration band. Values hold until the next row's `from`; the last row
/// holds for every later duration.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CommissionDurationRow {
    /// First policy year this row applies to (1-based).
    pub from: u16,
    /// Rate on premium paid this month, up to the target premium.
    #[serde(default)]
    pub pct_premium_up_to_target: f64,
    /// Rate on premium paid this month in excess of the target premium.
    #[serde(default)]
    pub pct_premium_over_target: f64,
    /// Rate on all premium paid this month, regardless of target.
    #[serde(default)]
    pub pct_paid_premium: f64,
    /// Rate on the **target** premium, paid ONCE in the first month of this
    /// band rather than on every premium receipt.
    ///
    /// Named for its timing because the row model could not state one. A
    /// persistency bonus is a single payment for having persisted; charging it
    /// per receipt would multiply it by however many times the policyholder
    /// happened to pay.
    #[serde(default)]
    pub pct_target_premium_once: f64,
}

/// One commission category: a name, a ledger account, and its table.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommissionCategory {
    /// "first_year", "renewal".
    pub name: Arc<str>,
    /// Chart of Accounts code, or `"unassigned"`. Unlike expenses, the codes
    /// already exist: `X5210` first year, `X5220` renewal.
    #[serde(default)]
    pub account: Option<String>,
    /// Whether this category's cost is deferrable under GAAP. First-year
    /// commission is the classic DAC item.
    ///
    /// **Transitional**, for the same reason it is on an expense category:
    /// deferral is a property of the account, and this retires when `account`
    /// stops being `"unassigned"`.
    #[serde(default)]
    pub deferrable: bool,
    /// Duration bands, ascending by `from`.
    #[serde(default)]
    pub durations: Vec<CommissionDurationRow>,
    /// Uniform multiplicative adjustments, per category — the same shape and
    /// the same reasoning as on an expense category.
    #[serde(default)]
    pub adjustments: Vec<crate::assumption_bundle::ExpenseAdjustmentConfig>,
}

impl CommissionCategory {
    /// Validate the table's shape, collecting every problem.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut problems = Vec::new();
        let who = &self.name;

        if self.name.trim().is_empty() {
            problems.push("commission category has an empty name".to_string());
        }
        if self.durations.is_empty() {
            problems.push(format!("commission category '{who}': no duration rows"));
        }
        if let Some(first) = self.durations.first()
            && first.from != 1
        {
            problems.push(format!(
                "commission category '{who}': duration rows must start at 1, got {}. \
                 A category paying nothing in year 1 says so with a row of zeros, \
                 so the silence is a statement rather than an omission",
                first.from
            ));
        }
        for pair in self.durations.windows(2) {
            if pair[1].from <= pair[0].from {
                problems.push(format!(
                    "commission category '{who}': duration rows must ascend; {} follows {}",
                    pair[1].from, pair[0].from
                ));
            }
        }
        for row in &self.durations {
            for (label, v) in [
                ("pct_premium_up_to_target", row.pct_premium_up_to_target),
                ("pct_premium_over_target", row.pct_premium_over_target),
                ("pct_paid_premium", row.pct_paid_premium),
                ("pct_target_premium_once", row.pct_target_premium_once),
            ] {
                if !v.is_finite() {
                    problems.push(format!(
                        "commission category '{who}': duration {} column '{label}' is not finite ({v})",
                        row.from
                    ));
                }
            }
        }

        problems.sort();
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems)
        }
    }

    /// The row governing `policy_year`, and the policy month that band began.
    fn band_for(&self, policy_year: u16) -> Option<(&CommissionDurationRow, u32)> {
        let row = self
            .durations
            .iter()
            .rev()
            .find(|r| r.from <= policy_year)
            .or_else(|| self.durations.first())?;
        // Policy month the band opens: year `from` starts at month
        // `(from - 1) * 12 + 1`.
        let first_month = (u32::from(row.from).saturating_sub(1)) * 12 + 1;
        Some((row, first_month))
    }

    /// This category's commission for one policy-month.
    ///
    /// The premium-rate columns are earned when premium arrives, so they are
    /// zero in a month with no payment — no levelising, because a commission
    /// rides the receipt. The once-per-band column fires on the band's first
    /// month whether or not premium arrives that month.
    pub fn monthly_amount(&self, drivers: &ExpenseDrivers) -> ActuarialResult<f64> {
        let adj = if self.adjustments.is_empty() {
            1.0
        } else {
            crate::expenses::uniform_adjustment_factor(&self.adjustments, &self.name)?
        };
        self.monthly_amount_with_adj(drivers, adj)
    }

    /// Hot-path variant accepting a precomputed uniform adjustment factor
    /// (cached once on `FlexibleAssumptions` when commissions are attached).
    pub(crate) fn monthly_amount_with_adj(
        &self,
        drivers: &ExpenseDrivers,
        adj: f64,
    ) -> ActuarialResult<f64> {
        let (row, band_first_month) = self.band_for(drivers.policy_year).ok_or_else(|| {
            ActuarialError::Validation(format!(
                "commission category '{}' has no duration rows",
                self.name
            ))
        })?;

        let up_to = row.pct_premium_up_to_target * drivers.premium.min(drivers.target_premium);
        let over =
            row.pct_premium_over_target * (drivers.premium - drivers.target_premium).max(0.0);
        let all = row.pct_paid_premium * drivers.premium;

        let once = if drivers.policy_month == band_first_month {
            row.pct_target_premium_once * drivers.target_premium
        } else {
            0.0
        };

        let total = (up_to + over + all + once) * adj;

        if !total.is_finite() {
            return Err(ActuarialError::Validation(format!(
                "commission category '{}' resolved to a non-finite amount ({total}) at policy year {}",
                self.name, drivers.policy_year
            )));
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drivers(policy_month: u32, premium: f64) -> ExpenseDrivers {
        ExpenseDrivers {
            policy_month,
            policy_year: u16::try_from(policy_month.div_ceil(12)).unwrap(),
            premium,
            target_premium: 5_000.0,
            inforce: 1.0,
            ..Default::default()
        }
    }

    fn one_column(row: CommissionDurationRow) -> CommissionCategory {
        CommissionCategory {
            name: "c".into(),
            account: None,
            deferrable: false,
            durations: vec![row],
            adjustments: vec![],
        }
    }

    #[test]
    fn up_to_target_applies_to_capped_premium() {
        // Premium 8,000 against a 5,000 target: 5,000 is "up to".
        let d = drivers(13, 8_000.0);
        let got = one_column(CommissionDurationRow {
            from: 1,
            pct_premium_up_to_target: 0.05,
            ..Default::default()
        })
        .monthly_amount(&d)
        .unwrap();
        assert!((got - 0.05 * 5_000.0).abs() < 1e-12);
    }

    #[test]
    fn over_target_applies_to_excess_premium() {
        let d = drivers(13, 8_000.0);
        let got = one_column(CommissionDurationRow {
            from: 1,
            pct_premium_over_target: 0.02,
            ..Default::default()
        })
        .monthly_amount(&d)
        .unwrap();
        assert!((got - 0.02 * 3_000.0).abs() < 1e-12, "the 3,000 excess");
    }

    #[test]
    fn pct_paid_premium_applies_to_full_premium() {
        let d = drivers(133, 8_000.0);
        let got = one_column(CommissionDurationRow {
            from: 1,
            pct_paid_premium: 0.005,
            ..Default::default()
        })
        .monthly_amount(&d)
        .unwrap();
        assert!((got - 0.005 * 8_000.0).abs() < 1e-12);
    }

    /// A commission is earned when the premium arrives, so a month with no
    /// payment pays nothing. No levelising: it rides the receipt.
    #[test]
    fn a_month_with_no_premium_pays_no_commission() {
        let d = drivers(14, 0.0);
        let got = one_column(CommissionDurationRow {
            from: 1,
            pct_premium_up_to_target: 0.55,
            pct_paid_premium: 0.005,
            ..Default::default()
        })
        .monthly_amount(&d)
        .unwrap();
        assert_eq!(got, 0.0);
    }

    /// The column the row model could not state a timing for. A persistency
    /// bonus is ONE payment; charging it per receipt would multiply it by
    /// however many times the policyholder happened to pay.
    #[test]
    fn the_once_column_fires_once_at_the_start_of_its_band() {
        let bonus = CommissionCategory {
            name: "bonus".into(),
            account: None,
            deferrable: true,
            durations: vec![
                CommissionDurationRow {
                    from: 1,
                    ..Default::default()
                },
                CommissionDurationRow {
                    from: 5,
                    pct_target_premium_once: 0.10,
                    ..Default::default()
                },
                CommissionDurationRow {
                    from: 6,
                    ..Default::default()
                },
            ],
            adjustments: vec![],
        };

        // Year 5 opens at policy month 49.
        assert!(
            (bonus.monthly_amount(&drivers(49, 5_000.0)).unwrap() - 0.10 * 5_000.0).abs() < 1e-12,
            "fires on the band's first month"
        );
        // And not again, premium or no premium.
        for m in [50, 55, 60] {
            assert_eq!(bonus.monthly_amount(&drivers(m, 5_000.0)).unwrap(), 0.0);
        }
        // Nor before, nor after the band closes.
        assert_eq!(bonus.monthly_amount(&drivers(48, 5_000.0)).unwrap(), 0.0);
        assert_eq!(bonus.monthly_amount(&drivers(61, 5_000.0)).unwrap(), 0.0);
    }

    /// It fires whether or not premium arrives that month — it is a reward for
    /// having persisted, not a rate on a receipt.
    #[test]
    fn the_once_column_does_not_need_a_premium_that_month() {
        let bonus = CommissionCategory {
            name: "bonus".into(),
            account: None,
            deferrable: true,
            durations: vec![
                CommissionDurationRow {
                    from: 1,
                    ..Default::default()
                },
                CommissionDurationRow {
                    from: 5,
                    pct_target_premium_once: 0.10,
                    ..Default::default()
                },
            ],
            adjustments: vec![],
        };
        assert!((bonus.monthly_amount(&drivers(49, 0.0)).unwrap() - 500.0).abs() < 1e-12);
    }

    /// Bands hold until the next `from`, and the last holds forever — the
    /// `[11, 999]` trail row written honestly.
    #[test]
    fn bands_hold_until_the_next_row() {
        let c = CommissionCategory {
            name: "renewal".into(),
            account: None,
            deferrable: false,
            durations: vec![
                CommissionDurationRow {
                    from: 1,
                    ..Default::default()
                },
                CommissionDurationRow {
                    from: 2,
                    pct_premium_up_to_target: 0.05,
                    ..Default::default()
                },
                CommissionDurationRow {
                    from: 11,
                    pct_paid_premium: 0.005,
                    ..Default::default()
                },
            ],
            adjustments: vec![],
        };
        let at = |y: u16| {
            c.monthly_amount(&drivers(u32::from(y) * 12 - 5, 8_000.0))
                .unwrap()
        };
        assert_eq!(at(1), 0.0, "nothing in year 1, stated as a row of zeros");
        assert!((at(2) - 0.05 * 5_000.0).abs() < 1e-12);
        assert!((at(10) - 0.05 * 5_000.0).abs() < 1e-12);
        assert!((at(11) - 0.005 * 8_000.0).abs() < 1e-12, "trail takes over");
        assert!((at(40) - 0.005 * 8_000.0).abs() < 1e-12, "and holds");
    }

    #[test]
    fn rows_must_start_at_one_and_ascend() {
        let mut c = one_column(CommissionDurationRow {
            from: 3,
            ..Default::default()
        });
        assert!(
            c.validate()
                .unwrap_err()
                .iter()
                .any(|p| p.contains("must start at 1"))
        );
        c.durations = vec![
            CommissionDurationRow {
                from: 1,
                ..Default::default()
            },
            CommissionDurationRow {
                from: 1,
                ..Default::default()
            },
        ];
        assert!(
            c.validate()
                .unwrap_err()
                .iter()
                .any(|p| p.contains("must ascend"))
        );
    }

    /// Every column is a rate, so a dollar-basis commission is not merely
    /// invalid — it is inexpressible. V-08 becomes structural.
    #[test]
    fn a_dollar_basis_commission_cannot_be_written() {
        let toml = r#"
name = "flat override"
[[durations]]
from       = 1
per_policy = 250.0
"#;
        assert!(
            toml::from_str::<CommissionCategory>(toml).is_err(),
            "there is no dollar column to put it in"
        );
    }

    #[test]
    fn a_margin_multiplies_the_category() {
        use crate::valuation_assumptions::AdjustmentTypeConfig;
        let d = drivers(13, 8_000.0);
        let plain = one_column(CommissionDurationRow {
            from: 1,
            pct_premium_up_to_target: 0.05,
            ..Default::default()
        })
        .monthly_amount(&d)
        .unwrap();

        let mut margined = one_column(CommissionDurationRow {
            from: 1,
            pct_premium_up_to_target: 0.05,
            ..Default::default()
        });
        margined.adjustments = vec![crate::assumption_bundle::ExpenseAdjustmentConfig {
            name: "margin".into(),
            adj_type: AdjustmentTypeConfig::OverallFactor,
            value: Some(1.10),
            applies_to: crate::assumption_bundle::ExpenseAdjustmentScope::All,
            rationale: String::new(),
        }];
        let got = margined.monthly_amount(&d).unwrap();
        assert!((got / plain - 1.10).abs() < 1e-12);
    }
}
