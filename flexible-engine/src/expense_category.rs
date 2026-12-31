//! The expense-category format: one category, one ledger account, one
//! accounting treatment.
//!
//! # What a category is
//!
//! A table of **durations down, six fixed expense kinds across** — the shape an
//! expense study is actually authored in:
//!
//! ```text
//!           per_policy  fy_extra  pct_paid_premium  per_surrender  per_death  per_maturity
//! anchor    calendar    issue     calendar          calendar       calendar   calendar
//! inflate   yes         no        n/a (a rate)      yes            yes        yes
//! dur 1     50          5         0.01              2.5            2.0        1.5
//! dur 21    40          0         0                 2.5            2.0        1.5
//! ```
//!
//! A category is acquisition, maintenance, attributable overhead — and it
//! exists because it needs its own **accounting treatment**, which is to say
//! its own ledger account. That is the whole reason to split them, and it is
//! an accounting reason rather than an actuarial one: an accounting team
//! decides what is deferrable, and in a projection system the account encodes
//! that decision. You add a category when you need another treatment, not when
//! you think of another kind of cost.
//!
//! ("Bucket" is deliberately not used here. In RIPS it means a fund bucket or a
//! CG bucket — a different thing.)
//!
//! # Why six fixed columns rather than a basis enum
//!
//! Each column carries its own basis **and** timing by identity, so the
//! fourteen-basis × six-timing cross-product does not arise. The row model it
//! replaces was general in the wrong dimension: eight of its bases are used by
//! nothing, while the one thing a real study needs — an expense at maturity —
//! could not be expressed at all.
//!
//! Duration variation is the row index, not a `year_range` band. A row holds
//! until the next `from`, and the last row holds for every later duration —
//! which is right here and wrong for a block-level adjustment, where the
//! commitment ends (see `insurance_core::alm::block_adjustments`).
//!
//! # Inflation
//!
//! Two anchors, because a cost can be a fact about the **company** or about the
//! **policy**:
//!
//! - [`InflationAnchor::Calendar`] — inflate from the projection start. Two
//!   policies at the same calendar month cost the same regardless of when they
//!   were issued. On a reserve reprojection the projection starts at the
//!   valuation date.
//! - [`InflationAnchor::Issue`] — a column that does not inflate may name it,
//!   but an **inflating** column anchored at issue is refused at load
//!   (actuary, 2026-09-29): no methodology here asks for a cost inflating from
//!   each policy's own issue month.
//!
//! A `CY(2012)` marker in a study is **documentation of which study the number
//! came from**, not an instruction to trend it forward from 2012. The stated
//! amount is taken as current. Recording the vintage without acting on it is
//! deliberate: silently trending a number someone has already updated would
//! double-count the update, and nothing in the file can tell the two apart.
//!
//! This module is pure — no engine types, so every column is testable one at a
//! time. Wiring it into the bundle and the cycle is separate work.

use std::sync::Arc;

use serde::Deserialize;

use crate::expenses::ExpenseDrivers;
use actuarial_math::error::{ActuarialError, ActuarialResult};

/// Where a column's inflation starts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InflationAnchor {
    /// From the projection start — the cost is a calendar fact about the company.
    #[default]
    Calendar,
    /// From the policy's issue month — the cost is a fact about the policy.
    Issue,
}

/// Per-column metadata: the sheet's "CY/IY" and "Inflate" header rows.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColumnSpec {
    /// Whether this column's amounts inflate.
    #[serde(default)]
    pub inflate: bool,
    /// Which clock the inflation runs on. Ignored when `inflate` is false.
    #[serde(default)]
    pub anchor: InflationAnchor,
    /// Free-text vintage of the study this number came from, e.g. `"CY(2012)"`.
    /// Audit only — it does NOT trend the amount (see the module docs).
    #[serde(default)]
    pub stated: Option<String>,
}

/// The six columns' specs.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColumnSpecs {
    #[serde(default)]
    pub per_policy: ColumnSpec,
    #[serde(default)]
    pub fy_extra: ColumnSpec,
    /// A rate, so it never inflates — stating `inflate = true` here is refused
    /// at load rather than silently ignored (the row model's V-07 rule).
    #[serde(default)]
    pub pct_paid_premium: ColumnSpec,
    #[serde(default)]
    pub per_surrender: ColumnSpec,
    #[serde(default)]
    pub per_death: ColumnSpec,
    #[serde(default)]
    pub per_maturity: ColumnSpec,
    #[serde(default)]
    pub at_issue: ColumnSpec,
    #[serde(default)]
    pub per_thousand: ColumnSpec,
    /// A rate, so it never inflates.
    #[serde(default)]
    pub pct_account_value: ColumnSpec,
    /// A rate, so it never inflates.
    #[serde(default)]
    pub pct_nar: ColumnSpec,
    /// A rate, so it never inflates.
    #[serde(default)]
    pub pct_first_year_premium: ColumnSpec,
}

impl ColumnSpecs {
    /// Whether any column inflates on the `Issue` clock.
    pub(crate) fn has_issue_inflation(&self) -> bool {
        [
            &self.per_policy,
            &self.fy_extra,
            &self.pct_paid_premium,
            &self.per_surrender,
            &self.per_death,
            &self.per_maturity,
            &self.at_issue,
            &self.per_thousand,
            &self.pct_account_value,
            &self.pct_nar,
            &self.pct_first_year_premium,
        ]
        .iter()
        .any(|c| c.inflate && c.anchor == InflationAnchor::Issue)
    }
}

/// One duration band. Values hold until the next row's `from`; the last row
/// holds for every later duration.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurationRow {
    /// First policy year this row applies to (1-based).
    pub from: u16,
    /// Annual cost per policy, levelised to a twelfth.
    #[serde(default)]
    pub per_policy: f64,
    /// Additional annual cost per policy in policy year 1 only, levelised.
    #[serde(default)]
    pub fy_extra: f64,
    /// Rate on premium paid this month.
    #[serde(default)]
    pub pct_paid_premium: f64,
    /// Cost per surrender, applied to the month's surrender count.
    #[serde(default)]
    pub per_surrender: f64,
    /// Cost per death claim, applied to the month's death count.
    #[serde(default)]
    pub per_death: f64,
    /// Cost per maturity, applied to the month's maturity count. The row model
    /// had no basis for this at all.
    #[serde(default)]
    pub per_maturity: f64,

    // ── The rest of what a study actually states ──────────────────────────
    //
    // The first six columns came from an illustrative workbook. These five are
    // the (basis, timing) pairs the shipped assumptions use that it did not
    // show — without them the row model cannot be expressed, which is the
    // difference between a format and a subset.
    /// One-time cost at issue, in full, in policy month 1. NOT `fy_extra`,
    /// which is an annual year-one amount levelised over twelve months:
    /// underwriting happens once, and spreading it changes both the present
    /// value and when DAC capitalisation occurs.
    #[serde(default)]
    pub at_issue: f64,
    /// Annual cost per $1,000 of face amount, levelised.
    #[serde(default)]
    pub per_thousand: f64,
    /// Annual rate on account value, levelised.
    #[serde(default)]
    pub pct_account_value: f64,
    /// Annual rate on net amount at risk, levelised.
    #[serde(default)]
    pub pct_nar: f64,
    /// Rate on first-year premium, charged at issue. On a flexible-premium
    /// contract the year-one total is not knowable in month 1, so this is
    /// premium-to-date — the same answer the row model gives.
    #[serde(default)]
    pub pct_first_year_premium: f64,
}

/// One category: a name, a ledger account, and its table.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpenseCategory {
    /// "acquisition", "maintenance", "attributable_overhead".
    pub name: Arc<str>,
    /// Chart of Accounts code, or `"unassigned"`. The category exists because
    /// it needs its own accounting treatment, and the account is that
    /// treatment.
    #[serde(default)]
    pub account: Option<String>,
    /// Whether this category's cost is deferrable under GAAP.
    ///
    /// **Transitional.** Deferral is a property of the account a category posts
    /// to — `A1030` is what "deferred" means — so this retires when
    /// `account` stops being `"unassigned"`. Until then something has to carry
    /// the GAAP split, and one flag per category is the right altitude for it:
    /// the row model asked the same question once per row, which is why a
    /// single expense study could answer it inconsistently.
    #[serde(default)]
    pub deferrable: bool,
    #[serde(default)]
    pub columns: ColumnSpecs,
    /// Duration bands, ascending by `from`.
    #[serde(default)]
    pub durations: Vec<DurationRow>,
    /// Uniform multiplicative adjustments — a VM-20 §9.E prudent-estimate
    /// margin, most often.
    ///
    /// **Per category, not per section.** A margin is a statement about a
    /// particular cost: the prudence appropriate to acquisition need not be the
    /// prudence appropriate to maintenance. And a reserve basis, whose
    /// accounting endpoint is one liability movement with no DAC question to
    /// answer, can state a single category and apply its margin in one place.
    ///
    /// Only `overall_factor` is meaningful; the rate-shaped variants are
    /// rejected rather than ignored, through the same
    /// [`crate::expenses::adjustment_factor`] the row path uses.
    #[serde(default)]
    pub adjustments: Vec<crate::assumption_bundle::ExpenseAdjustmentConfig>,
}

/// The inflation factors for one month, one per anchor.
///
/// Passed in rather than computed here so this module stays free of dates and
/// of the bundle's `InflationConfig`.
#[derive(Debug, Clone, Copy)]
pub struct InflationFactors {
    /// Factor from the projection start to this month.
    pub calendar: f64,
    /// Factor from the policy's issue month to this month.
    pub issue: f64,
}

impl InflationFactors {
    /// No inflation on either clock.
    pub const NONE: Self = Self {
        calendar: 1.0,
        issue: 1.0,
    };

    fn for_column(&self, spec: &ColumnSpec) -> f64 {
        if !spec.inflate {
            return 1.0;
        }
        match spec.anchor {
            InflationAnchor::Calendar => self.calendar,
            InflationAnchor::Issue => self.issue,
        }
    }
}

impl ExpenseCategory {
    /// Validate the table's shape. Collects every problem, so one load tells
    /// the author everything wrong rather than the first thing.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut problems = Vec::new();
        let who = &self.name;

        if self.name.trim().is_empty() {
            problems.push("category has an empty name".to_string());
        }
        if self.durations.is_empty() {
            problems.push(format!("category '{who}': no duration rows"));
        }
        for (label, spec) in [
            ("pct_paid_premium", &self.columns.pct_paid_premium),
            ("pct_account_value", &self.columns.pct_account_value),
            ("pct_nar", &self.columns.pct_nar),
            (
                "pct_first_year_premium",
                &self.columns.pct_first_year_premium,
            ),
        ] {
            if spec.inflate {
                problems.push(format!(
                    "category '{who}': {label} is a rate and cannot inflate"
                ));
            }
        }
        // Inflation runs on the calendar clock only (actuary, 2026-09-29): a
        // cost inflating from each policy's own issue month is not something a
        // methodology here asks for, so it is refused rather than supported.
        for (label, spec) in [
            ("per_policy", &self.columns.per_policy),
            ("fy_extra", &self.columns.fy_extra),
            ("per_surrender", &self.columns.per_surrender),
            ("per_death", &self.columns.per_death),
            ("per_maturity", &self.columns.per_maturity),
            ("at_issue", &self.columns.at_issue),
            ("per_thousand", &self.columns.per_thousand),
        ] {
            if spec.inflate && spec.anchor == InflationAnchor::Issue {
                problems.push(format!(
                    "category '{who}': {label} inflates from issue; inflation runs from \
                     the projection start, so state anchor = \"calendar\" (or omit it)"
                ));
            }
        }
        if let Some(first) = self.durations.first()
            && first.from != 1
        {
            problems.push(format!(
                "category '{who}': duration rows must start at 1, got {}",
                first.from
            ));
        }
        for pair in self.durations.windows(2) {
            if pair[1].from <= pair[0].from {
                problems.push(format!(
                    "category '{who}': duration rows must ascend; {} follows {}",
                    pair[1].from, pair[0].from
                ));
            }
        }
        for row in &self.durations {
            for (label, v) in [
                ("per_policy", row.per_policy),
                ("fy_extra", row.fy_extra),
                ("pct_paid_premium", row.pct_paid_premium),
                ("per_surrender", row.per_surrender),
                ("per_death", row.per_death),
                ("per_maturity", row.per_maturity),
                ("at_issue", row.at_issue),
                ("per_thousand", row.per_thousand),
                ("pct_account_value", row.pct_account_value),
                ("pct_nar", row.pct_nar),
                ("pct_first_year_premium", row.pct_first_year_premium),
            ] {
                if !v.is_finite() {
                    problems.push(format!(
                        "category '{who}': duration {} column '{label}' is not finite ({v})",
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

    /// The row governing `policy_year`. `None` only when there are no rows.
    fn row_for(&self, policy_year: u16) -> Option<&DurationRow> {
        // The last row whose `from` is at or below this year; the final row
        // holds for every later duration.
        self.durations
            .iter()
            .rev()
            .find(|r| r.from <= policy_year)
            .or_else(|| self.durations.first())
    }

    /// This category's expense for one policy-month.
    ///
    /// The dollar columns are annual and levelise to a twelfth so the expense
    /// line does not sawtooth on a timing convention — the same choice the row
    /// model made for `Annual`. The per-event columns multiply the month's own
    /// counts, and the rate column applies to the month's premium.
    pub fn monthly_amount(
        &self,
        drivers: &ExpenseDrivers,
        inflation: &InflationFactors,
    ) -> ActuarialResult<f64> {
        let adj = if self.adjustments.is_empty() {
            1.0
        } else {
            crate::expenses::uniform_adjustment_factor(&self.adjustments, &self.name)?
        };
        self.monthly_amount_with_adj(drivers, inflation, adj)
    }

    /// Hot-path variant accepting a precomputed uniform adjustment factor
    /// (cached once on `ResolvedExpenses` to avoid repeating adjustment-list
    /// validation on every policy-month).
    pub(crate) fn monthly_amount_with_adj(
        &self,
        drivers: &ExpenseDrivers,
        inflation: &InflationFactors,
        adj: f64,
    ) -> ActuarialResult<f64> {
        let row = self.row_for(drivers.policy_year).ok_or_else(|| {
            ActuarialError::Validation(format!(
                "expense category '{}' has no duration rows",
                self.name
            ))
        })?;
        let c = &self.columns;

        // Order of operations mirrors the row model exactly:
        // `(amount x quantity) x inflation x share`, with the annual share the
        // literal `1.0 / 12.0`. Dividing by 12 instead, or applying inflation
        // in a different place, changes the last bit — and then migrating a
        // shipped assumption stops being a translation and starts being a
        // re-authoring. `row_model_equivalence` asserts bit equality per
        // column, which is what makes the migration checkable.
        const MONTHLY: f64 = 1.0 / 12.0;
        let lev = |amount: f64, quantity: f64, spec: &ColumnSpec| {
            (amount * quantity) * inflation.for_column(spec) * MONTHLY
        };
        let once = |amount: f64, quantity: f64, spec: &ColumnSpec| {
            (amount * quantity) * inflation.for_column(spec)
        };

        // Annual dollar amounts on a head count.
        let per_policy = lev(row.per_policy, drivers.inforce, &c.per_policy);

        // Year 1 only — the sheet's "FY extra", which carries a value at
        // duration 1 and zero after.
        let fy_extra = if drivers.policy_year == 1 {
            lev(row.fy_extra, drivers.inforce, &c.fy_extra)
        } else {
            0.0
        };

        // One-time at issue, in full. NOT a twelfth: underwriting happens once.
        let at_issue = if drivers.policy_month == 1 {
            once(row.at_issue, drivers.inforce, &c.at_issue)
        } else {
            0.0
        };

        // Annual amounts on an exposure. `face_amount` is per contract so it
        // carries `inforce`; `account_value` and `net_amount_at_risk` arrive
        // pool-level already and must not be scaled again.
        let per_thousand = lev(
            row.per_thousand,
            drivers.face_amount / 1000.0 * drivers.inforce,
            &c.per_thousand,
        );
        let pct_account_value = lev(
            row.pct_account_value,
            drivers.account_value,
            &c.pct_account_value,
        );
        let pct_nar = lev(row.pct_nar, drivers.net_amount_at_risk, &c.pct_nar);

        // Rates on premium. Neither levelises: they ride the payment.
        let pct_premium = once(row.pct_paid_premium, drivers.premium, &c.pct_paid_premium);
        let pct_first_year_premium = if drivers.policy_month == 1 {
            once(
                row.pct_first_year_premium,
                drivers.first_year_premium,
                &c.pct_first_year_premium,
            )
        } else {
            0.0
        };

        // Per-event costs: the counts are already decrement-weighted.
        let per_surrender = once(row.per_surrender, drivers.surrender_count, &c.per_surrender);
        let per_death = once(row.per_death, drivers.death_count, &c.per_death);
        let per_maturity = once(row.per_maturity, drivers.maturity_count, &c.per_maturity);

        let total = (per_policy
            + fy_extra
            + pct_premium
            + per_surrender
            + per_death
            + per_maturity
            + at_issue
            + per_thousand
            + pct_account_value
            + pct_nar
            + pct_first_year_premium)
            * adj;
        if !total.is_finite() {
            return Err(ActuarialError::Validation(format!(
                "expense category '{}' resolved to a non-finite amount ({total}) at policy year {}",
                self.name, drivers.policy_year
            )));
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Maintenance sheet of the authored workbook, verbatim.
    const MAINTENANCE_TOML: &str = r#"
name    = "maintenance"
account = "unassigned"

[columns.per_policy]
inflate = true
anchor  = "calendar"
stated  = "CY(2012)"

[columns.fy_extra]
inflate = false
anchor  = "issue"

[columns.pct_paid_premium]
inflate = false

[columns.per_surrender]
inflate = true
anchor  = "calendar"
stated  = "CY(2015)"

[columns.per_death]
inflate = true
anchor  = "calendar"
stated  = "CY(2015)"

[columns.per_maturity]
inflate = true
anchor  = "calendar"
stated  = "CY(2015)"

[[durations]]
from             = 1
per_policy       = 50.0
fy_extra         = 5.0
pct_paid_premium = 0.01
per_surrender    = 2.5
per_death        = 2.0
per_maturity     = 1.5

[[durations]]
from             = 11
per_policy       = 50.0
per_surrender    = 2.5
per_death        = 2.0
per_maturity     = 1.5

[[durations]]
from             = 21
per_policy       = 40.0
per_surrender    = 2.5
per_death        = 2.0
per_maturity     = 1.5
"#;

    fn sheet() -> ExpenseCategory {
        let w: ExpenseCategory = toml::from_str(MAINTENANCE_TOML).expect("category parses");
        w.validate().expect("category is valid");
        w
    }

    /// One live, one of everything, so a column reading the wrong driver gives
    /// a visibly wrong number rather than a coincidentally right one.
    fn drivers(policy_year: u16) -> ExpenseDrivers {
        ExpenseDrivers {
            policy_month: u32::from(policy_year) * 12,
            policy_year,
            inforce: 1.0,
            premium: 0.0,
            surrender_count: 0.0,
            death_count: 0.0,
            maturity_count: 0.0,
            ..Default::default()
        }
    }

    #[test]
    fn the_authored_workbook_parses() {
        let w = sheet();
        assert_eq!(w.name.as_ref(), "maintenance");
        assert_eq!(w.durations.len(), 3);
        assert_eq!(w.columns.per_policy.stated.as_deref(), Some("CY(2012)"));
        assert_eq!(w.columns.fy_extra.anchor, InflationAnchor::Issue);
    }

    /// Annual per policy levelises to a twelfth, so the line does not sawtooth.
    #[test]
    fn per_policy_is_an_annual_amount_levelised() {
        let got = sheet()
            .monthly_amount(&drivers(2), &InflationFactors::NONE)
            .unwrap();
        assert!((got - 50.0 / 12.0).abs() < 1e-12, "got {got}");
    }

    /// The last row holds for every later duration — 21+ is 40, not zero and
    /// not an error. This is the opposite of a block adjustment, where the
    /// commitment ends.
    #[test]
    fn the_last_duration_row_holds_forever() {
        let w = sheet();
        for year in [21, 40, 95] {
            let got = w
                .monthly_amount(&drivers(year), &InflationFactors::NONE)
                .unwrap();
            assert!((got - 40.0 / 12.0).abs() < 1e-12, "year {year} got {got}");
        }
    }

    /// And a band applies from its `from` up to the next one.
    #[test]
    fn a_band_applies_until_the_next_row() {
        let w = sheet();
        let at = |y| {
            w.monthly_amount(&drivers(y), &InflationFactors::NONE)
                .unwrap()
        };
        assert!((at(10) - 50.0 / 12.0).abs() < 1e-12);
        assert!((at(11) - 50.0 / 12.0).abs() < 1e-12);
        assert!((at(20) - 50.0 / 12.0).abs() < 1e-12);
        assert!((at(21) - 40.0 / 12.0).abs() < 1e-12);
    }

    /// The FY extra fires in policy year 1 and never again.
    #[test]
    fn fy_extra_is_year_one_only() {
        let w = sheet();
        let y1 = w
            .monthly_amount(&drivers(1), &InflationFactors::NONE)
            .unwrap();
        let y2 = w
            .monthly_amount(&drivers(2), &InflationFactors::NONE)
            .unwrap();
        assert!((y1 - (50.0 + 5.0) / 12.0).abs() < 1e-12, "year 1 got {y1}");
        assert!((y2 - 50.0 / 12.0).abs() < 1e-12, "year 2 got {y2}");
    }

    /// A rate on the premium actually paid — not levelised, because it rides
    /// the payment rather than the year.
    #[test]
    fn pct_paid_premium_rides_the_payment() {
        let mut d = drivers(1);
        d.premium = 5_000.0;
        let with_premium = sheet().monthly_amount(&d, &InflationFactors::NONE).unwrap();
        let without = sheet()
            .monthly_amount(&drivers(1), &InflationFactors::NONE)
            .unwrap();
        assert!((with_premium - without - 50.0).abs() < 1e-12, "0.01 x 5000");
    }

    /// The three per-event columns multiply the month's own counts. Tested one
    /// at a time so a column reading the wrong count is caught by name.
    #[test]
    fn per_event_columns_multiply_their_own_count() {
        let base = sheet()
            .monthly_amount(&drivers(2), &InflationFactors::NONE)
            .unwrap();

        let mut d = drivers(2);
        d.surrender_count = 4.0;
        let s = sheet().monthly_amount(&d, &InflationFactors::NONE).unwrap();
        assert!((s - base - 10.0).abs() < 1e-12, "2.5 x 4");

        let mut d = drivers(2);
        d.death_count = 3.0;
        let dd = sheet().monthly_amount(&d, &InflationFactors::NONE).unwrap();
        assert!((dd - base - 6.0).abs() < 1e-12, "2.0 x 3");

        let mut d = drivers(2);
        d.maturity_count = 2.0;
        let m = sheet().monthly_amount(&d, &InflationFactors::NONE).unwrap();
        assert!(
            (m - base - 3.0).abs() < 1e-12,
            "1.5 x 2 — the column the row model had no basis for"
        );
    }

    /// Two anchors, and a column takes the one it names. This is the whole
    /// reason `InflationFactors` has two fields.
    #[test]
    fn a_column_inflates_on_the_clock_it_names() {
        let w = sheet();
        let f = InflationFactors {
            calendar: 2.0,
            issue: 3.0,
        };
        // Year 1: per_policy (calendar, inflates) + fy_extra (issue, does NOT).
        let got = w.monthly_amount(&drivers(1), &f).unwrap();
        let want = (50.0 * 2.0) / 12.0 + 5.0 / 12.0;
        assert!((got - want).abs() < 1e-12, "got {got}, want {want}");
    }

    /// A rate does not inflate, and saying it does is refused rather than
    /// quietly ignored.
    #[test]
    fn an_inflating_rate_column_is_refused() {
        let mut w = sheet();
        w.columns.pct_paid_premium.inflate = true;
        let problems = w.validate().expect_err("must refuse");
        assert!(problems.iter().any(|p| p.contains("cannot inflate")));
    }

    /// Inflation runs on the calendar clock only (actuary, 2026-09-29). An
    /// inflating column anchored at issue is refused; a non-inflating one may
    /// still name the anchor, because it changes nothing.
    #[test]
    fn an_inflating_issue_anchored_column_is_refused() {
        let mut w = sheet();
        assert_eq!(w.columns.fy_extra.anchor, InflationAnchor::Issue);
        assert!(
            w.validate().is_ok(),
            "fy_extra names issue but does not inflate"
        );
        w.columns.fy_extra.inflate = true;
        let problems = w.validate().expect_err("must refuse");
        assert!(
            problems
                .iter()
                .any(|p| p.contains("fy_extra inflates from issue")),
            "{problems:?}"
        );
    }

    /// The vintage marker is audit metadata and changes no number. Trending a
    /// figure someone has already updated would double-count the update.
    #[test]
    fn the_stated_vintage_does_not_trend_the_amount() {
        let mut w = sheet();
        let with_label = w
            .monthly_amount(&drivers(2), &InflationFactors::NONE)
            .unwrap();
        w.columns.per_policy.stated = Some("CY(1985)".to_string());
        let ancient = w
            .monthly_amount(&drivers(2), &InflationFactors::NONE)
            .unwrap();
        assert_eq!(
            with_label, ancient,
            "the label records which study it came from; it does not trend it"
        );
    }

    #[test]
    fn rows_must_start_at_one_and_ascend() {
        let mut w = sheet();
        w.durations[0].from = 3;
        assert!(
            w.validate()
                .unwrap_err()
                .iter()
                .any(|p| p.contains("must start at 1"))
        );

        let mut w = sheet();
        w.durations[2].from = 5; // now behind row 1's `from = 11`
        assert!(
            w.validate()
                .unwrap_err()
                .iter()
                .any(|p| p.contains("must ascend"))
        );
    }

    #[test]
    fn a_category_with_no_rows_is_refused() {
        let w = ExpenseCategory {
            name: "empty".into(),
            ..Default::default()
        };
        assert!(
            w.validate()
                .unwrap_err()
                .iter()
                .any(|p| p.contains("no duration rows"))
        );
    }

    /// An unknown column is a typo, and a typo that parses is a silently wrong
    /// assumption.
    #[test]
    fn an_unknown_column_fails_to_parse() {
        let toml = r#"
name = "typo"
[[durations]]
from = 1
per_polcy = 50.0
"#;
        assert!(toml::from_str::<ExpenseCategory>(toml).is_err());
    }
}

/// Wiring: a bundle's `[expenses]` categories reach the cycle and produce one
/// amount per category.
#[cfg(test)]
mod wiring_tests {
    use crate::assumption_bundle::AssumptionBundle;

    const BUNDLE: &str = r#"
bundle_id       = "ws_test"
effective_start = "2025-01-01"

[discount]
rate = 0.045

[inflation]
mode = "Flat"
rate = 0.0

[mortality]
table = "2024_cso"

[[expenses.categories]]
name       = "acquisition"
deferrable = true
[[expenses.categories.durations]]
from       = 1
per_policy = 120.0

[[expenses.categories]]
name       = "maintenance"
deferrable = false
[[expenses.categories.durations]]
from       = 1
per_policy = 60.0

[[expenses.categories]]
name       = "attributable_overhead"
deferrable = false
[[expenses.categories.durations]]
from       = 1
per_policy = 12.0
"#;

    /// Three categories is the point — the row model's `deferrable` boolean can
    /// only ever produce two.
    #[test]
    fn a_bundle_carries_three_categories() {
        let b = AssumptionBundle::from_toml(BUNDLE).expect("bundle parses");
        let names: Vec<&str> = b
            .expenses
            .categories
            .iter()
            .map(|w| w.name.as_ref())
            .collect();
        assert_eq!(
            names,
            vec!["acquisition", "maintenance", "attributable_overhead"]
        );
        for w in &b.expenses.categories {
            w.validate().expect("each category is valid");
        }
    }

    /// Categories are carried directly on the bundle's `expenses` section.
    #[test]
    fn categories_parse_on_bundle() {
        let b = AssumptionBundle::from_toml(BUNDLE).unwrap();
        assert_eq!(b.expenses.categories.len(), 3);
    }

    /// The end-to-end case, through the real cycle. The original expense work
    /// found a timing bug here that no unit test could have caught — the steps
    /// advance `policy_month`, so reading it afterwards dated every expense a
    /// month late.
    #[test]
    fn three_categories_reach_the_projection_and_split_for_gaap() {
        use crate::assumptions::resolved::ResolvedExpenses;
        use crate::engine::FlexibleProductEngine;
        use crate::engine_assumptions::FlexibleAssumptions;
        use crate::expenses::cycle_tests_support::mortality;
        use crate::product::UniversalLifeProduct;

        let bundle = AssumptionBundle::from_toml(BUNDLE).unwrap();
        let resolved = ResolvedExpenses::new(
            "ws".into(),
            bundle.inflation.clone(),
            bundle.expenses.categories.clone(),
        );

        let product = UniversalLifeProduct::new("UL_WS", 35, 500_000.0, 5_000.0);
        let m = mortality();
        let assumptions = FlexibleAssumptions::new(&m, 0.04)
            .with_max_months(24)
            .with_expenses(&resolved);

        let projection = FlexibleProductEngine::new()
            .project_ul(&product, &assumptions, 5_000.0)
            .unwrap();

        let first = &projection.periods[0];

        // Three categories by name — what a boolean could never produce.
        assert_eq!(
            first.expenses_by_category.len(),
            3,
            "one entry per category"
        );
        for name in ["acquisition", "maintenance", "attributable_overhead"] {
            assert!(
                first.expenses_by_category.contains_key(name),
                "category '{name}' missing: {:?}",
                first.expenses_by_category
            );
        }

        // Each category takes its own column value. Asserted as ratios because
        // every category is scaled by the same `inforce`, which is fractionally
        // below one after the month's decrements — the ratios are exact where
        // the absolute amounts carry the survivorship.
        let got = |n: &str| first.expenses_by_category[n];
        assert!(
            (got("acquisition") / got("maintenance") - 2.0).abs() < 1e-12,
            "120 vs 60"
        );
        assert!(
            (got("acquisition") / got("attributable_overhead") - 10.0).abs() < 1e-12,
            "120 vs 12"
        );
        // And the level is right for one life: 120/yr levelised, times a
        // survivorship just under one.
        assert!(
            (got("acquisition") - 120.0 / 12.0).abs() < 0.01,
            "got {}",
            got("acquisition")
        );

        // The GAAP split is summed from the categories, because BlockCashFlows
        // and the ledger still need two totals. `deferrable` on the category
        // decides the side — one decision per category, where the row model
        // asked it once per row. Two non-deferrable categories therefore land
        // on one maintenance total, which is the thing a boolean could not
        // say.
        assert!((first.acquisition_expense - got("acquisition")).abs() < 1e-12);
        assert!(
            (first.maintenance_expense - (got("maintenance") + got("attributable_overhead"))).abs()
                < 1e-12,
            "maintenance total is the sum of both non-deferrable categories"
        );

        // And it holds every month, not just the first — the levelised
        // columns do not sawtooth.
        for (i, p) in projection.periods.iter().enumerate().take(12) {
            assert_eq!(p.expenses_by_category.len(), 3, "month {}", i + 1);
        }
    }

    /// A bundle without categories leaves `expenses.categories` empty — the
    /// property that keeps an expense-free bundle byte-identical.
    #[test]
    fn an_expense_free_bundle_still_carries_nothing() {
        let plain = BUNDLE
            .split("[[expenses.categories]]")
            .next()
            .unwrap()
            .to_string();
        let b = AssumptionBundle::from_toml(&plain).unwrap();
        assert!(b.expenses.categories.is_empty());
    }
}

/// Analytical checks for each expense category column.
#[cfg(test)]
mod column_formula_tests {
    use super::*;

    fn drivers(policy_month: u32) -> ExpenseDrivers {
        ExpenseDrivers {
            policy_month,
            policy_year: u16::try_from(policy_month.div_ceil(12)).unwrap(),
            face_amount: 250_000.0,
            account_value: 40_000.0,
            net_amount_at_risk: 210_000.0,
            premium: 5_000.0,
            first_year_premium: 5_000.0,
            target_premium: 4_000.0,
            death_count: 0.004,
            surrender_count: 0.02,
            inforce: 0.9,
            maturity_count: 0.0,
        }
    }

    fn via_category(mut row: DurationRow, d: &ExpenseDrivers) -> f64 {
        row.from = 1;
        ExpenseCategory {
            name: "x".into(),
            account: None,
            deferrable: false,
            columns: ColumnSpecs::default(),
            durations: vec![row],
            adjustments: vec![],
        }
        .monthly_amount(d, &InflationFactors::NONE)
        .unwrap()
    }

    #[test]
    fn per_policy_levelises_by_inforce() {
        let d = drivers(13);
        let got = via_category(
            DurationRow {
                per_policy: 65.0,
                ..Default::default()
            },
            &d,
        );
        assert!((got - 65.0 * 0.9 / 12.0).abs() < 1e-12);
    }

    #[test]
    fn at_issue_fires_once_at_month_one() {
        let issue = drivers(1);
        let got = via_category(
            DurationRow {
                at_issue: 250.0,
                ..Default::default()
            },
            &issue,
        );
        assert!((got - 250.0 * 0.9).abs() < 1e-12);

        // And never again — the property `fy_extra` does NOT have.
        let later = drivers(2);
        assert_eq!(
            via_category(
                DurationRow {
                    at_issue: 250.0,
                    ..Default::default()
                },
                &later
            ),
            0.0
        );
    }

    /// The distinction that made `at_issue` necessary: same year-one money,
    /// different month-one money.
    #[test]
    fn at_issue_is_not_fy_extra() {
        let issue = drivers(1);
        let one_time = via_category(
            DurationRow {
                at_issue: 325.0,
                ..Default::default()
            },
            &issue,
        );
        let levelised = via_category(
            DurationRow {
                fy_extra: 325.0,
                ..Default::default()
            },
            &issue,
        );
        assert!(
            (one_time - levelised * 12.0).abs() < 1e-9,
            "at_issue is the full amount where fy_extra is a twelfth: {one_time} vs {levelised}"
        );
    }

    #[test]
    fn per_thousand_scales_by_face_and_inforce() {
        let d = drivers(13);
        let got = via_category(
            DurationRow {
                per_thousand: 0.50,
                ..Default::default()
            },
            &d,
        );
        assert!((got - 0.50 * 250.0 * 0.9 / 12.0).abs() < 1e-12);
    }

    /// Pool-level exposures must NOT be multiplied by inforce a second time.
    #[test]
    fn pct_account_value_does_not_double_count_inforce() {
        let d = drivers(13);
        let got = via_category(
            DurationRow {
                pct_account_value: 0.0008,
                ..Default::default()
            },
            &d,
        );
        assert!(
            (got - 0.0008 / 12.0 * 40_000.0).abs() < 1e-12,
            "account value arrives pool-level already"
        );
    }

    #[test]
    fn pct_nar_levelises_on_pool_nar() {
        let d = drivers(13);
        let got = via_category(
            DurationRow {
                pct_nar: 0.0002,
                ..Default::default()
            },
            &d,
        );
        assert!((got - 0.0002 / 12.0 * 210_000.0).abs() < 1e-12);
    }

    #[test]
    fn pct_first_year_premium_fires_at_issue() {
        let issue = drivers(1);
        let got = via_category(
            DurationRow {
                pct_first_year_premium: 0.015,
                ..Default::default()
            },
            &issue,
        );
        assert!((got - 0.015 * 5_000.0).abs() < 1e-12);
    }

    #[test]
    fn pct_paid_premium_applies_to_monthly_premium() {
        let d = drivers(13);
        let got = via_category(
            DurationRow {
                pct_paid_premium: 0.02,
                ..Default::default()
            },
            &d,
        );
        assert!((got - 0.02 * 5_000.0).abs() < 1e-12);
    }

    #[test]
    fn per_death_and_per_surrender_scale_by_event_counts() {
        let d = drivers(13);
        let got_d = via_category(
            DurationRow {
                per_death: 450.0,
                ..Default::default()
            },
            &d,
        );
        assert!((got_d - 450.0 * 0.004).abs() < 1e-12);

        let got_s = via_category(
            DurationRow {
                per_surrender: 75.0,
                ..Default::default()
            },
            &d,
        );
        assert!((got_s - 75.0 * 0.02).abs() < 1e-12);
    }
}

/// Per-category margin tests.
#[cfg(test)]
mod margin_tests {
    use super::*;
    use crate::valuation_assumptions::AdjustmentTypeConfig;

    fn margin(value: f64) -> crate::assumption_bundle::ExpenseAdjustmentConfig {
        crate::assumption_bundle::ExpenseAdjustmentConfig {
            name: "VM-20 §9 Expense Margin".into(),
            adj_type: AdjustmentTypeConfig::OverallFactor,
            value: Some(value),
            applies_to: crate::assumption_bundle::ExpenseAdjustmentScope::All,
            rationale: String::new(),
        }
    }

    fn drivers() -> ExpenseDrivers {
        ExpenseDrivers {
            policy_month: 13,
            policy_year: 2,
            inforce: 0.9,
            ..Default::default()
        }
    }

    fn category(
        adjustments: Vec<crate::assumption_bundle::ExpenseAdjustmentConfig>,
    ) -> ExpenseCategory {
        ExpenseCategory {
            name: "maintenance".into(),
            account: None,
            deferrable: false,
            columns: ColumnSpecs::default(),
            durations: vec![DurationRow {
                from: 1,
                per_policy: 65.0,
                ..Default::default()
            }],
            adjustments,
        }
    }

    #[test]
    fn a_margin_changes_the_amount() {
        let d = drivers();
        let plain = category(vec![])
            .monthly_amount(&d, &InflationFactors::NONE)
            .unwrap();
        let uplifted = category(vec![margin(1.05)])
            .monthly_amount(&d, &InflationFactors::NONE)
            .unwrap();
        assert!(
            (uplifted / plain - 1.05).abs() < 1e-12,
            "margin must multiply: {plain} -> {uplifted}"
        );
    }

    #[test]
    fn a_rate_shaped_adjustment_is_refused() {
        let bad = crate::assumption_bundle::ExpenseAdjustmentConfig {
            name: "wrong shape".into(),
            adj_type: AdjustmentTypeConfig::AdditiveConstant,
            value: Some(0.001),
            applies_to: crate::assumption_bundle::ExpenseAdjustmentScope::All,
            rationale: String::new(),
        };
        assert!(
            category(vec![bad])
                .monthly_amount(&drivers(), &InflationFactors::NONE)
                .is_err()
        );
    }

    #[test]
    fn a_scoped_adjustment_on_a_category_is_refused() {
        let scoped = crate::assumption_bundle::ExpenseAdjustmentConfig {
            name: "VM-20 §9.E Acquisition Expense Margin".into(),
            adj_type: AdjustmentTypeConfig::OverallFactor,
            value: Some(1.10),
            applies_to: crate::assumption_bundle::ExpenseAdjustmentScope::Acquisition,
            rationale: String::new(),
        };
        let err = category(vec![scoped])
            .monthly_amount(&drivers(), &InflationFactors::NONE)
            .unwrap_err();
        assert!(format!("{err}").contains("applies_to"), "got {err}");
    }
}
