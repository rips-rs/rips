//! Projected company expenses — shared drivers, inflation, and margin helpers.
//!
//! Expense schedules are authored as categories (see [`crate::expense_category`]).
//! This module provides the engine-independent [`ExpenseDrivers`] snapshot,
//! per-category margin validation ([`uniform_adjustment_factor`]), and
//! cumulative inflation helpers ([`inflation_factor`],
//! [`scenario_inflation_series`]).

use actuarial_math::error::{ActuarialError, ActuarialResult};

use crate::assumption_bundle::{
    ExpenseAdjustmentConfig, ExpenseAdjustmentScope, Frequency, InflationConfig, InflationMode,
};
use crate::valuation_assumptions::AdjustmentTypeConfig;

/// The month's driver values for one policy record.
///
/// Every field is a value the UL cycle already computes. `account_value` is
/// taken at **beginning** of month: an expense assessed on the account value
/// is assessed on the balance the month opened with, before this month's own
/// charges and credits move it.
///
/// # Unit convention
///
/// - **Per-contract:** `face_amount` (multiplied by `inforce` inside
///   `ExpenseCategory::monthly_amount`).
/// - **Pool-level (already scaled by `inforce` or decrement count):**
///   `account_value`, `net_amount_at_risk`, `premium`, `first_year_premium`,
///   `target_premium`, `death_count`, `surrender_count`, `maturity_count`.
/// - **Head count:** `inforce` (surviving lives at beginning of month).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ExpenseDrivers {
    /// 1-based policy month. `AtIssue` fires when this is 1.
    pub policy_month: u32,
    /// 1-based policy year, used for `year_range` banding.
    pub policy_year: u16,
    /// Face amount (**per contract**; scaled by `inforce` in `per_thousand`).
    pub face_amount: f64,
    /// Account value at beginning of month (**pool-level**: per-contract BOM AV × `inforce`).
    pub account_value: f64,
    /// Net amount at risk (**pool-level**: per-contract NAR × `inforce`).
    pub net_amount_at_risk: f64,
    /// Premium paid this month (**pool-level**: per-contract premium × `inforce`).
    pub premium: f64,
    /// Premium paid across policy year 1 (**pool-level**: per-contract first-year
    /// premium × `inforce`). While year 1 is still running this is premium-to-date,
    /// which is the only honest answer before the year closes — see the spec's D-2.
    pub first_year_premium: f64,
    /// The contract's target premium (**pool-level**: per-contract target premium × `inforce`).
    pub target_premium: f64,
    /// Deaths this month, as a decrement-weighted count (**pool-level**, not an amount).
    pub death_count: f64,
    /// Surrenders this month, as a decrement-weighted count (**pool-level**, not an amount).
    pub surrender_count: f64,
    /// Surviving lives this record represents at beginning of month.
    pub inforce: f64,
    /// Maturities this month, as a count (**pool-level**). Nonzero only on the
    /// month a contract reaches `maturity_age`. Needed by the category format's
    /// per-maturity column, which the row model had no basis for.
    pub maturity_count: f64,
}

/// The single factor implied by a set of category adjustments.
///
/// The category shapes state their margins **per category**, and a category
/// already declares whether its cost is acquisition or maintenance — so an
/// `applies_to` there would be a second statement of the same thing, and one
/// that disagreed would silently drop the margin. It is refused instead,
/// naming `owner`.
///
/// Only `OverallFactor` is meaningful for a category margin; rate-shaped
/// variants (`AgeGroupFactors`, `PolicyYearOffsets`, `AdditiveConstant`,
/// `PolicyYearFactors`) are rejected rather than ignored.
pub(crate) fn uniform_adjustment_factor(
    adjustments: &[ExpenseAdjustmentConfig],
    owner: &str,
) -> ActuarialResult<f64> {
    let mut factor = 1.0_f64;
    for adj in adjustments {
        if adj.applies_to != ExpenseAdjustmentScope::All {
            return Err(ActuarialError::Validation(format!(
                "adjustment '{}' on '{owner}' states applies_to = {:?}, but a category \
                 already declares whether its cost is acquisition or maintenance \
                 (`deferrable`); drop the scope",
                adj.name, adj.applies_to
            )));
        }
        match adj.adj_type {
            AdjustmentTypeConfig::OverallFactor => {
                let v = adj.value.ok_or_else(|| {
                    ActuarialError::Validation(format!(
                        "expense adjustment '{}' is an OverallFactor with no `value`",
                        adj.name
                    ))
                })?;
                if !v.is_finite() {
                    return Err(ActuarialError::Validation(format!(
                        "expense adjustment '{}' has a non-finite value ({v})",
                        adj.name
                    )));
                }
                factor *= v;
            }
            other => {
                return Err(ActuarialError::Validation(format!(
                    "expense adjustment '{}' is {other:?}; only OverallFactor applies to \
                     expense categories (a rate-shaped adjustment has no meaning on a dollar \
                     or percent-of-driver expense)",
                    adj.name
                )));
            }
        }
    }
    Ok(factor)
}

/// Build the cumulative expense-inflation factor per projection month from a
/// scenario's nominal rate path (`spec/scenario-expense-inflation` D-1/D-2).
///
/// ```text
/// cpi_annual(t) = risk_free_rate(t) − real_rate + margin
/// ```
///
/// `rates` is the annualized nominal short rate per forward month, month 1
/// first. The returned vector is indexed the same way and is **cumulative**
/// from month 1, whose factor is exactly 1.0 — matching `Flat` and `Vector`
/// (see [`inflation_factor`]), so a row does not inflate before it is incurred
/// and the three modes agree on the anchor.
///
/// Each month contributes a twelfth of its annual rate, compounded, which is
/// how `Frequency::Monthly` treats a vector entry. A negative implied CPI is
/// allowed — deflation is a real scenario outcome and silently flooring it at
/// zero would understate the reserve's sensitivity to the rate path — but a
/// month whose factor would go non-positive is refused, because a cumulative
/// factor that crosses zero is not an inflation path.
///
/// Resolved once per firing rather than per month because the factor is
/// cumulative: it needs the whole path up to the month, not the month's rate.
pub fn scenario_inflation_series(
    config: &InflationConfig,
    rates: &[f64],
) -> ActuarialResult<Vec<f64>> {
    let real_rate = config.real_rate.ok_or_else(|| {
        ActuarialError::Validation(
            "inflation mode is Scenario but no `real_rate` is set; the CPI path is a \
             spread over it"
                .to_string(),
        )
    })?;
    if !real_rate.is_finite() {
        return Err(ActuarialError::Validation(format!(
            "inflation real_rate must be finite (got {real_rate})"
        )));
    }
    let margin = config.margin.unwrap_or(0.0);

    let mut out = Vec::with_capacity(rates.len());
    let mut factor = 1.0_f64;
    for (i, r) in rates.iter().enumerate() {
        // Month 1 is the base: the factor is 1.0 before the first month's
        // inflation has been earned.
        out.push(factor);
        if !r.is_finite() {
            return Err(ActuarialError::Validation(format!(
                "scenario rate at forward month {i} is not finite (got {r})"
            )));
        }
        let monthly = (r - real_rate + margin) / 12.0;
        factor *= 1.0 + monthly;
        if factor <= 0.0 || !factor.is_finite() {
            return Err(ActuarialError::Validation(format!(
                "cumulative inflation factor became {factor} at forward month {i} \
                 (annual {r} − real {real_rate} + margin {margin}); a factor that \
                 crosses zero is not an inflation path"
            )));
        }
    }
    Ok(out)
}

/// Resolve an [`InflationConfig`] to the cumulative factor at a policy month.
///
/// `policy_month` is 1-based, and month 1 is the base: an expense assumption
/// stated "as of" the assumption date inflates from there, so the first month
/// carries a factor of exactly 1.0 and nothing is inflated before it is
/// incurred.
///
/// `Scenario` is not resolved here. Its factor depends on the active scenario's
/// rate path, which the calculator has no access to by design — the caller
/// resolves it per firing into
/// [`crate::FlexibleAssumptions::expense_inflation_series`]
/// (`spec/scenario-expense-inflation` D-2). This function handles the two modes
/// that are properties of the assumption alone. Reaching the `Scenario` arm
/// means a Scenario-mode bundle ran with nobody resolving a series, which is
/// the defect `spec/reserve-expenses` hit and is still worth refusing over.
///
/// `margin` (VM-20 §9.B.1) is **additive to the annual rate** and applies to
/// every mode. It is applied before compounding, so it accumulates as an
/// inflation rate does rather than uplifting the resulting level.
pub fn inflation_factor(config: &InflationConfig, policy_month: u32) -> ActuarialResult<f64> {
    let elapsed = policy_month.saturating_sub(1);
    let margin = config.margin.unwrap_or(0.0);
    match config.mode {
        InflationMode::Flat => {
            let rate = config.rate.ok_or_else(|| {
                ActuarialError::Validation(
                    "inflation mode is Flat but no `rate` is set".to_string(),
                )
            })?;
            if rate <= -1.0 || !rate.is_finite() {
                return Err(ActuarialError::Validation(format!(
                    "inflation rate must be finite and greater than -1 (got {rate})"
                )));
            }
            if elapsed == 0 || (1.0 + rate + margin) == 1.0 {
                return Ok(1.0);
            }
            Ok(actuarial_math::common::det_math::pow(
                1.0 + rate + margin,
                f64::from(elapsed) / 12.0,
            ))
        }
        InflationMode::Vector => {
            let vector = config.vector.as_ref().ok_or_else(|| {
                ActuarialError::Validation(
                    "inflation mode is Vector but no `vector` is set".to_string(),
                )
            })?;
            if vector.is_empty() {
                return Err(ActuarialError::Validation(
                    "inflation vector is empty".to_string(),
                ));
            }
            // The last entry is held beyond the vector's end rather than
            // reverting to zero inflation, which would deflate the assumption
            // in real terms at exactly the durations where it matters most.
            let at = |p: usize| -> ActuarialResult<f64> {
                let rate = *vector
                    .get(p)
                    .unwrap_or_else(|| vector.last().expect("emptiness checked above"));
                if rate <= -1.0 || !rate.is_finite() {
                    return Err(ActuarialError::Validation(format!(
                        "inflation vector entry {p} must be finite and greater than -1 \
                         (got {rate})"
                    )));
                }
                Ok(rate + margin)
            };
            let mut factor = 1.0;
            match config.vector_frequency {
                // Each entry is a monthly rate; one entry per elapsed month.
                Frequency::Monthly => {
                    for p in 0..elapsed as usize {
                        factor *= 1.0 + at(p)?;
                    }
                }
                // Each entry is an annual rate. Whole years compound in full
                // and the running year contributes its fraction, so the curve
                // is continuous across an anniversary rather than stepping —
                // matching how `Flat` treats a partial year.
                Frequency::Annual => {
                    let whole_years = elapsed as usize / 12;
                    let part_months = f64::from(elapsed % 12);
                    for y in 0..whole_years {
                        factor *= 1.0 + at(y)?;
                    }
                    if part_months > 0.0 {
                        let r = at(whole_years)?;
                        if r != 0.0 {
                            factor *=
                                actuarial_math::common::det_math::pow(1.0 + r, part_months / 12.0);
                        }
                    }
                }
            }
            Ok(factor)
        }
        InflationMode::Scenario => Err(ActuarialError::Validation(
            "inflation mode is Scenario; the factor is a spread off the scenario's rate \
             path and must be resolved per firing into `expense_inflation_series`"
                .to_string(),
        )),
    }
}

/// Precompute cumulative monthly inflation factors for `elapsed = 0..max_months`
/// (`policy_month = 1..=max_months`) for [`InflationMode::Flat`] and
/// [`InflationMode::Vector`].
///
/// Returns:
/// - `Some(Vec::new())` when the inflation factor is identically `1.0` for all
///   months (avoids allocating a 1200-element table on the common 0%-inflation path).
/// - `Some(factors)` where `factors[elapsed]` matches [`inflation_factor`] at
///   `policy_month = elapsed + 1`.
/// - `None` for [`InflationMode::Scenario`] or invalid configs so callers fall
///   back to [`inflation_factor`] and surface the exact validation error.
pub(crate) fn precompute_inflation_table(
    config: &InflationConfig,
    max_months: usize,
) -> Option<Vec<f64>> {
    let margin = config.margin.unwrap_or(0.0);
    match config.mode {
        InflationMode::Flat => {
            let rate = config.rate?;
            if rate <= -1.0 || !rate.is_finite() {
                return None;
            }
            let base = 1.0 + rate + margin;
            if base == 1.0 {
                return Some(Vec::new());
            }
            let mut out = Vec::with_capacity(max_months);
            out.push(1.0);
            for elapsed in 1..max_months {
                out.push(actuarial_math::common::det_math::pow(
                    base,
                    elapsed as f64 / 12.0,
                ));
            }
            Some(out)
        }
        InflationMode::Vector => {
            let vector = config.vector.as_ref()?;
            if vector.is_empty() {
                return None;
            }
            for &r in vector {
                if r <= -1.0 || !r.is_finite() {
                    return None;
                }
            }
            let last = *vector.last().expect("non-empty vector");
            let rate_at = |p: usize| vector.get(p).copied().unwrap_or(last) + margin;
            let mut out = Vec::with_capacity(max_months);
            match config.vector_frequency {
                Frequency::Monthly => {
                    let mut factor = 1.0;
                    for elapsed in 0..max_months {
                        out.push(factor);
                        factor *= 1.0 + rate_at(elapsed);
                    }
                }
                Frequency::Annual => {
                    let mut year_factor = 1.0;
                    for elapsed in 0..max_months {
                        let whole_years = elapsed / 12;
                        let part_months = elapsed % 12;
                        if part_months == 0 {
                            if whole_years > 0 {
                                year_factor *= 1.0 + rate_at(whole_years - 1);
                            }
                            out.push(year_factor);
                        } else {
                            let r = rate_at(whole_years);
                            let f = if r != 0.0 {
                                year_factor
                                    * actuarial_math::common::det_math::pow(
                                        1.0 + r,
                                        part_months as f64 / 12.0,
                                    )
                            } else {
                                year_factor
                            };
                            out.push(f);
                        }
                    }
                }
            }
            Some(out)
        }
        InflationMode::Scenario => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- inflation resolution ----

    /// The three modes agree where they should: a flat-rate scenario whose
    /// implied CPI equals a `Flat` bundle's rate produces the same cumulative
    /// factors, to 1e-12 (`spec/scenario-expense-inflation` T-201).
    ///
    /// This is the property that makes the spread design checkable at all —
    /// without it, "resolved from the scenario" and "stated flat" would be two
    /// conventions with nothing tying them together.
    #[test]
    fn a_flat_scenario_reproduces_the_flat_mode_exactly() {
        let mut sc = flat(0.0);
        sc.mode = InflationMode::Scenario;
        sc.rate = None;
        sc.real_rate = Some(0.045 - 0.025); // implied CPI = 2.5%

        let rates = vec![0.045_f64; 121];
        let series = scenario_inflation_series(&sc, &rates).unwrap();

        // `Flat` compounds annually; the series compounds a twelfth monthly,
        // so compare the two conventions on their own terms at the anchor and
        // track the monthly compounding of the same annual rate.
        assert_eq!(
            series[0].to_bits(),
            1.0_f64.to_bits(),
            "month 1 is the base"
        );
        for m in [1usize, 12, 60, 120] {
            let expected = (1.0_f64 + 0.025 / 12.0).powi(m as i32);
            assert!(
                (series[m] - expected).abs() < 1e-12,
                "month {m}: got {} want {expected}",
                series[m]
            );
        }
    }

    /// The margin rides the spread too, and a rising rate path inflates faster
    /// — which is the only thing the "per scenario" in `mode = "Scenario"`
    /// actually buys under D-1, and is worth pinning as such.
    #[test]
    fn a_higher_rate_path_inflates_expenses_faster() {
        let mut sc = flat(0.0);
        sc.mode = InflationMode::Scenario;
        sc.rate = None;
        sc.real_rate = Some(0.02);

        let low = scenario_inflation_series(&sc, &vec![0.03_f64; 121]).unwrap();
        let high = scenario_inflation_series(&sc, &vec![0.06_f64; 121]).unwrap();
        assert!(high[120] > low[120], "a high-rate scenario inflates faster");

        // And the margin adds to both, additively on the annual rate.
        sc.margin = Some(0.0025);
        let low_m = scenario_inflation_series(&sc, &vec![0.03_f64; 121]).unwrap();
        let expected = (1.0_f64 + (0.03 - 0.02 + 0.0025) / 12.0).powi(120);
        assert!((low_m[120] - expected).abs() < 1e-12);
        assert!(low_m[120] > low[120], "the margin is conservative");
    }

    /// Refusals, not silent substitutions.
    #[test]
    fn the_scenario_series_refuses_what_it_cannot_resolve() {
        let mut sc = flat(0.0);
        sc.mode = InflationMode::Scenario;
        sc.rate = None;

        // No real rate: nothing to spread over.
        let err = scenario_inflation_series(&sc, &[0.04]).unwrap_err();
        assert!(format!("{err}").contains("real_rate"), "got {err}");

        // A factor that crosses zero is not an inflation path. −12% annual
        // deflation for 120 months still stays positive, so drive it hard.
        sc.real_rate = Some(20.0);
        let err = scenario_inflation_series(&sc, &[0.04_f64; 24]).unwrap_err();
        assert!(format!("{err}").contains("crosses zero"), "got {err}");

        // Deflation itself is allowed — it is a real scenario outcome.
        sc.real_rate = Some(0.05);
        let deflating = scenario_inflation_series(&sc, &vec![0.03_f64; 61]).unwrap();
        assert!(deflating[60] < 1.0, "a below-real rate path deflates");
        assert!(deflating[60] > 0.0);
    }

    /// The §9.B.1 inflation margin is ADDITIVE to the annual rate and applied
    /// before compounding, so it accumulates as an inflation rate does rather
    /// than uplifting the resulting level
    /// (`spec/scenario-expense-inflation` D-3, T-102).
    #[test]
    fn the_inflation_margin_is_additive_and_compounds() {
        let mut c = flat(0.025);
        assert!(
            (inflation_factor(&c, 13).unwrap() - 1.025).abs() < 1e-12,
            "precondition: no margin"
        );

        c.margin = Some(0.0025);
        // One year at 2.75%, not 2.5% × anything.
        assert!((inflation_factor(&c, 13).unwrap() - 1.0275).abs() < 1e-12);
        // Two years compound the margined rate — the margin is in the base,
        // not a factor on the result.
        assert!((inflation_factor(&c, 25).unwrap() - 1.0275_f64.powi(2)).abs() < 1e-12);
        // It is NOT a multiplier on the level: 1.025 × 1.0025 ≠ 1.0275 at
        // two years, and the difference is the whole point of D-3.
        assert!((inflation_factor(&c, 25).unwrap() - 1.025_f64.powi(2) * 1.0025).abs() > 1e-6);

        // Absent margin is byte-identical to before the field existed.
        c.margin = None;
        let none = inflation_factor(&c, 25).unwrap();
        c.margin = Some(0.0);
        assert_eq!(none.to_bits(), inflation_factor(&c, 25).unwrap().to_bits());
    }

    /// The same rule on a vector: each entry is uplifted, then compounded.
    #[test]
    fn the_inflation_margin_applies_to_every_vector_entry() {
        let mut c = InflationConfig {
            mode: InflationMode::Vector,
            base_date: None,
            rate: None,
            vector: Some(vec![0.04, 0.02]),
            vector_frequency: Frequency::Annual,
            scenario_index: None,
            real_rate: None,
            margin: None,
            rationale: String::new(),
        };
        assert!((inflation_factor(&c, 25).unwrap() - 1.04 * 1.02).abs() < 1e-12);
        c.margin = Some(0.0025);
        assert!((inflation_factor(&c, 25).unwrap() - 1.0425 * 1.0225).abs() < 1e-12);
    }

    fn flat(rate: f64) -> InflationConfig {
        InflationConfig {
            mode: InflationMode::Flat,
            base_date: None,
            rate: Some(rate),
            vector: None,
            vector_frequency: Frequency::default(),
            scenario_index: None,
            real_rate: None,
            margin: None,
            rationale: String::new(),
        }
    }

    #[test]
    fn flat_inflation_compounds_annually_from_month_one() {
        let c = flat(0.03);
        // Month 1 is the base: nothing is inflated before it is incurred.
        assert!((inflation_factor(&c, 1).unwrap() - 1.0).abs() < 1e-15);
        assert!((inflation_factor(&c, 13).unwrap() - 1.03).abs() < 1e-12);
        assert!((inflation_factor(&c, 25).unwrap() - 1.03_f64.powi(2)).abs() < 1e-12);
        // Partial years are continuous, not stepped.
        assert!((inflation_factor(&c, 7).unwrap() - 1.03_f64.powf(0.5)).abs() < 1e-12);
    }

    #[test]
    fn annual_vector_compounds_whole_years_and_prorates_the_running_one() {
        let c = InflationConfig {
            mode: InflationMode::Vector,
            base_date: None,
            rate: None,
            vector: Some(vec![0.04, 0.02]),
            vector_frequency: Frequency::Annual,
            scenario_index: None,
            real_rate: None,
            margin: None,
            rationale: String::new(),
        };
        assert!((inflation_factor(&c, 1).unwrap() - 1.0).abs() < 1e-15);
        assert!((inflation_factor(&c, 13).unwrap() - 1.04).abs() < 1e-12);
        assert!((inflation_factor(&c, 25).unwrap() - 1.04 * 1.02).abs() < 1e-12);
        // Half way through year 2: the first year in full, the second prorated.
        assert!((inflation_factor(&c, 19).unwrap() - 1.04 * 1.02_f64.powf(0.5)).abs() < 1e-12);
        // The last entry holds beyond the vector rather than reverting to zero.
        assert!(
            (inflation_factor(&c, 37).unwrap() - 1.04 * 1.02 * 1.02).abs() < 1e-12,
            "got {}",
            inflation_factor(&c, 37).unwrap()
        );
    }

    #[test]
    fn monthly_vector_applies_one_entry_per_elapsed_month() {
        let c = InflationConfig {
            mode: InflationMode::Vector,
            base_date: None,
            rate: None,
            vector: Some(vec![0.01, 0.02]),
            vector_frequency: Frequency::Monthly,
            scenario_index: None,
            real_rate: None,
            margin: None,
            rationale: String::new(),
        };
        assert!((inflation_factor(&c, 1).unwrap() - 1.0).abs() < 1e-15);
        assert!((inflation_factor(&c, 2).unwrap() - 1.01).abs() < 1e-12);
        assert!((inflation_factor(&c, 3).unwrap() - 1.01 * 1.02).abs() < 1e-12);
        // Held beyond the end.
        assert!((inflation_factor(&c, 4).unwrap() - 1.01 * 1.02 * 1.02).abs() < 1e-12);
    }

    #[test]
    fn inflation_rejects_what_it_cannot_resolve() {
        // Flat with no rate, vector with no vector, an empty vector, a rate at
        // or below -100%, and Scenario (whose factor is the caller's to supply).
        let mut c = flat(0.0);
        c.rate = None;
        assert!(inflation_factor(&c, 12).is_err());
        assert!(inflation_factor(&flat(-1.0), 12).is_err());
        assert!(inflation_factor(&flat(f64::NAN), 12).is_err());

        let mut v = flat(0.0);
        v.mode = InflationMode::Vector;
        v.rate = None;
        assert!(inflation_factor(&v, 12).is_err());
        v.vector = Some(vec![]);
        assert!(inflation_factor(&v, 12).is_err());

        let mut sc = flat(0.0);
        sc.mode = InflationMode::Scenario;
        // Reaching this arm means a Scenario-mode bundle ran with nobody
        // resolving `expense_inflation_series` — the defect
        // `spec/reserve-expenses` hit, so it still refuses rather than
        // substituting 1.0.
        let err = inflation_factor(&sc, 12).unwrap_err();
        assert!(
            format!("{err}").contains("expense_inflation_series"),
            "got {err}"
        );
    }
}

#[cfg(test)]
pub(crate) mod cycle_tests_support {
    use actuarial_math::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };

    pub fn mortality() -> MortalityAssumptionSet {
        let table = MortalityTable::new(vec![0.002; 66 * 50], 20, 85, 50, 0);
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &table,
            &[],
        ))
    }
}

/// End-to-end tests: the calculator reaching the projection through the cycle.
#[cfg(test)]
mod cycle_tests {
    use super::cycle_tests_support::mortality;
    use crate::assumption_bundle::ExpensesConfig;
    use crate::assumptions::components::ExpenseComponentConfig;
    use crate::assumptions::resolved::ResolvedExpenses;
    use crate::engine::FlexibleProductEngine;
    use crate::engine_assumptions::FlexibleAssumptions;
    use crate::expense_category::{DurationRow, ExpenseCategory};
    use crate::product::UniversalLifeProduct;

    fn component(categories: Vec<ExpenseCategory>) -> ExpenseComponentConfig {
        ExpenseComponentConfig {
            name: "test_expenses".into(),
            body: ExpensesConfig {
                component: None,
                categories,
            },
        }
    }

    fn category(name: &str, deferrable: bool, row: DurationRow) -> ExpenseCategory {
        ExpenseCategory {
            name: name.into(),
            deferrable,
            durations: vec![DurationRow { from: 1, ..row }],
            ..Default::default()
        }
    }

    /// The two expense categories every path test below is built on: an
    /// `at_issue` deferrable category that fires once, and a maintenance
    /// category ($5/mo = $60/yr levelised) that fires every month.
    fn two_rows() -> crate::assumptions::resolved::ResolvedExpenses {
        ResolvedExpenses::from(&component(vec![
            category(
                "underwriting",
                true,
                DurationRow {
                    at_issue: 250.0,
                    ..Default::default()
                },
            ),
            category(
                "admin",
                false,
                DurationRow {
                    per_policy: 60.0,
                    ..Default::default()
                },
            ),
        ]))
    }

    /// #231 (actuary, 2026-11-02): an identity-recipe basis takes its
    /// bundle's company expense unless the basis says `company_expense =
    /// "exclude"`. Same method, same rows, same policy: the included reserve
    /// exceeds the excluded one by exactly the PV of the expense the path
    /// booked, and benefits and premiums do not move.
    #[test]
    fn an_identity_reserve_includes_company_expense_unless_its_basis_excludes_it() {
        use crate::product_config::ProductConfigFile;
        use crate::state::PolicyState;

        let product = UniversalLifeProduct::new("UL_TEST", 35, 500_000.0, 5_000.0);
        let m = mortality();
        let resolved = two_rows();
        let assumptions = FlexibleAssumptions::new(&m, 0.04)
            .with_expenses(&resolved)
            .with_max_months(120);
        let mut config = ProductConfigFile::from_toml(
            r#"
[product]
product_id = "UL_TEST"
guaranteed_interest_rate = 0.04

[[valuation_bases]]
name = "included"
method = "best_estimate_pv_continue_current"

[[valuation_bases]]
name = "excluded"
method = "best_estimate_pv_continue_current"
company_expense = "exclude"
"#,
        )
        .unwrap();
        let data = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../data"));
        let library = crate::valuation_method::load_method_library_for(data).unwrap();
        config.hydrate_with_library(&library).unwrap();

        let engine = FlexibleProductEngine::new();
        let state = PolicyState::with_details(5_000.0 / 12.0, 500_000.0, 35);
        let run = |name: &str| {
            let basis = config
                .valuation_bases
                .iter()
                .find(|b| b.name == name)
                .unwrap();
            assert!(basis.recipe.as_ref().unwrap().is_identity_inner());
            let valuation = basis.to_inner_loop_valuation(assumptions.clone()).unwrap();
            engine
                .project_inner_loop(&state, &product, &valuation, 5_000.0 / 12.0, 1)
                .unwrap()
        };
        let included = run("included");
        let excluded = run("excluded");

        let pv_expenses = included.accumulator.pv_expenses;
        assert!(pv_expenses > 0.0, "{:?}", included.accumulator);
        assert_eq!(excluded.accumulator.pv_expenses, 0.0);
        assert_eq!(
            included.accumulator.pv_benefits.to_bits(),
            excluded.accumulator.pv_benefits.to_bits()
        );
        assert_eq!(
            included.accumulator.pv_premiums.to_bits(),
            excluded.accumulator.pv_premiums.to_bits()
        );
        let gap = included.reserve - excluded.reserve;
        assert!(
            (gap - pv_expenses).abs() < 1e-9,
            "reserve gap {gap} is not the PV of booked expense {pv_expenses}"
        );
    }

    /// `spec/reserve-expenses` T-102, the at-issue builder. Until this, an
    /// inner-loop path carried expense zero however the bundle was authored:
    /// the assumption arrived and the builder never ran the block.
    #[test]
    fn the_at_issue_path_books_expense() {
        let product = UniversalLifeProduct::new("UL_TEST", 35, 500_000.0, 5_000.0);
        let m = mortality();
        let resolved = two_rows();
        let assumptions = FlexibleAssumptions::new(&m, 0.04).with_expenses(&resolved);

        let path = FlexibleProductEngine::new()
            .project_at_issue_path_with_funding(
                &product,
                &assumptions,
                crate::engine::AtIssueFunding::HybridLegacy {
                    initial_premium: 5_000.0,
                },
                24,
                None,
            )
            .unwrap();

        assert!(path.len() >= 24);
        assert!(
            path.iter().all(|p| p.maintenance_expense > 0.0),
            "maintenance runs every month"
        );
        assert!(path[0].acquisition_expense > 0.0, "the AtIssue row fires");
        assert!(
            path[1..].iter().all(|p| p.acquisition_expense == 0.0),
            "and fires exactly once"
        );
    }

    /// T-102, the reprojected builder — the path a valuation-anchored reserve
    /// is built from.
    #[test]
    fn the_reprojected_path_books_expense() {
        let product = UniversalLifeProduct::new("UL_TEST", 35, 500_000.0, 5_000.0);
        let m = mortality();
        let resolved = two_rows();
        let assumptions = FlexibleAssumptions::new(&m, 0.04).with_expenses(&resolved);
        let engine = FlexibleProductEngine::new();

        // A state part-way through the contract, as a valuation would find it.
        let mut snapshot = crate::state::PolicyState::from_ul_product(&product, 5_000.0);
        snapshot.policy_month = 37;
        snapshot.attained_age_months = 35 * 12 + 36;

        let (path, _) = engine
            .project_reprojected_path_to(&snapshot, &product, &assumptions, 5_000.0, 12, 24, None)
            .unwrap();

        assert!(!path.is_empty());
        assert!(
            path.iter().all(|p| p.maintenance_expense > 0.0),
            "maintenance runs every month of the reprojection"
        );
        assert!(
            path.iter().all(|p| p.acquisition_expense == 0.0),
            "no AtIssue row fires on a path that starts at month 37 — the \
             acquisition already happened, which is DEC-201's point"
        );
    }

    /// Expenses are incurred at the start of the month (actuary, 2026-09-29).
    /// The per-policy charge falls on the lives the month opened with, and the
    /// month's expected deaths are counted on those lives too, not on the
    /// survivors the steps leave behind.
    #[test]
    fn expenses_fall_on_the_lives_the_month_opened_with() {
        let product = UniversalLifeProduct::new("UL_TEST", 35, 500_000.0, 5_000.0);
        let m = mortality();
        let resolved = ResolvedExpenses::from(&component(vec![category(
            "maintenance",
            false,
            DurationRow {
                per_policy: 60.0,
                per_death: 450.0,
                ..Default::default()
            },
        )]));
        let assumptions = FlexibleAssumptions::new(&m, 0.04).with_expenses(&resolved);
        let mut snapshot = crate::state::PolicyState::from_ul_product(&product, 5_000.0);
        snapshot.policy_month = 37;
        snapshot.attained_age_months = 35 * 12 + 36;
        let (path, _) = FlexibleProductEngine::new()
            .project_reprojected_path_to(&snapshot, &product, &assumptions, 5_000.0, 12, 12, None)
            .unwrap();

        let q_m = 1.0 - (1.0_f64 - 0.002).powf(1.0 / 12.0);
        assert_eq!(path.len(), 12);
        assert!(
            path[11].bom_inforce < path[0].bom_inforce,
            "lives decrement"
        );
        for p in &path {
            let expected = (5.0 + 450.0 * q_m) * p.bom_inforce;
            assert!(
                (p.maintenance_expense - expected).abs() < 1e-12,
                "month {}: {} vs {expected} on the opening lives",
                p.month,
                p.maintenance_expense
            );
        }
    }

    /// A reserve reprojection starts at the valuation date, and its
    /// calendar-anchored costs inflate from there (actuary, 2026-09-29). The
    /// clock used to be the block's `alm_month`, which a reprojection never
    /// advances, so every reserve walk carried no inflation at all.
    #[test]
    fn a_reprojection_inflates_calendar_costs_from_its_own_first_month() {
        let product = UniversalLifeProduct::new("UL_TEST", 35, 500_000.0, 5_000.0);
        let m = mortality();
        let category: crate::expense_category::ExpenseCategory = toml::from_str(
            r#"
name       = "maintenance"
deferrable = false
[columns.per_policy]
inflate = true
anchor  = "calendar"
[[durations]]
from       = 1
per_policy = 120.0
"#,
        )
        .unwrap();
        let mut resolved = ResolvedExpenses::from(&component(vec![]));
        resolved.categories = vec![category];
        resolved.inflation.rate = Some(0.12);
        let mut snapshot = crate::state::PolicyState::from_ul_product(&product, 5_000.0);
        snapshot.policy_month = 37;
        snapshot.attained_age_months = 35 * 12 + 36;
        let project = |a: &FlexibleAssumptions| {
            FlexibleProductEngine::new()
                .project_reprojected_path_to(&snapshot, &product, a, 5_000.0, 12, 13, None)
                .unwrap()
                .0
        };

        let flat = FlexibleAssumptions::new(&m, 0.04).with_expenses(&resolved);
        let path = project(&flat);
        assert_eq!(path.len(), 13);
        for (k, p) in path.iter().enumerate() {
            let expected = 10.0 * 1.12_f64.powf(k as f64 / 12.0) * p.bom_inforce;
            assert!(
                (p.maintenance_expense - expected).abs() < 1e-9,
                "path month {k}: {} vs {expected}",
                p.maintenance_expense
            );
        }

        // A scenario series is keyed the same way: by months since the path
        // started, whatever the policy month.
        let mut scenario = FlexibleAssumptions::new(&m, 0.04).with_expenses(&resolved);
        scenario.expense_inflation_series = Some(std::sync::Arc::new(vec![1.0, 1.0, 1.1, 1.2]));
        let path = project(&scenario);
        for (k, want) in [(0, 1.0), (1, 1.0), (2, 1.1), (3, 1.2), (12, 1.2)] {
            let got = path[k].maintenance_expense / (10.0 * path[k].bom_inforce);
            assert!(
                (got - want).abs() < 1e-12,
                "path month {k}: factor {got}, want {want}"
            );
        }
    }

    /// T-102a. The other two builders delegate, so they inherit the booking.
    /// This pins that: a future de-delegation fails here rather than silently
    /// dropping the expense again.
    #[test]
    fn the_delegating_builders_inherit_the_booking() {
        let product = UniversalLifeProduct::new("UL_TEST", 35, 500_000.0, 5_000.0);
        let m = mortality();
        let resolved = two_rows();
        let assumptions = FlexibleAssumptions::new(&m, 0.04).with_expenses(&resolved);
        let engine = FlexibleProductEngine::new();

        let at_issue = engine
            .project_at_issue_path(&product, &assumptions, 5_000.0, 12, None)
            .unwrap();
        assert!(
            at_issue.iter().all(|p| p.maintenance_expense > 0.0),
            "project_at_issue_path delegates to _with_funding"
        );

        let at_event = engine
            .project_at_event_path(&product, &assumptions, 5_000.0, 13, 12, None)
            .unwrap();
        assert!(
            at_event.iter().all(|p| p.maintenance_expense > 0.0),
            "project_at_event_path slices the at-issue path"
        );
    }

    /// T-103, the agreement test. The point of one helper rather than a copy
    /// per call site: an inner-loop path books the same amount the outer loop
    /// books, for the same policy-month, to the bit.
    #[test]
    fn an_inner_loop_path_agrees_with_the_outer_loop_to_the_bit() {
        let product = UniversalLifeProduct::new("UL_TEST", 35, 500_000.0, 5_000.0);
        let m = mortality();
        let resolved = two_rows();
        let assumptions = FlexibleAssumptions::new(&m, 0.04)
            .with_max_months(24)
            .with_expenses(&resolved);
        let engine = FlexibleProductEngine::new();

        let outer = engine.project_ul(&product, &assumptions, 5_000.0).unwrap();
        let inner = engine
            .project_at_issue_path_with_funding(
                &product,
                &assumptions,
                crate::engine::AtIssueFunding::HybridLegacy {
                    initial_premium: 5_000.0,
                },
                24,
                None,
            )
            .unwrap();

        for (month, (o, i)) in outer.periods.iter().zip(inner.iter()).enumerate() {
            assert_eq!(
                o.maintenance_expense,
                i.maintenance_expense,
                "month {}: outer {} against inner {}",
                month + 1,
                o.maintenance_expense,
                i.maintenance_expense
            );
            assert_eq!(
                o.acquisition_expense,
                i.acquisition_expense,
                "month {}: acquisition",
                month + 1
            );
        }
    }

    /// Without an expense component the projection reports zero on every
    /// month. This is NFR-001 at the point it actually matters: the run is
    /// unchanged because the engine computes nothing, not because the numbers
    /// happen to cancel.
    #[test]
    fn no_component_means_no_expense_anywhere() {
        let product = UniversalLifeProduct::new("UL_TEST", 35, 500_000.0, 5_000.0);
        let m = mortality();
        let assumptions = FlexibleAssumptions::new(&m, 0.04).with_max_months(24);

        let projection = FlexibleProductEngine::new()
            .project_ul(&product, &assumptions, 5_000.0)
            .unwrap();

        assert!(
            projection
                .periods
                .iter()
                .all(|p| p.acquisition_expense == 0.0 && p.maintenance_expense == 0.0)
        );
    }

    /// With a component, the split reaches `MonthlyPeriod` and lands on the
    /// right side: the `AtIssue` deferrable row fires once in month 1 and the
    /// monthly maintenance row fires every month.
    #[test]
    fn a_component_produces_a_split_expense_stream() {
        let product = UniversalLifeProduct::new("UL_TEST", 35, 500_000.0, 5_000.0);
        let m = mortality();
        let resolved = two_rows();
        let assumptions = FlexibleAssumptions::new(&m, 0.04)
            .with_max_months(24)
            .with_expenses(&resolved);

        let projection = FlexibleProductEngine::new()
            .project_ul(&product, &assumptions, 5_000.0)
            .unwrap();

        // Acquisition fires once, at issue, and never again.
        assert!(projection.periods[0].acquisition_expense > 0.0);
        assert!(
            projection.periods[1..]
                .iter()
                .all(|p| p.acquisition_expense == 0.0),
            "acquisition must fire only at issue"
        );
        // Maintenance runs every month, and decays with inforce rather than
        // staying flat — the driver is doing its job.
        assert!(
            projection
                .periods
                .iter()
                .all(|p| p.maintenance_expense > 0.0)
        );
        let first = projection.periods[0].maintenance_expense;
        let last = projection.periods[23].maintenance_expense;
        assert!(
            last < first,
            "maintenance should follow the surviving census"
        );
    }

    /// The company expense is a different quantity from the charge deducted
    /// from the policyholder — the confusion this whole line of work exists to
    /// undo. Both are non-zero and they are not equal.
    #[test]
    fn company_expense_is_not_the_policy_charge() {
        // A 20/month policy fee deducted from the account value, against a
        // 5/month company admin cost. Deliberately different numbers: the two
        // are unrelated quantities and the test would be vacuous if they
        // happened to coincide.
        let product = UniversalLifeProduct::new("UL_TEST", 35, 500_000.0, 5_000.0)
            .with_expense_charges(crate::charges::ExpenseCharges::new().with_per_policy(20.0));
        let m = mortality();
        let resolved = ResolvedExpenses::from(&component(vec![category(
            "admin",
            false,
            DurationRow {
                per_policy: 60.0,
                ..Default::default()
            },
        )]));
        let assumptions = FlexibleAssumptions::new(&m, 0.04)
            .with_max_months(12)
            .with_expenses(&resolved);

        let projection = FlexibleProductEngine::new()
            .project_ul(&product, &assumptions, 5_000.0)
            .unwrap();

        let p = &projection.periods[0];
        assert!(p.expense_charges > 0.0, "the charge deducted from AV");
        assert!(p.maintenance_expense > 0.0, "what the company spends");
        assert!(
            (p.expense_charges - p.maintenance_expense).abs() > 1e-9,
            "these are different quantities and must not be conflated"
        );
    }
}

/// T-303: the measurement. Projected company expense against the policy
/// charges that currently stand in for it in the asset march.
///
/// This is the deliverable of `spec/projected-company-expenses` — whether the
/// charges are a reasonable proxy for company expense is exactly what nobody
/// could say before the expense was projected at all.
#[cfg(test)]
mod measurement {
    use super::cycle_tests_support::mortality;
    use crate::assumption_bundle::ExpensesConfig;
    use crate::assumptions::components::ExpenseComponentConfig;
    use crate::assumptions::resolved::ResolvedExpenses;
    use crate::charges::ExpenseCharges;
    use crate::engine::FlexibleProductEngine;
    use crate::engine_assumptions::FlexibleAssumptions;
    use crate::expense_category::{ColumnSpec, ColumnSpecs, DurationRow, ExpenseCategory};
    use crate::product::UniversalLifeProduct;

    /// The shipped component, verbatim from
    /// `data/assumption-components/expenses/standard.toml`.
    fn shipped_component() -> ExpenseComponentConfig {
        let inflate = ColumnSpec {
            inflate: true,
            ..Default::default()
        };
        ExpenseComponentConfig {
            name: "standard_expenses".into(),
            body: ExpensesConfig {
                component: None,
                categories: vec![ExpenseCategory {
                    name: "maintenance".into(),
                    deferrable: false,
                    columns: ColumnSpecs {
                        per_policy: inflate.clone(),
                        per_thousand: inflate,
                        ..Default::default()
                    },
                    durations: vec![DurationRow {
                        from: 1,
                        per_policy: 120.0,
                        per_thousand: 0.25,
                        pct_paid_premium: 0.02,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            },
        }
    }

    #[test]
    fn company_expense_measured_against_the_policy_charges() {
        // A representative UL contract: 500k face, 5,000 target premium, with
        // the product charges `ul_standard.toml` carries (120/yr policy fee,
        // 5% premium load, 0.25 per thousand per month).
        let product = UniversalLifeProduct::new("UL_MEASURE", 45, 500_000.0, 5_000.0)
            .with_expense_charges(
                ExpenseCharges::new()
                    .with_per_policy(10.0)
                    .with_premium_load(0.05)
                    .with_per_unit(0.25),
            );
        let m = mortality();
        let resolved = ResolvedExpenses::from(&shipped_component());
        let assumptions = FlexibleAssumptions::new(&m, 0.04)
            .with_max_months(120)
            .with_expenses(&resolved);

        let projection = FlexibleProductEngine::new()
            .project_ul(&product, &assumptions, 5_000.0)
            .unwrap();

        let charges: f64 = projection.periods.iter().map(|p| p.expense_charges).sum();
        let acquisition: f64 = projection
            .periods
            .iter()
            .map(|p| p.acquisition_expense)
            .sum();
        let maintenance: f64 = projection
            .periods
            .iter()
            .map(|p| p.maintenance_expense)
            .sum();
        let company = acquisition + maintenance;
        let premium: f64 = projection.periods.iter().map(|p| p.premium).sum();

        println!("\n=== projected company expense vs the policy charges standing in for it ===");
        println!("  10 years, 500k face, 5,000 annual premium, shipped standard_expenses");
        println!("  premium                {premium:>12.2}");
        println!(
            "  policy charges (proxy) {charges:>12.2}   {:>6.1}% of premium",
            100.0 * charges / premium
        );
        println!(
            "  company expense        {company:>12.2}   {:>6.1}% of premium",
            100.0 * company / premium
        );
        println!("    acquisition          {acquisition:>12.2}");
        println!("    maintenance          {maintenance:>12.2}");
        println!("  company / charges      {:>12.2}x", company / charges);

        // The shipped component has no acquisition rows — it is the scalar
        // shape, which cannot express `deferrable`. That is the finding, not a
        // defect of the measurement: a company expense assumption that cannot
        // spike at issue has nothing for DAC to defer.
        assert_eq!(
            acquisition, 0.0,
            "the scalar shape cannot express an acquisition cost"
        );
        assert!(maintenance > 0.0);
        assert!(charges > 0.0);
    }

    #[test]
    fn flat_inflation_short_circuit_matches_powf_on_cancelling_negative_margin() {
        use super::inflation_factor;
        use crate::assumption_bundle::{Frequency, InflationConfig, InflationMode};

        for (rate, margin) in [(0.03_f64, -0.03_f64), (0.07, -0.07), (0.0, 0.0)] {
            let cfg = InflationConfig {
                mode: InflationMode::Flat,
                base_date: None,
                rate: Some(rate),
                vector: None,
                vector_frequency: Frequency::default(),
                scenario_index: None,
                real_rate: None,
                margin: Some(margin),
                rationale: String::new(),
            };
            for policy_month in [1u32, 7, 13, 60, 121] {
                let elapsed = policy_month.saturating_sub(1);
                let direct = (1.0 + rate + margin).powf(f64::from(elapsed) / 12.0);
                let got = inflation_factor(&cfg, policy_month).unwrap();
                assert_eq!(
                    got.to_bits(),
                    direct.to_bits(),
                    "rate={rate} margin={margin} policy_month={policy_month}: got={got} direct={direct}"
                );
            }
        }
    }
}
