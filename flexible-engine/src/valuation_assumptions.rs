//! Valuation Assumption Sets
//!
//! Maps (valuation_group, effective date range) to the assumptions needed
//! for each reserve basis. The product TOML defines the *methodology*
//! (formula, premium treatment, floor rule); this module provides the
//! *rates* (discount rate, mortality table, lapse table) that vary by
//! issue cohort.
//!
//! # Design
//!
//! Each assumption file covers a valuation group and an effective date range.
//! A policy's issue date determines which assumption set applies:
//! - `effective_start <= issue_date`
//! - `effective_end` is absent (open-ended) or `effective_end >= issue_date`
//! - When multiple sets match, the latest `effective_start` wins.
//!
//! # Example TOML
//!
//! ```toml
//! valuation_group = "ul_standard"
//! effective_start = "2025-01-01"
//! # effective_end omitted = open-ended
//!
//! [statutory]
//! discount_rate = 0.0425
//! mortality_table = "2024_CSO_ANB"
//! # lapse_table omitted = no lapse (common for statutory)
//!
//! [best_estimate]
//! discount_rate = 0.045
//! mortality_table = "2024_CSO_ANB"
//! lapse_table = "lapse_ul_2024"
//!
//! [guaranteed_gpv]
//! discount_rate = 0.04
//! mortality_table = "2024_CSO_ANB"
//! ```

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use serde::Deserialize;

/// Open-time metadata and bytes read for one assumption bundle TOML (`#856`).
#[derive(Debug, Clone)]
pub struct ReadBundleFile {
    pub bundle_id: String,
    pub path: PathBuf,
    pub bytes: Vec<u8>,
}

/// Raw bundle files read when loading assumption bundles from disk.
pub type LoadedBundleBytes = Vec<ReadBundleFile>;

use actuarial_math::error::{ActuarialError, ActuarialResult};

// ============================================================================
// Assumption set types
// ============================================================================

/// Where an assumption set was loaded from.
///
/// Local overrides take precedence over production sets when both match
/// the same valuation group and issue date.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AssumptionSource {
    /// Git-tracked production assumptions (`data/assumptions/`).
    Production = 0,
    /// Local user overrides (`data/assumptions-local/`), gitignored.
    Local = 1,
}

/// `[mortality].improvement` — the declaration of a generational
/// improvement scale (`spec/generational-mortality-improvement` FR-5).
///
/// ```toml
/// [mortality]
/// table = "2012_iam_basic_anb"
/// improvement = { scale = "scale_g2", base_year = 2012 }
/// ```
///
/// `base_year` is the year the *table's* rates are stated as of, not the
/// valuation year: the factor a rate carries is the cumulative improvement
/// from that year to the calendar year the policy attains the age.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImprovementConfig {
    /// Registry name of a scale set under `data/tables/improvement/<name>/`.
    pub scale: String,
    /// The base year of the mortality table the scale improves from.
    pub base_year: u32,
}

/// A mortality adjustment defined in the assumption TOML.
///
/// # Example TOML
///
/// ```toml
/// [[statutory.mortality_adjustments]]
/// name = "Company Experience"
/// type = "overall_factor"
/// value = 0.92
///
/// [[statutory.mortality_adjustments]]
/// name = "Regulatory Margin"
/// type = "overall_factor"
/// value = 1.05
///
/// [[statutory.mortality_adjustments]]
/// name = "Flat Extra"
/// type = "additive_constant"
/// value = 0.0005
///
/// [[statutory.mortality_adjustments]]
/// name = "Age-Varying Factor"
/// type = "age_group_factors"
/// ranges = [[18, 44, 0.85], [45, 64, 0.95], [65, 99, 1.10]]
///
/// [[statutory.mortality_adjustments]]
/// name = "Duration Flat Extra"
/// type = "policy_year_offsets"
/// offsets = [[1, 0.0025], [2, 0.0025], [3, 0.0015]]
/// ```
#[derive(Debug, Clone, Deserialize)]
pub struct MortalityAdjustmentConfig {
    /// Descriptive name for audit trail.
    pub name: String,
    /// Adjustment type identifier.
    #[serde(rename = "type")]
    pub adj_type: AdjustmentTypeConfig,
    /// Value for simple adjustments (overall_factor, additive_constant).
    pub value: Option<f64>,
    /// Age group ranges for age_group_factors: `[[min, max, factor], ...]`.
    pub ranges: Option<Vec<[f64; 3]>>,
    /// Policy year offsets: `[[year, amount], ...]`.
    pub offsets: Option<Vec<[f64; 2]>>,
    /// Policy year factors: `[[year, factor], ...]` (policy_year_factors).
    pub factors: Option<Vec<[f64; 2]>>,
}

/// Adjustment type as specified in TOML.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdjustmentTypeConfig {
    /// Multiply all rates by a constant factor.
    OverallFactor,
    /// Add a constant to all rates.
    AdditiveConstant,
    /// Multiply by factors that vary by age group.
    AgeGroupFactors,
    /// Add amounts that vary by policy year (duration-based flat extras).
    PolicyYearOffsets,
    /// Multiply by factors that vary by policy year (xxx-axxx REQ-452 —
    /// the TOML exposure of the engine's `AdjustmentType::PolicyYearFactors`;
    /// duration-varying X-factors ride this). Years NOT listed revert to
    /// factor 1.0 (unadjusted — the engine's lookup default), NOT
    /// hold-last: a vector covering years 1..N leaves later durations at
    /// full table mortality.
    PolicyYearFactors,
}

/// Adjustment ordering as specified in TOML.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AdjustmentOrderConfig {
    /// `(base * mult) + add` — standard actuarial convention.
    #[default]
    MultiplicativeFirst,
    /// `(base + add) * mult`.
    AdditiveFirst,
    /// Apply in exact vector order (no grouping).
    Sequential,
}

impl MortalityAdjustmentConfig {
    /// Convert to the engine's `MortalityAdjustment` type.
    pub fn to_mortality_adjustment(
        &self,
    ) -> ActuarialResult<actuarial_math::mortality::MortalityAdjustment> {
        use actuarial_math::mortality::{AdjustmentType, AgeRange, MortalityAdjustment};

        let adj_type = match self.adj_type {
            AdjustmentTypeConfig::OverallFactor => {
                let v = self.value.ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "Mortality adjustment '{}': overall_factor requires a 'value' field",
                        self.name
                    ))
                })?;
                AdjustmentType::OverallFactor(v)
            }
            AdjustmentTypeConfig::AdditiveConstant => {
                let v = self.value.ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "Mortality adjustment '{}': additive_constant requires a 'value' field",
                        self.name
                    ))
                })?;
                AdjustmentType::AdditiveConstant(v)
            }
            AdjustmentTypeConfig::AgeGroupFactors => {
                let ranges = self.ranges.as_ref().ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "Mortality adjustment '{}': age_group_factors requires a 'ranges' field",
                        self.name
                    ))
                })?;
                let mut age_ranges = Vec::with_capacity(ranges.len());
                let mut groups = Vec::with_capacity(ranges.len());
                for r in ranges {
                    if r[0] < 0.0 || r[1] < 0.0 {
                        return Err(ActuarialError::FlexibleProduct(format!(
                            "Mortality adjustment '{}': age range bounds must be non-negative (got [{}..={}])",
                            self.name, r[0], r[1]
                        )));
                    }
                    let range = AgeRange::new(r[0] as u32, r[1] as u32);
                    age_ranges.push(range.clone());
                    groups.push((range, r[2]));
                }
                actuarial_math::mortality::validate_disjoint_age_ranges(&age_ranges).map_err(
                    |reason| {
                        ActuarialError::FlexibleProduct(format!(
                            "Mortality adjustment '{}': {}",
                            self.name, reason
                        ))
                    },
                )?;
                AdjustmentType::AgeGroupFactors(groups.into_iter().collect())
            }
            AdjustmentTypeConfig::PolicyYearOffsets => {
                let offsets = self.offsets.as_ref().ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "Mortality adjustment '{}': policy_year_offsets requires an 'offsets' field",
                        self.name
                    ))
                })?;
                let map: std::collections::HashMap<u32, f64> =
                    offsets.iter().map(|o| (o[0] as u32, o[1])).collect();
                AdjustmentType::PolicyYearOffsets(map)
            }
            AdjustmentTypeConfig::PolicyYearFactors => {
                let factors = self.factors.as_ref().ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "Mortality adjustment '{}': policy_year_factors requires a 'factors' field",
                        self.name
                    ))
                })?;
                let map: std::collections::HashMap<u32, f64> =
                    factors.iter().map(|f| (f[0] as u32, f[1])).collect();
                AdjustmentType::PolicyYearFactors(map)
            }
        };

        Ok(MortalityAdjustment::new(self.name.clone(), adj_type))
    }
}

impl AdjustmentOrderConfig {
    /// Convert to the engine's `AdjustmentOrder` type.
    pub fn to_adjustment_order(&self) -> actuarial_math::AdjustmentOrder {
        match self {
            Self::MultiplicativeFirst => actuarial_math::AdjustmentOrder::MultiplicativeFirst,
            Self::AdditiveFirst => actuarial_math::AdjustmentOrder::AdditiveFirst,
            Self::Sequential => actuarial_math::AdjustmentOrder::Sequential,
        }
    }
}

// ============================================================================
// RateTable → MortalityTable conversion
// ============================================================================

/// Convert a `RateTable` from the rate table registry into a `MortalityTable`.
///
/// The rate table must have exactly 2 numeric dimensions. The first is treated
/// as issue age, the second as policy year (duration). Dimension names are
/// flexible — "Issue_Age"/"Duration", "Age"/"Year", etc. are all accepted.
///
/// This bridges the CSV-loaded rate tables to the mortality engine's native
/// format.
pub fn rate_table_to_mortality_table(
    table: &actuarial_math::common::RateTable,
) -> ActuarialResult<actuarial_math::mortality::MortalityTable> {
    let dims = table.dimensions();
    if dims.len() != 2 {
        return Err(ActuarialError::FlexibleProduct(format!(
            "Mortality table '{}' must have exactly 2 dimensions (age, duration), got {}",
            table.name,
            dims.len()
        )));
    }

    let age_dim = &dims[0];
    let year_dim = &dims[1];

    // **Past each issue age's own extent, hold its terminal rate and grade it
    // to 1.0 over five years** (actuary, 2026-09-17).
    //
    // A real mortality table is TRIANGULAR — every issue age ends at roughly
    // the same attained age, so `2012_iam_basic_anb` gives issue age 0 one
    // hundred and twenty-two durations and issue age 60 only sixty-two. But
    // `load_rate_table_from_csv` builds a RECTANGLE with `build_with_fill(0.0)`
    // and writes the CSV's rows into it, so every cell past an age's own extent
    // held a rate of exactly zero, and `MortalityTable::calculate_offset`
    // refuses only a duration past the GLOBAL maximum. The lookup therefore
    // succeeded with `Some(0.0)` — a survivor who stops dying, whose account
    // value compounds against nothing (`spec/inforce-threshold` T-004).
    //
    // **Holding alone was not enough.** `2012_iam_basic_anb` is capped at 0.40
    // EVERYWHERE — no rate in the file reaches 1.0 — so a held terminal rate
    // takes fifty-four years to decay a life below the 1e-12 in-force floor,
    // carrying a fictional survivor to attained age 175. There is no chance an
    // insured lives past 120; real mortality is exponential past 102.
    //
    // So the terminal rate GRADES LINEARLY TO 1.0 over `GRADE_YEARS`. From
    // 0.40 that is 0.52, 0.64, 0.76, 0.88, 1.00 — about 10% of those alive at
    // the table's last age reach its third year and nobody survives the fifth,
    // which leaves a very unlikely age of ~124 possible and 127 impossible.
    //
    // The rectangle is widened by `GRADE_YEARS` so every issue age has room to
    // grade, including the one whose extent defines the global maximum.
    //
    // **Zero means absent, and that reading is safe for mortality** — a rate of
    // exactly 0.0 is not an actuarially meaningful assumption, so there is
    // nothing real to confuse it with. It is NOT safe in general, which is why
    // this lives here rather than in the loader: a lapse table's zero is a
    // genuine "nobody lapses", and grading it to certainty would be absurd.
    //
    // An age whose row is empty from the start stays zero — there is no
    // terminal rate to grade from, and inventing one would be worse than the
    // gap.
    const GRADE_YEARS: u32 = 5;
    /// The oldest attained age whose stated rate is honoured. Past it the
    /// grade runs, so nobody survives `LAST_HONOURED_AGE + GRADE_YEARS`.
    ///
    /// A cap is needed as well as the grade, because the grade only starts
    /// where the table STOPS — and `2012_iam_basic_anb` does not stop where it
    /// should. It states fifty durations for issue age 120, which is a real
    /// rate at attained age **169**, and fifty for issue age 110, reaching
    /// 159. Those are stated cells, not zero-fill, so the grade never fires
    /// and a survivor runs out of table rather than out of life.
    const LAST_HONOURED_AGE: u32 = 120;
    let year_max = year_dim.max + GRADE_YEARS;
    let mut rates = Vec::with_capacity(
        (age_dim.max - age_dim.min + 1) as usize * (year_max - year_dim.min + 1) as usize,
    );
    for age in age_dim.min..=age_dim.max {
        let mut terminal: Option<f64> = None;
        let mut steps_past = 0u32;
        for year in year_dim.min..=year_max {
            // A stated rate counts only up to `LAST_HONOURED_AGE`; past that
            // the grade takes over whatever the table still claims.
            let attained = age + year - 1;
            let stated = if year <= year_dim.max && attained <= LAST_HONOURED_AGE {
                table.get(&[age, year]).unwrap_or(0.0)
            } else {
                0.0
            };
            let rate = if stated > 0.0 {
                terminal = Some(stated);
                steps_past = 0;
                stated
            } else if let Some(t) = terminal {
                steps_past += 1;
                // The last step is EXACTLY 1.0, not whatever the arithmetic
                // lands on: `0.006 + 0.994` is a ulp short, and a rate of
                // 0.9999999999999999 leaves a sliver of a life rather than
                // ending it. Certainty is the point of the grade.
                if steps_past >= GRADE_YEARS {
                    1.0
                } else {
                    t + (1.0 - t) * f64::from(steps_past) / f64::from(GRADE_YEARS)
                }
            } else {
                0.0
            };
            rates.push(rate);
        }
    }

    Ok(actuarial_math::mortality::MortalityTable::new(
        rates,
        age_dim.min,
        age_dim.max,
        year_max, // max_policy_year, widened to leave room for the grade
        0,        // select_period_length (can be overridden if needed)
    ))
}

/// **Past each issue age's own extent, the terminal rate grades to certainty
/// over five years** (actuary, 2026-09-17).
///
/// `load_rate_table_from_csv` builds the full `(age × duration)` rectangle with
/// `build_with_fill(0.0)` and writes the CSV's rows into it. A real mortality
/// table is TRIANGULAR — `2012_iam_basic_anb` gives issue age 0 one hundred and
/// twenty-two durations and issue age 60 only sixty-two — so every cell past an
/// age's own extent held a rate of exactly zero, and
/// `MortalityTable::calculate_offset` refuses only a duration past the GLOBAL
/// maximum. The lookup SUCCEEDED with `Some(0.0)`: a survivor who stops dying.
///
/// **Holding the terminal rate was not enough**, which is why this test changed
/// shape. `2012_iam_basic_anb` is capped at 0.40 everywhere and no rate in it
/// reaches 1.0, so a held rate takes fifty-four years to decay a life below the
/// 1e-12 in-force floor — attained age 175. There is no chance an insured lives
/// past 120.
#[cfg(test)]
#[test]
fn a_terminal_rate_grades_to_certainty_over_five_years() {
    use actuarial_math::common::RateTableBuilder;
    use actuarial_math::mortality::MortalityLookupParams;

    // Triangular, as a real table is: issue age 30 runs three durations, issue
    // age 32 only one. The zeros are what the loader leaves behind.
    let table = RateTableBuilder::new("triangular")
        .add_dimension("Issue_Age", 30, 32)
        .add_dimension("Duration", 1, 3)
        .build(vec![
            0.001, 0.002, 0.003, // age 30: all three stated
            0.004, 0.005, 0.0, // age 31: duration 3 past its extent
            0.006, 0.0, 0.0, // age 32: durations 2-3 past its extent
        ])
        .unwrap();

    let mort = rate_table_to_mortality_table(&table).expect("converts");
    let at = |issue_age, policy_year| {
        mort.base_rate(&MortalityLookupParams {
            issue_age,
            policy_year,
        })
    };

    // Stated rates are untouched — the grade must not disturb real data.
    assert_eq!(at(30, 1), Some(0.001));
    assert_eq!(at(30, 3), Some(0.003));
    assert_eq!(at(32, 1), Some(0.006));

    // Age 32's extent is duration 1 at 0.006, so durations 2..6 grade
    // 0.006 → 1.0 in five equal steps.
    let expect = |t: f64, step: u32| t + (1.0 - t) * f64::from(step) / 5.0;
    for step in 1..=5u32 {
        let got = at(32, 1 + step).expect("inside the widened rectangle");
        assert!(
            (got - expect(0.006, step)).abs() < 1e-12,
            "age 32 step {step}: got {got}, want {}",
            expect(0.006, step)
        );
    }
    assert_eq!(at(32, 6), Some(1.0), "certain by the fifth year past");

    // Age 31's extent is duration 2 at 0.005 — its grade starts a year later.
    assert!((at(31, 3).unwrap() - expect(0.005, 1)).abs() < 1e-12);
    assert_eq!(at(31, 7), Some(1.0));

    // THE RECTANGLE IS WIDENED so even the age that defines the global maximum
    // has room to grade. Age 30's extent IS duration 3, the global max.
    assert!((at(30, 4).unwrap() - expect(0.003, 1)).abs() < 1e-12);
    assert_eq!(at(30, 8), Some(1.0), "nobody outlives the grade");

    // And nowhere returns a zero rate, which is the defect this closes.
    for ia in 30..=32 {
        for py in 1..=8 {
            assert!(
                at(ia, py).is_some_and(|r| r > 0.0),
                "issue age {ia} duration {py} must not be a zero mortality rate"
            );
        }
    }
}

/// An issue age with no stated rate at all keeps its zeros: there is no
/// terminal rate to grade from, and inventing one would be worse than the gap.
/// The grade extends real data, it does not manufacture it.
#[cfg(test)]
#[test]
fn an_age_with_no_stated_rate_is_not_given_one() {
    use actuarial_math::common::RateTableBuilder;
    use actuarial_math::mortality::MortalityLookupParams;

    let table = RateTableBuilder::new("gappy")
        .add_dimension("Issue_Age", 30, 31)
        .add_dimension("Duration", 1, 2)
        .build(vec![
            0.001, 0.002, // age 30: stated
            0.0, 0.0, // age 31: nothing at all
        ])
        .unwrap();

    let mort = rate_table_to_mortality_table(&table).expect("converts");
    assert_eq!(
        mort.base_rate(&MortalityLookupParams {
            issue_age: 31,
            policy_year: 1
        }),
        Some(0.0),
        "an empty row does not borrow the previous age's rate"
    );
}

/// **Nobody lives to 169.** The one thing this has to guarantee, whatever
/// assumption is loaded.
///
/// Deliberately says NOTHING about rate levels. A company can hold whatever
/// mortality basis it likes — heavier, lighter, a different table entirely —
/// and a test asserting q at some age would fail a legitimate assumption
/// change while catching nothing that matters. What matters is that the table
/// TERMINATES: `2012_iam_basic_anb` extends to attained age **169** for issue
/// age 120 and its 0.40 cap never kills anyone, so before the grade a survivor
/// simply ran out of table rather than out of life.
///
/// So this asserts survivorship, not rates: certainty within five years of
/// each issue age's own extent, whatever that extent and whatever those rates.
#[cfg(test)]
#[test]
fn no_issue_age_outlives_its_own_table_by_more_than_the_grade() {
    use actuarial_math::common::RateTableBuilder;
    use actuarial_math::mortality::MortalityLookupParams;

    // Synthetic capped-at-0.40 table reproducing the non-terminating hazard
    // shape that `rate_table_to_mortality_table`'s terminal grade must cure.
    let mut table = RateTableBuilder::new("synth_capped_mortality")
        .add_dimension("Issue_Age", 0, 120)
        .add_dimension("Duration", 1, 121)
        .build_with_fill(0.0)
        .expect("builds synthetic rate table");
    for issue_age in 0..=120u32 {
        for duration in 1..=121u32 {
            let attained = (issue_age + duration - 1) as f64;
            let q = (0.0005 + 0.00003 * attained * attained / 10.0).min(0.40);
            table.set(&[issue_age, duration], q).unwrap();
        }
    }
    let mort = rate_table_to_mortality_table(&table).expect("converts");

    // Walk each issue age's survivorship to wherever the table runs out. The
    // durations are generous — the point is that survivorship hits zero well
    // before them, not that the lookup refuses.
    let mut worst_attained = 0u32;
    for issue_age in [0u32, 30, 60, 80, 100, 120] {
        let mut survivorship = 1.0_f64;
        let mut last_alive = issue_age;
        for policy_year in 1..=200u32 {
            let Some(q) = mort.base_rate(&MortalityLookupParams {
                issue_age,
                policy_year,
            }) else {
                break; // past the table entirely
            };
            survivorship *= 1.0 - q;
            if survivorship <= 0.0 {
                break;
            }
            last_alive = issue_age + policy_year;
        }
        assert!(
            survivorship <= 0.0,
            "issue age {issue_age}: survivorship never reaches zero — the table \
             ran out before the life did"
        );
        worst_attained = worst_attained.max(last_alive);
    }

    // 125-ish is plenty; 169 is what the un-graded table allowed.
    assert!(
        worst_attained <= 130,
        "no issue age should survive past ~130; the oldest reached {worst_attained}"
    );
}

pub(crate) fn resolve_improvement_scale_for(
    mortality_table_name: &str,
    improvement: Option<&ImprovementConfig>,
    registry: &actuarial_math::common::RateTableRegistry,
    characteristics: &HashMap<String, String>,
    mortality_table: &actuarial_math::common::RateTable,
) -> ActuarialResult<Option<std::sync::Arc<actuarial_math::mortality::ImprovementScale>>> {
    let Some(cfg) = improvement else {
        return Ok(None);
    };
    let scale_table = registry
        .resolve_with_characteristics(&cfg.scale, characteristics)
        .map_err(|e| {
            ActuarialError::Validation(format!(
                "mortality table '{}' declares improvement scale '{}', which does not resolve: {e}",
                mortality_table_name, cfg.scale
            ))
        })?;
    let scale = improvement_scale_from_rate_table(cfg, scale_table)?;
    warn_if_scale_is_narrower(&scale, mortality_table);
    Ok(Some(std::sync::Arc::new(scale)))
}

/// Pairings already warned about, `(scale, resolved table)`. Keyed by the
/// pair rather than a single flag so a second narrow pairing in one run still
/// gets its own line, and latched so the line is said once rather than once
/// per affinity cell — a hundred-odd cells resolve the same pairing.
static WARNED_NARROW_SCALES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::BTreeSet<(String, String)>>,
> = std::sync::OnceLock::new();

/// True the first time this pairing is seen, false afterwards.
fn first_narrow_pairing(scale: &str, table: &str) -> bool {
    let seen = WARNED_NARROW_SCALES.get_or_init(Default::default);
    match seen.lock() {
        Ok(mut set) => set.insert((scale.to_string(), table.to_string())),
        // A poisoned latch is not worth failing a run over; say it again.
        Err(_) => true,
    }
}

/// Test hook: every pairing warns again after this.
#[doc(hidden)]
pub fn reset_narrow_scale_warnings_for_tests() {
    if let Some(seen) = WARNED_NARROW_SCALES.get()
        && let Ok(mut set) = seen.lock()
    {
        set.clear();
    }
}

/// Say once when a scale does not reach the table's youngest attained age.
///
/// The factor holds at the nearest published age, so the pairing works — a
/// juvenile age on MP-2014 improves on the age-20 rate. That is a property of
/// the scale, not a misconfiguration, which is why it is a warning and not a
/// refusal; but it is an assumption nobody stated, so it is said. The top end
/// is not warned about: every published scale stops below the table's terminal
/// age and improvement has converged to zero there.
fn warn_if_scale_is_narrower(
    scale: &actuarial_math::mortality::ImprovementScale,
    mortality_table: &actuarial_math::common::RateTable,
) {
    let (scale_from, _) = scale.age_range();
    let table_from = mortality_table.dimensions().first().map_or(0, |d| d.min);
    if scale_from <= table_from {
        return;
    }
    if first_narrow_pairing(&scale.name, &mortality_table.name) {
        tracing::warn!(
            scale = %scale.name,
            table = %mortality_table.name,
            scale_from_age = scale_from,
            table_from_age = table_from,
            "improvement scale is published from a higher age than the mortality table \
             starts at; attained ages below it improve on the scale's youngest published \
             rate"
        );
    }
}

/// Build an [`ImprovementScale`](actuarial_math::mortality::ImprovementScale)
/// from a resolved scale table: `Age` alone is one rate per age (Scale G2, AA,
/// BB), `Age` and `Year` the published grid (MP-2014).
fn improvement_scale_from_rate_table(
    cfg: &ImprovementConfig,
    scale_table: &actuarial_math::common::RateTable,
) -> ActuarialResult<actuarial_math::mortality::ImprovementScale> {
    use actuarial_math::mortality::ImprovementScale;

    let dims = scale_table.dimensions();
    let age = dims.first().filter(|d| d.name == "Age").ok_or_else(|| {
        ActuarialError::Validation(format!(
            "improvement scale '{}': first column must be 'Age', found [{}]",
            cfg.scale,
            dims.iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    })?;

    // What the declaration says is checked before how it pairs: a base year
    // the scale was never published for is wrong whatever table it meets.
    let year = match dims.len() {
        1 => None,
        2 => {
            let year = &dims[1];
            if year.name != "Year" {
                return Err(ActuarialError::Validation(format!(
                    "improvement scale '{}': second column must be 'Year', found '{}'",
                    cfg.scale, year.name
                )));
            }
            if cfg.base_year < year.min || cfg.base_year > year.max {
                return Err(ActuarialError::Validation(format!(
                    "improvement scale '{}' declares base_year {} but is published for \
                     years {}..={}",
                    cfg.scale, cfg.base_year, year.min, year.max
                )));
            }
            Some(year.clone())
        }
        n => {
            return Err(ActuarialError::Validation(format!(
                "improvement scale '{}' has {n} dimensions; a scale is 'Age,Rate' or \
                 'Age,Year,Rate'",
                cfg.scale
            )));
        }
    };

    match year {
        None => {
            let mut rates = Vec::with_capacity((age.max - age.min + 1) as usize);
            for x in age.min..=age.max {
                let r = scale_table.get(&[x]).ok_or_else(|| {
                    ActuarialError::Validation(format!(
                        "improvement scale '{}': missing rate for age {x} (range {}..={})",
                        cfg.scale, age.min, age.max
                    ))
                })?;
                rates.push((x, r));
            }
            ImprovementScale::one_dimensional(cfg.scale.clone(), cfg.base_year, &rates)
        }
        Some(year) => {
            let mut rates = Vec::with_capacity(
                (age.max - age.min + 1) as usize * (year.max - year.min + 1) as usize,
            );
            for x in age.min..=age.max {
                for y in year.min..=year.max {
                    let r = scale_table.get(&[x, y]).ok_or_else(|| {
                        ActuarialError::Validation(format!(
                            "improvement scale '{}': missing rate for age {x}, year {y} \
                             (ages {}..={}, years {}..={})",
                            cfg.scale, age.min, age.max, year.min, year.max
                        ))
                    })?;
                    rates.push((x, y, r));
                }
            }
            ImprovementScale::two_dimensional(cfg.scale.clone(), cfg.base_year, &rates)
        }
    }
}

/// Build a `MortalityAssumptionSet` from an already-resolved `RateTable`.
///
/// The margin/adjustment/precompute tail of [`build_mortality_from_basis`],
/// split out so callers that resolve per-class tables themselves (see
/// [`build_mortality_variants`]) share the same construction.
pub(crate) fn build_mortality_from_parts(
    rate_table: &actuarial_math::common::RateTable,
    adjustment_configs: &[MortalityAdjustmentConfig],
    adjustment_order: AdjustmentOrderConfig,
    improvement: Option<std::sync::Arc<actuarial_math::mortality::ImprovementScale>>,
) -> ActuarialResult<actuarial_math::mortality::MortalityAssumptionSet> {
    let base_table = rate_table_to_mortality_table(rate_table)?;
    let adjustments: Vec<actuarial_math::mortality::MortalityAdjustment> = adjustment_configs
        .iter()
        .map(|a| a.to_mortality_adjustment())
        .collect::<ActuarialResult<Vec<_>>>()?;

    let precomputed =
        actuarial_math::mortality::PrecomputedMortalityTable::from_base_and_adjustments_with_order(
            &base_table,
            &adjustments,
            adjustment_order.to_adjustment_order(),
        );

    let set = actuarial_math::mortality::MortalityAssumptionSet::new(precomputed);
    // The scale rides on top of the precomputed grid, never inside it: the
    // grid is shared by every policy in an affinity cell and the calendar
    // year is the policy's (D-2).
    Ok(match improvement {
        Some(scale) => set.with_improvement(scale),
        None => set,
    })
}

/// Convert declaration-order `lapse_adjustments` rows to
/// [`LapseAdjustment`]s. The bundle shape reuses
/// [`MortalityAdjustmentConfig`]; only the shapes `LapseAdjustment`
/// models are supported — anything else errors loudly (the
/// workbook-reserve-validation PR-4 finding was exactly a silently
/// unapplied lapse adjustment, so unsupported types must not degrade
/// to no-ops).
pub fn lapse_adjustments_from_configs(
    configs: &[MortalityAdjustmentConfig],
) -> actuarial_math::decrement::error::DecrementResult<
    Vec<actuarial_math::decrement::lapse::LapseAdjustment>,
> {
    use actuarial_math::decrement::error::DecrementError;
    use actuarial_math::decrement::lapse::LapseAdjustment;
    configs
        .iter()
        .map(|c| {
            let value = c.value.ok_or_else(|| DecrementError::ValidationError {
                component: "LapseAdjustment".to_string(),
                reason: format!("lapse adjustment '{}' has no value", c.name),
            })?;
            match c.adj_type {
                AdjustmentTypeConfig::OverallFactor => {
                    Ok(LapseAdjustment::multiplicative(c.name.clone(), value))
                }
                AdjustmentTypeConfig::AdditiveConstant => {
                    Ok(LapseAdjustment::additive(c.name.clone(), value))
                }
                other => Err(DecrementError::ValidationError {
                    component: "LapseAdjustment".to_string(),
                    reason: format!(
                        "lapse adjustment '{}': type {:?} is not supported for lapse — \
                         author support before consuming (overall_factor and \
                         additive_constant are supported)",
                        c.name, other
                    ),
                }),
            }
        })
        .collect()
}

// ============================================================================
// Registry: resolves (valuation_group, issue_date) → assumption set
// ============================================================================

/// Collection of valuation assumption sets.
///
/// Resolves the correct assumption set for a given valuation group and
/// policy issue date. When multiple sets match, the one with the latest
/// `effective_start` wins (most specific match).
///
/// Assumption data is held as
/// [`AssumptionBundle`](super::assumption_bundle::AssumptionBundle)
/// files loaded from `data/assumptions/use-cases/`. [`resolve_bundle`]
/// resolves a bundle by id + issue date.
#[derive(Debug, Clone, Default)]
pub struct ValuationAssumptionRegistry {
    bundles: std::sync::Arc<Vec<super::assumption_bundle::AssumptionBundle>>,
    /// Index from `bundle_id` → indices in `bundles` for O(1) `resolve_bundle`.
    bundle_index: std::sync::Arc<HashMap<String, Vec<usize>>>,
    /// Components available to resolve bundle `component = "…"` references.
    components: Option<super::assumptions::registry::ComponentRegistry>,
    /// Optional per-handle access log for replay dependency narrowing (`#856`).
    access_log: Option<std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>>,
}

impl ValuationAssumptionRegistry {
    pub fn new() -> Self {
        Self {
            bundles: std::sync::Arc::new(Vec::new()),
            bundle_index: std::sync::Arc::new(HashMap::new()),
            components: None,
            access_log: None,
        }
    }

    /// Return a zero-copy handle sharing the same loaded bundles with an isolated
    /// per-handle access log for replay dependency narrowing (`#856`).
    pub fn with_access_tracking(&self) -> Self {
        Self {
            bundles: std::sync::Arc::clone(&self.bundles),
            bundle_index: std::sync::Arc::clone(&self.bundle_index),
            components: self.components.clone(),
            access_log: Some(std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::BTreeSet::new(),
            ))),
        }
    }

    /// Snapshot of bundle IDs successfully resolved through this handle.
    pub fn accessed_bundles(&self) -> std::collections::BTreeSet<String> {
        self.access_log
            .as_ref()
            .and_then(|log| log.lock().ok().map(|guard| guard.clone()))
            .unwrap_or_default()
    }

    /// Return all loaded vintages/sources matching `bundle_id`.
    pub fn bundles_for_id(
        &self,
        bundle_id: &str,
    ) -> Vec<&super::assumption_bundle::AssumptionBundle> {
        let Some(indices) = self.bundle_index.get(bundle_id) else {
            return Vec::new();
        };
        indices.iter().map(|&i| &self.bundles[i]).collect()
    }

    fn record_bundle_access(&self, bundle_id: &str) {
        if let Some(ref log) = self.access_log
            && let Ok(mut guard) = log.lock()
        {
            guard.insert(bundle_id.to_string());
        }
    }

    /// Add an assumption bundle to the registry.
    pub fn add_bundle(&mut self, bundle: super::assumption_bundle::AssumptionBundle) {
        let bundles = std::sync::Arc::make_mut(&mut self.bundles);
        let idx = bundles.len();
        std::sync::Arc::make_mut(&mut self.bundle_index)
            .entry(bundle.bundle_id.clone())
            .or_default()
            .push(idx);
        bundles.push(bundle);
    }

    /// Attach the component registry used to resolve `component = "…"`
    /// references as bundles load.
    ///
    /// Set this before loading. A bundle that names a component while this is
    /// unset fails with a message saying so, rather than silently ignoring the
    /// reference — the failure mode the dormant recipes spent three months
    /// demonstrating.
    pub fn with_components(
        mut self,
        components: super::assumptions::registry::ComponentRegistry,
    ) -> Self {
        self.components = Some(components);
        self
    }

    /// Load all `.toml` files from a single directory with the given source tag.
    ///
    /// Dispatches per-file by content: when a file's root TOML carries
    /// `bundle_id = "..."`, it's parsed as an
    /// [`super::assumption_bundle::AssumptionBundle`] and stored in
    /// the bundle list. The legacy `ValuationAssumptionFile` branch this
    /// paragraph used to describe was removed in Step 6 — a file that is
    /// not a bundle is now an error, not a second shape. Subdirectories (e.g.
    /// `data/assumptions/use-cases/`) recurse so a single
    /// `load_directory("data/assumptions")` call picks up both legacy
    /// and bundle files in one pass.
    pub fn load_directory(
        &mut self,
        dir: impl AsRef<Path>,
        source: AssumptionSource,
    ) -> ActuarialResult<()> {
        let mut recorded = Vec::new();
        self.load_directory_inner(dir.as_ref(), source, &mut recorded)
    }

    fn load_directory_inner(
        &mut self,
        dir: &Path,
        source: AssumptionSource,
        recorded: &mut Vec<ReadBundleFile>,
    ) -> ActuarialResult<()> {
        if !dir.exists() {
            return Ok(()); // Missing directory is fine (e.g., no local overrides)
        }

        let mut entries = Vec::new();
        for entry in std::fs::read_dir(dir).map_err(|e| {
            ActuarialError::FlexibleProduct(format!(
                "Failed to read assumption directory '{}': {}",
                dir.display(),
                e
            ))
        })? {
            let entry = entry.map_err(|e| {
                ActuarialError::FlexibleProduct(format!("Failed to read directory entry: {}", e))
            })?;
            entries.push(entry);
        }
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            let path = entry.path();
            // Recurse into subdirectories so `data/assumptions/use-cases/`
            // is picked up by a single call to `load_directory("data/assumptions")`.
            if path.is_dir() {
                self.load_directory_inner(&path, source, recorded)?;
                continue;
            }
            if path.extension().is_some_and(|ext| ext == "toml") {
                self.load_one_file_inner(&path, source, recorded)?;
            }
        }

        Ok(())
    }

    /// Read a single `.toml` file and, when it carries a `bundle_id`
    /// root key, load it as an
    /// [`super::assumption_bundle::AssumptionBundle`] with the given
    /// source tag. Files without a `bundle_id` root key (e.g. the
    /// retired legacy multi-basis assumption files, if any linger on
    /// disk) are skipped — the bundle shape is the only shape Step 6
    /// recognizes.
    fn load_one_file_inner(
        &mut self,
        path: &Path,
        source: AssumptionSource,
        recorded: &mut Vec<ReadBundleFile>,
    ) -> ActuarialResult<()> {
        let bytes = std::fs::read(path).map_err(|e| {
            ActuarialError::FlexibleProduct(format!(
                "Failed to read assumption file '{}': {}",
                path.display(),
                e
            ))
        })?;
        let contents = std::str::from_utf8(&bytes).map_err(|e| {
            ActuarialError::FlexibleProduct(format!(
                "Failed to read assumption file '{}': {}",
                path.display(),
                e
            ))
        })?;
        let raw: toml::Value = toml::from_str(contents).map_err(|e| {
            ActuarialError::FlexibleProduct(format!(
                "Failed to parse assumption file '{}': {}",
                path.display(),
                e
            ))
        })?;
        if raw.get("bundle_id").is_some() {
            let mut bundle = super::assumption_bundle::AssumptionBundle::from_toml(contents)
                .map_err(|e| {
                    ActuarialError::FlexibleProduct(format!(
                        "Failed to load assumption bundle '{}': {}",
                        path.display(),
                        e
                    ))
                })?;
            bundle.source = Some(source);
            bundle.source_path = Some(path.to_path_buf());
            // Resolve `component = "…"` references before the bundle is
            // stored, so `to_basis_view` and everything after it see a fully
            // resolved bundle.
            bundle.resolve_components(self.components.as_ref())?;
            let bundle_id = bundle.bundle_id.clone();
            self.add_bundle(bundle);
            recorded.push(ReadBundleFile {
                bundle_id,
                path: path.to_path_buf(),
                bytes,
            });
        } else {
            tracing::debug!(
                path = %path.display(),
                "assumption file has no bundle_id root key; skipping (not a bundle)"
            );
        }
        Ok(())
    }

    /// Load production assumptions from a directory.
    pub fn from_directory(dir: impl AsRef<Path>) -> ActuarialResult<Self> {
        let mut registry = Self::new();
        registry.load_directory(dir, AssumptionSource::Production)?;
        Ok(registry)
    }

    /// Load production assumptions and local overrides from two directories.
    ///
    /// Production sets come from `production_dir` (git-tracked).
    /// Local overrides come from `local_dir` (gitignored). When both match
    /// the same valuation group and issue date, local wins.
    ///
    /// Either directory may be missing — a missing `local_dir` simply means
    /// no overrides are active.
    pub fn from_directories(
        production_dir: impl AsRef<Path>,
        local_dir: impl AsRef<Path>,
    ) -> ActuarialResult<Self> {
        Self::new().load_from_directories(production_dir, local_dir)
    }

    /// Load both directories into this registry, consuming and returning it.
    ///
    /// The consuming form exists so components can be attached first:
    /// `Self::new().with_components(c).load_from_directories(a, b)`. A bundle
    /// section naming a component is resolved as the bundle loads, so the
    /// components have to be in hand before the load begins.
    pub fn load_from_directories(
        self,
        production_dir: impl AsRef<Path>,
        local_dir: impl AsRef<Path>,
    ) -> ActuarialResult<Self> {
        let (registry, _) = self.load_from_directories_with_bytes(production_dir, local_dir)?;
        Ok(registry)
    }

    /// Load production and local assumption directories, returning the exact
    /// bytes read for every loaded assumption bundle file at open time.
    pub fn load_from_directories_with_bytes(
        mut self,
        production_dir: impl AsRef<Path>,
        local_dir: impl AsRef<Path>,
    ) -> ActuarialResult<(Self, LoadedBundleBytes)> {
        let mut recorded = Vec::new();
        self.load_directory_inner(
            production_dir.as_ref(),
            AssumptionSource::Production,
            &mut recorded,
        )?;
        self.load_directory_inner(local_dir.as_ref(), AssumptionSource::Local, &mut recorded)?;
        Ok((self, recorded))
    }

    /// Number of assumption bundles in the registry.
    pub fn len(&self) -> usize {
        self.bundles.len()
    }

    /// Returns `true` when no bundles are loaded.
    pub fn is_empty(&self) -> bool {
        self.bundles.is_empty()
    }

    /// Number of assumption bundles in the registry. Alias for
    /// [`len`](Self::len), retained for call-site clarity.
    pub fn bundle_count(&self) -> usize {
        self.bundles.len()
    }

    /// List all `bundle_id`s of bundles in the registry.
    pub fn bundle_ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = self.bundles.iter().map(|b| b.bundle_id.as_str()).collect();
        ids.sort();
        ids.dedup();
        ids
    }

    /// Resolve a bundle by id and policy issue date.
    ///
    /// Lookup priority:
    /// 1. Local-source bundles beat production-source bundles.
    /// 2. Within the same source, latest `effective_start` wins.
    ///
    /// Returns `None` if no bundle with that id covers the issue date.
    pub fn resolve_bundle(
        &self,
        bundle_id: &str,
        issue_date: NaiveDate,
    ) -> Option<&super::assumption_bundle::AssumptionBundle> {
        let indices = self.bundle_index.get(bundle_id)?;
        let resolved = indices
            .iter()
            .map(|&i| &self.bundles[i])
            .filter(|b| b.covers(issue_date))
            .max_by_key(|b| {
                (
                    b.source.unwrap_or(AssumptionSource::Production),
                    b.effective_start,
                )
            });
        if resolved.is_some() {
            self.record_bundle_access(bundle_id);
        }
        resolved
    }
}

// ============================================================================
// Outer-loop bundle resolution (assumption-bundle Step 5 / REQ-091)
// ============================================================================

/// Resolved outer-loop assumption set name + the basis name it covers.
///
/// Returned by [`resolve_outer_loop_set`] so the caller can both feed the
/// engine's per-basis registry lookup and record the resolution decision
/// on the run manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OuterLoopChoice {
    /// The `assumption_set` string the engine should resolve through
    /// the registry (a bundle id under the new shape; a legacy group
    /// name under the legacy shape).
    pub assumption_set: String,
    /// The basis name the resolved set is treated as. For explicit
    /// override and best-estimate paths, this is `"best_estimate"`;
    /// for the statutory fallback it's `"statutory"`. Used by the
    /// engine to drive its per-basis builder path.
    pub basis_name: String,
    /// How the choice was made — surfaced on the manifest so an
    /// auditor can see whether the run used an explicit pick, a
    /// best-estimate default, or the statutory fallback.
    pub source: OuterLoopSource,
}

/// Re-export: `OuterLoopSource` now lives in `common::manifest`.
///
/// It is a manifest provenance label — `ResolvedBundleRef` carries one — and
/// that record type stays in `common`, so the label has to as well
/// (`spec/separate-flexible-crate` Task 4).
pub use actuarial_math::common::manifest::OuterLoopSource;

/// Resolve the outer-loop assumption set name per REQ-091.
///
/// Resolution order:
/// 1. **Explicit** — `explicit_bundle_id` is `Some`: validate it
///    resolves through `registry.resolve_basis` (legacy or bundle
///    path); return it as the choice with `basis_name =
///    "best_estimate"`.
/// 2. **Best-estimate default** — the product's `[[valuation_bases]]`
///    contains an entry with `name = "best_estimate"`: return its
///    `assumption_set` bundle id as the choice.
/// 3. **Statutory fallback** — no best_estimate; the product has a
///    `statutory` basis entry: return its assumption_set as the
///    choice with `basis_name = "statutory"`.
/// 4. **Error** — none of the above; the caller is expected to surface
///    a clear validation message.
///
/// Note: this function does *not* fetch the resolved `&BasisAssumptions`
/// itself — the caller picks up the value through the existing
/// `resolve_basis(set, basis_name, issue_date)` API. Keeping the
/// resolution function name-level lets the caller decide whether to
/// short-circuit (e.g., the inspect path doesn't actually need to
/// load the basis, only knowing the chosen id is enough).
pub fn resolve_outer_loop_set(
    explicit_bundle_id: Option<&str>,
    product_bases: &[super::product_config::ValuationBasisConfig],
    registry: &ValuationAssumptionRegistry,
    issue_date: NaiveDate,
) -> ActuarialResult<OuterLoopChoice> {
    // 1. Explicit override
    if let Some(id) = explicit_bundle_id {
        if registry.resolve_bundle(id, issue_date).is_none() {
            return Err(ActuarialError::FlexibleProduct(format!(
                "RunConfig.outer_loop_assumption_bundle = '{}' does not resolve through \
                 the assumption registry at issue date {}. Check that the bundle id \
                 exists and its effective period covers the issue date.",
                id, issue_date
            )));
        }
        return Ok(OuterLoopChoice {
            assumption_set: id.to_string(),
            basis_name: "best_estimate".to_string(),
            source: OuterLoopSource::Explicit,
        });
    }

    // 2. Best-estimate default
    if let Some(b) = product_bases.iter().find(|b| b.name == "best_estimate") {
        return Ok(OuterLoopChoice {
            assumption_set: b.assumption_set_name().to_string(),
            basis_name: "best_estimate".to_string(),
            source: OuterLoopSource::ProductBestEstimate,
        });
    }

    // 3. Statutory fallback
    if let Some(b) = product_bases.iter().find(|b| b.name == "statutory") {
        return Ok(OuterLoopChoice {
            assumption_set: b.assumption_set_name().to_string(),
            basis_name: "statutory".to_string(),
            source: OuterLoopSource::ProductStatutoryFallback,
        });
    }

    // 4. Error
    Err(ActuarialError::FlexibleProduct(
        "Cannot resolve outer-loop assumption set: \
         RunConfig.outer_loop_assumption_bundle is unset and the product has \
         neither a 'best_estimate' nor 'statutory' entry in [[valuation_bases]]. \
         Add an explicit RunConfig.outer_loop_assumption_bundle or one of the \
         expected basis names on the product."
            .to_string(),
    ))
}

/// Per-basis override resolution per REQ-092.
///
/// Returns the bundle id the engine should resolve for `basis_name`,
/// preferring (in order):
/// 1. `overrides[basis_name]` if present;
/// 2. otherwise the product's `[[valuation_bases]]` entry's
///    `assumption_set`.
///
/// When `basis_name` isn't in the product's `[[valuation_bases]]` at
/// all (a programming error from the caller), the function returns the
/// override value if present, otherwise `""` — which resolves to no
/// bundle and surfaces a clear downstream error. The caller is expected
/// to feed the returned string straight into
/// [`ValuationAssumptionRegistry::resolve_basis`].
pub fn resolve_basis_set<'a>(
    basis_name: &str,
    overrides: &'a std::collections::BTreeMap<String, String>,
    product_bases: &'a [super::product_config::ValuationBasisConfig],
) -> &'a str {
    if let Some(v) = overrides.get(basis_name) {
        return v.as_str();
    }
    product_bases
        .iter()
        .find(|b| b.name == basis_name)
        .map(|b| b.assumption_set_name())
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Adjustment config tests ──────────────────────────────────

    #[derive(Deserialize)]
    struct TestAdjDoc {
        #[serde(default)]
        mortality_adjustments: Vec<MortalityAdjustmentConfig>,
        #[serde(default)]
        adjustment_order: AdjustmentOrderConfig,
    }

    #[test]
    fn test_parse_adjustments() {
        let stat: TestAdjDoc = toml::from_str(
            r#"
[[mortality_adjustments]]
name = "Company Experience"
type = "overall_factor"
value = 0.92

[[mortality_adjustments]]
name = "Flat Extra"
type = "additive_constant"
value = 0.0005

[[mortality_adjustments]]
name = "Age Bands"
type = "age_group_factors"
ranges = [[18, 44, 0.85], [45, 64, 0.95], [65, 99, 1.10]]

[[mortality_adjustments]]
name = "Duration Extra"
type = "policy_year_offsets"
offsets = [[1, 0.0025], [2, 0.0025], [3, 0.0015]]
"#,
        )
        .unwrap();
        assert_eq!(stat.mortality_adjustments.len(), 4);

        // Verify they convert to engine types
        for adj_cfg in &stat.mortality_adjustments {
            let _adj = adj_cfg.to_mortality_adjustment().unwrap();
        }
    }

    #[test]
    fn test_adjustment_order_default() {
        let stat: TestAdjDoc = toml::from_str("").unwrap();
        assert_eq!(
            stat.adjustment_order,
            AdjustmentOrderConfig::MultiplicativeFirst
        );
    }

    #[test]
    fn test_adjustment_order_override() {
        let stat: TestAdjDoc = toml::from_str(
            r#"
adjustment_order = "sequential"
"#,
        )
        .unwrap();
        assert_eq!(stat.adjustment_order, AdjustmentOrderConfig::Sequential);
    }

    #[test]
    fn test_overall_factor_missing_value_rejected() {
        let cfg = MortalityAdjustmentConfig {
            name: "bad".to_string(),
            adj_type: AdjustmentTypeConfig::OverallFactor,
            value: None,
            ranges: None,
            offsets: None,
            factors: None,
        };
        assert!(cfg.to_mortality_adjustment().is_err());
    }

    // ── RateTable → MortalityTable conversion test ───────────────

    #[test]
    fn test_rate_table_to_mortality_table() {
        use actuarial_math::common::RateTableBuilder;

        // Build a small 3-age × 2-duration rate table
        let table = RateTableBuilder::new("test_mort")
            .add_dimension("Issue_Age", 30, 32)
            .add_dimension("Duration", 1, 2)
            .build(vec![
                0.001, 0.002, // age 30: dur 1, dur 2
                0.003, 0.004, // age 31: dur 1, dur 2
                0.005, 0.006, // age 32: dur 1, dur 2
            ])
            .unwrap();

        let mort = rate_table_to_mortality_table(&table).unwrap();

        use actuarial_math::mortality::MortalityLookupParams;
        assert_eq!(
            mort.base_rate(&MortalityLookupParams::new(30, 1)),
            Some(0.001)
        );
        assert_eq!(
            mort.base_rate(&MortalityLookupParams::new(32, 2)),
            Some(0.006)
        );
        assert_eq!(
            mort.base_rate(&MortalityLookupParams::new(29, 1)),
            None // below min age
        );
    }

    /// Integration test: load the synthetic ul_standard assumption bundles
    /// and build mortality tables from the closed-form `synth_mort` CSV via
    /// the full pipeline.
    #[test]
    fn test_full_pipeline_from_bundles() {
        use super::super::assumption_bundle::AssumptionBundle;
        use actuarial_math::common::RateTableRegistry;
        use actuarial_math::mortality::MortalityLookupParams;

        let use_cases = crate::test_fixtures::assumptions_dir().join("use-cases");
        let load = |name: &str| -> AssumptionBundle {
            AssumptionBundle::from_file(use_cases.join(format!("ul_standard_{name}_2025Q1.toml")))
                .unwrap()
        };
        let (stat, be, nlg) = (load("statutory"), load("best_estimate"), load("nlg"));

        // Load mortality tables from synthetic CSV
        let registry =
            RateTableRegistry::from_directory(crate::test_fixtures::tables_dir().join("mortality"))
                .unwrap();
        // The valuation mortality set is categorical (sex/smoker-distinct);
        // select a representative class.
        let characteristics = HashMap::from([
            ("Gender".to_string(), "M".to_string()),
            ("Risk_Class".to_string(), "NS".to_string()),
        ]);

        // Statutory carries the §9-style margin adjustments; best_estimate
        // carries the AEA factor; NLG carries none. Build mortality directly
        // from each bundle and assert positive rates.
        let stat_mort = crate::assumption_bundle::build_mortality_from_bundle(
            &stat,
            &registry,
            &characteristics,
        )
        .unwrap();
        let base_rate_35_1 = stat_mort
            .base_table
            .base_rate(&MortalityLookupParams::new(35, 1))
            .unwrap();
        assert!(base_rate_35_1 > 0.0);

        let be_mort =
            crate::assumption_bundle::build_mortality_from_bundle(&be, &registry, &characteristics)
                .unwrap();
        assert!(
            be_mort
                .base_table
                .base_rate(&MortalityLookupParams::new(35, 1))
                .unwrap()
                > 0.0
        );

        assert!(nlg.mortality.adjustments.is_empty());
        let nlg_mort = crate::assumption_bundle::build_mortality_from_bundle(
            &nlg,
            &registry,
            &characteristics,
        )
        .unwrap();
        assert!(
            nlg_mort
                .base_table
                .base_rate(&MortalityLookupParams::new(35, 1))
                .unwrap()
                > 0.0
        );
    }

    /// Full integrated pipeline test: TOML files → assumption registry → resolve →
    /// build mortality per basis → build product → run projection with inner loop
    /// reserves → verify reserve values are sensible.
    #[test]
    fn test_integrated_pipeline_toml_to_reserves() {
        use crate::product_config::{InnerLoopBasis, PolicyInputs, ProductConfigFile};
        use crate::{
            FlexibleAssumptions, FlexibleProductEngine, InnerLoopConfig, InnerLoopFrequency,
            ProjectionBasis,
        };

        // ── Load synthetic fixture files ────────────────────────────
        let product_path = crate::test_fixtures::products_dir().join("ul_standard.toml");
        let mut config = ProductConfigFile::from_file(&product_path).unwrap();
        let method_lib = crate::test_fixtures::method_library();
        config
            .hydrate_with_library(&method_lib)
            .expect("Failed to hydrate method library");

        let registry = crate::test_fixtures::rate_table_registry();
        let assumption_registry = crate::test_fixtures::assumption_registry();

        // ── Build product from TOML + registry ──────────────────────
        let issue_age = 35u32;
        let face_amount = 500_000.0;
        let target_premium = 5_000.0;

        let product = config
            .build_with_registry(
                PolicyInputs {
                    issue_age,
                    face_amount,
                    target_premium,
                    db_option: None,
                    premium_mode: Some(1), // annual
                    characteristics: HashMap::from([
                        ("Gender".into(), "M".into()),
                        ("Risk_Class".into(), "NS".into()),
                    ]),
                },
                &registry,
            )
            .expect("Failed to build product");

        // ── Resolve assumptions for this policy (per-basis bundles) ──
        let issue_date = chrono::NaiveDate::from_ymd_opt(2025, 3, 1).unwrap();

        // ── Build per-basis mortality from the pipeline ──────────────
        // Valuation mortality selects per class when the table is categorical.
        let characteristics = HashMap::from([
            ("Gender".to_string(), "M".to_string()),
            ("Risk_Class".to_string(), "NS".to_string()),
        ]);
        let inner_bases: Vec<_> = config.inner_loop_bases().collect();
        let inner_mortalities: Vec<_> = inner_bases
            .iter()
            .map(|basis_cfg| {
                let bundle = assumption_registry
                    .resolve_bundle(basis_cfg.assumption_set_name(), issue_date)
                    .unwrap_or_else(|| panic!("No bundle for basis '{}'", basis_cfg.name));
                crate::assumption_bundle::build_mortality_from_bundle(
                    bundle,
                    &registry,
                    &characteristics,
                )
                .unwrap_or_else(|e| panic!("Mortality for '{}': {}", basis_cfg.name, e))
            })
            .collect();

        // ── Build InnerLoopConfig ───────────────────────────────────
        let coi_name = product
            .resolved_table("coi", ProjectionBasis::Current)
            .expect("No COI table");
        let coi_table = registry
            .resolve_with_characteristics(coi_name, &product.characteristics)
            .expect("Failed to resolve COI");

        let max_months = 50 * 12;
        let outer_credited_rate = 0.045;

        // Phase 9.7 — Pre-resolve aux mortalities (alt-min, prescribed)
        // per basis using the shared aux_resolver helper, then attach
        // them to each valuation via the Phase 9.6 builder methods so
        // recipe-driven dispatch can route end-to-end.
        use crate::aux_resolver::resolve_basis_aux_from_recipe;
        let aux_data: Vec<_> = inner_bases
            .iter()
            .map(|bc| {
                resolve_basis_aux_from_recipe(
                    bc,
                    &config.valuation_bases,
                    issue_date,
                    &assumption_registry,
                    &registry,
                    &characteristics,
                    outer_credited_rate,
                    config.product.guaranteed_interest_rate,
                )
                .expect("Aux resolution failed for basis")
            })
            .collect();

        let valuations: Vec<_> = inner_bases
            .iter()
            .zip(inner_mortalities.iter())
            .zip(aux_data.iter())
            .filter_map(|((basis_cfg, mort), aux)| {
                let bundle = assumption_registry
                    .resolve_bundle(basis_cfg.assumption_set_name(), issue_date)?;
                let (cr, proj_basis) = match basis_cfg.projection_basis_resolved() {
                    InnerLoopBasis::Guaranteed => (
                        config.product.guaranteed_interest_rate,
                        ProjectionBasis::Guaranteed,
                    ),
                    InnerLoopBasis::Current => (outer_credited_rate, ProjectionBasis::Current),
                };
                let assumptions = FlexibleAssumptions::new(mort, cr)
                    .with_coi_table(coi_table)
                    .with_max_months(max_months)
                    .with_projection_basis(proj_basis)
                    .with_discount_rate(bundle.discount_rate());
                let mut valuation = basis_cfg.to_inner_loop_valuation(assumptions)?;
                if let Some((alt_mort, alt_cr, alt_dr)) = aux.alt_min.as_ref() {
                    let alt = FlexibleAssumptions::new(alt_mort, *alt_cr)
                        .with_coi_table(coi_table)
                        .with_max_months(max_months)
                        .with_projection_basis(proj_basis)
                        .with_discount_rate(*alt_dr);
                    valuation = valuation.with_alt_min_assumptions(alt);
                }
                if let Some((presc_mort, presc_cr, presc_dr)) = aux.prescribed.as_ref() {
                    let presc = FlexibleAssumptions::new(presc_mort, *presc_cr)
                        .with_coi_table(coi_table)
                        .with_max_months(max_months)
                        .with_projection_basis(proj_basis)
                        .with_discount_rate(*presc_dr);
                    valuation = valuation.with_prescribed_assumptions(presc);
                }
                Some(valuation)
            })
            .collect();

        assert!(
            !valuations.is_empty(),
            "No inner loop valuations built — check TOML config"
        );
        let basis_names: Vec<&str> = valuations.iter().map(|v| v.basis_name.as_str()).collect();
        println!("  Inner loop bases: {:?}", basis_names);

        let inner_config = InnerLoopConfig {
            valuations,
            frequency: InnerLoopFrequency::Annual,
            stochastic: None,
        };

        // ── Run projection with reserves ────────────────────────────
        let outer_assumptions =
            FlexibleAssumptions::new(&inner_mortalities[0], outer_credited_rate)
                .with_coi_table(coi_table)
                .with_max_months(max_months)
                .with_projection_basis(ProjectionBasis::Current);

        let engine = FlexibleProductEngine::new();
        let mut projection = engine
            .project_ul_with_reserves(&product, &outer_assumptions, target_premium, &inner_config)
            .expect("Projection with reserves failed");

        // Apply derived bases (e.g., tax = 0.925 × statutory)
        for period in &mut projection.periods {
            config.apply_derived_reserves(&mut period.reserves);
        }

        // ── Verify reserves ─────────────────────────────────────────
        assert!(
            projection.num_months() > 12,
            "Projection too short: {} months",
            projection.num_months()
        );

        // Check year 1 (month 12) reserves exist for all TOML-defined bases
        let m12 = &projection.periods[11];
        assert_eq!(m12.month, 12);

        // Statutory: PV(benefits) - PV(premiums), paid-up, floor at 0
        let stat_reserve = m12.reserves.get("statutory");
        assert!(
            stat_reserve.is_some(),
            "Statutory reserve missing at month 12"
        );
        let stat_val = *stat_reserve.unwrap();
        assert!(
            stat_val >= 0.0,
            "Statutory reserve should be >= 0 (floor_at_zero), got {}",
            stat_val
        );

        // Tax: derived from statutory (0.925×)
        let tax_reserve = m12.reserves.get("tax");
        assert!(tax_reserve.is_some(), "Tax reserve missing at month 12");
        let tax_val = *tax_reserve.unwrap();
        let expected_tax = stat_val * 0.925;
        assert!(
            (tax_val - expected_tax).abs() < 0.01,
            "Tax reserve should be 0.925 × statutory: expected {:.2}, got {:.2}",
            expected_tax,
            tax_val
        );

        // Best estimate: PV(benefits) - PV(premiums), premiums continue, no floor
        let be_reserve = m12.reserves.get("best_estimate");
        assert!(
            be_reserve.is_some(),
            "Best estimate reserve missing at month 12"
        );
        // Best estimate can be negative (expected future profitability)
        let be_val = *be_reserve.unwrap();

        // guaranteed_gpv: PV(benefits) - PV(premiums) on the guaranteed basis, floor at 0
        let nlg_reserve = m12.reserves.get("guaranteed_gpv");
        assert!(
            nlg_reserve.is_some(),
            "guaranteed_gpv reserve missing at month 12"
        );
        let nlg_val = *nlg_reserve.unwrap();
        assert!(
            nlg_val >= 0.0,
            "guaranteed_gpv reserve should be >= 0 (floor_at_zero), got {}",
            nlg_val
        );

        // Reserves should grow over time (check year 3 > year 1 for statutory)
        let m36 = &projection.periods[35];
        let stat_y3 = m36.reserves.get("statutory").copied().unwrap_or(0.0);
        assert!(
            stat_y3 > stat_val,
            "Statutory reserve should grow: year1={:.2}, year3={:.2}",
            stat_val,
            stat_y3
        );

        // Verify tax tracks statutory at all annual points
        for period in &projection.periods {
            if period.month % 12 == 0
                && let (Some(&s), Some(&t)) =
                    (period.reserves.get("statutory"), period.reserves.get("tax"))
            {
                let expected = s * 0.925;
                assert!(
                    (t - expected).abs() < 0.01,
                    "Tax/statutory mismatch at month {}: stat={:.2}, tax={:.2}, expected={:.2}",
                    period.month,
                    s,
                    t,
                    expected
                );
            }
        }

        println!("  Year 1 reserves:");
        println!("    Statutory:     {:.2}", stat_val);
        println!("    Tax (0.925×):  {:.2}", tax_val);
        println!("    Best Estimate: {:.2}", be_val);
        println!("    NLG:           {:.2}", nlg_val);

        let m_last_annual = projection
            .periods
            .iter()
            .rev()
            .find(|p| p.month % 12 == 0 && !p.reserves.is_empty());
        if let Some(last) = m_last_annual {
            println!("  Last annual reserves (month {}):", last.month);
            for (name, val) in &last.reserves {
                println!("    {}: {:.2}", name, val);
            }
        }
    }

    // ════════════════════════════════════════════════════════════════
    //  Bundle registry loading + resolution
    // ════════════════════════════════════════════════════════════════

    const BUNDLE_TOML: &str = r#"
bundle_id       = "step1_demo_bundle"
effective_start = "2025-01-01"

[discount]
rate = 0.045

[inflation]
mode = "Flat"
rate = 0.025

[mortality]
table = "2024_cso"
"#;

    const BUNDLE_TWO_TOML: &str = r#"
bundle_id       = "step1_demo_bundle_two"
effective_start = "2025-01-01"

[discount]
rate = 0.0425

[inflation]
mode = "Flat"
rate = 0.025

[mortality]
table = "2024_cso"
"#;

    fn write_bundle_dir(files: &[(&str, &str)]) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().expect("create tempdir");
        for (name, contents) in files {
            std::fs::write(tmp.path().join(name), contents).unwrap();
        }
        tmp
    }

    #[test]
    fn loader_loads_multiple_bundles() {
        let tmp = write_bundle_dir(&[
            ("bundle_one.toml", BUNDLE_TOML),
            ("bundle_two.toml", BUNDLE_TWO_TOML),
        ]);
        let mut registry = ValuationAssumptionRegistry::new();
        registry
            .load_directory(tmp.path(), AssumptionSource::Production)
            .unwrap();

        assert_eq!(registry.bundle_count(), 2);
        assert!(!registry.is_empty());
        assert_eq!(
            registry.bundle_ids(),
            vec!["step1_demo_bundle", "step1_demo_bundle_two"]
        );
    }

    #[test]
    fn loader_recurses_into_subdirectories() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("use-cases");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(tmp.path().join("bundle.toml"), BUNDLE_TOML).unwrap();
        std::fs::write(sub.join("bundle_two.toml"), BUNDLE_TWO_TOML).unwrap();

        let mut registry = ValuationAssumptionRegistry::new();
        registry
            .load_directory(tmp.path(), AssumptionSource::Production)
            .unwrap();

        assert_eq!(registry.bundle_count(), 2);
    }

    #[test]
    fn resolve_bundle_returns_native_when_loaded() {
        let tmp = write_bundle_dir(&[("bundle_one.toml", BUNDLE_TOML)]);
        let mut registry = ValuationAssumptionRegistry::new();
        registry
            .load_directory(tmp.path(), AssumptionSource::Production)
            .unwrap();

        let resolved = registry
            .resolve_bundle(
                "step1_demo_bundle",
                NaiveDate::from_ymd_opt(2025, 6, 1).unwrap(),
            )
            .expect("native bundle should resolve");
        assert_eq!(resolved.discount.scalar_rate(), 0.045);
    }

    #[test]
    fn resolve_bundle_local_overrides_production() {
        // Same bundle_id in two source directories — local wins.
        let prod = write_bundle_dir(&[(
            "bundle.toml",
            r#"
bundle_id       = "overlap_demo"
effective_start = "2025-01-01"

[discount]
rate = 0.040

[inflation]
mode = "Flat"
rate = 0.025

[mortality]
table = "2024_cso"
"#,
        )]);
        let local = write_bundle_dir(&[(
            "bundle.toml",
            r#"
bundle_id       = "overlap_demo"
effective_start = "2025-01-01"

[discount]
rate = 0.055

[inflation]
mode = "Flat"
rate = 0.025

[mortality]
table = "2024_cso"
"#,
        )]);
        let mut registry = ValuationAssumptionRegistry::new();
        registry
            .load_directory(prod.path(), AssumptionSource::Production)
            .unwrap();
        registry
            .load_directory(local.path(), AssumptionSource::Local)
            .unwrap();

        let resolved = registry
            .resolve_bundle("overlap_demo", NaiveDate::from_ymd_opt(2025, 6, 1).unwrap())
            .unwrap();
        assert_eq!(resolved.discount.scalar_rate(), 0.055);
    }

    /// Loads the real `data/assumptions/` directory and asserts the four
    /// `ul_standard_*_2025Q1` bundles resolve as native bundles with the
    /// expected discount rates.
    #[test]
    fn real_data_dir_loads_ul_standard_bundles() {
        let assumptions_dir = crate::test_fixtures::assumptions_dir();
        let mut registry = ValuationAssumptionRegistry::new();
        registry
            .load_directory(&assumptions_dir, AssumptionSource::Production)
            .expect("load_directory should load the bundle files");

        // Expected per-basis discount rates (from the migrated bundles).
        for (bundle_id, expected_rate) in [
            ("ul_standard_statutory_2025Q1", 0.0425),
            ("ul_standard_best_estimate_2025Q1", 0.045),
            ("ul_standard_guaranteed_gpv_2025Q1", 0.04),
        ] {
            let resolved = registry
                .resolve_bundle(bundle_id, NaiveDate::from_ymd_opt(2025, 6, 1).unwrap())
                .unwrap_or_else(|| {
                    panic!("bundle '{}' must resolve from the real data dir", bundle_id)
                });
            assert!(
                (resolved.discount.scalar_rate() - expected_rate).abs() < 1e-12,
                "discount rate mismatch on '{}'",
                bundle_id
            );
        }
    }

    /// Every bundle that an expense-carrying reserve resolves must state an
    /// inflation mode the engine can actually resolve.
    ///
    /// `spec/reserve-expenses` PR-1 made the inner loop compute expenses, which
    /// made it call `expenses::inflation_factor`. `vm20_statutory_2025Q1`
    /// declares `mode = "Scenario"`, which that function refuses by design — no
    /// scenario set in this repo emits CPI and `InflationMode::Scenario` has no
    /// consumer. The whole VM-20 leg stopped computing on `ul_maturity_demo`:
    /// three of six bases produced no rows and the run still reported
    /// `status: completed`.
    ///
    /// This asserts the precondition rather than the reserve, because it is the
    /// precondition that broke and it is checkable without a dispatch.
    ///
    /// **Un-ignored 2026-09-17** when `spec/scenario-expense-inflation` made
    /// `Scenario` resolvable: a bundle's `real_rate` now gives the CPI path a
    /// spread to be built from, and the series is resolved per firing. All
    /// three modes are accepted, so what this still catches is a **fourth**
    /// mode added without a resolver — the shape of the original defect.
    #[test]
    fn a_bundle_with_expense_rows_states_a_resolvable_inflation_mode() {
        use crate::assumption_bundle::InflationMode;

        let mut registry = ValuationAssumptionRegistry::new();
        for assumptions_dir in [
            crate::test_fixtures::starter_data_dir().join("assumptions"),
            crate::test_fixtures::assumptions_dir(),
        ] {
            registry
                .load_directory(&assumptions_dir, AssumptionSource::Production)
                .expect("load_directory should load the bundle files");
        }

        let mut checked = 0usize;
        let mut offenders: Vec<String> = Vec::new();
        let ids: Vec<String> = registry
            .bundle_ids()
            .into_iter()
            .map(str::to_string)
            .collect();
        for id in ids {
            let Some(b) =
                registry.resolve_bundle(&id, NaiveDate::from_ymd_opt(2025, 6, 1).unwrap())
            else {
                continue;
            };
            if b.expenses.categories.is_empty() {
                continue; // no categories, so nothing inflates and the mode is unread
            }
            checked += 1;
            // Actually resolve it, rather than pattern-matching the enum: a
            // mode is "resolvable" only if a factor comes out. `Flat` and
            // `Vector` resolve from the config alone; `Scenario` resolves per
            // firing from a rate path, so what is checkable here is that it
            // carries the `real_rate` the spread is taken over.
            match b.inflation.mode {
                InflationMode::Flat | InflationMode::Vector => {
                    if let Err(e) = crate::expenses::inflation_factor(&b.inflation, 13) {
                        offenders.push(format!("{id}: {e}"));
                    }
                }
                InflationMode::Scenario => {
                    let flat_year = vec![0.04_f64; 13];
                    if let Err(e) =
                        crate::expenses::scenario_inflation_series(&b.inflation, &flat_year)
                    {
                        offenders.push(format!("{id}: {e}"));
                    }
                }
            }
        }
        assert!(
            checked >= 4,
            "expected at least 4 expense-carrying bundles, found {checked}"
        );
        assert!(
            offenders.is_empty(),
            "these bundles carry expense rows but state an inflation assumption the engine \
             cannot resolve — a reserve that reads their rows fails every month and \
             produces no basis at all: {offenders:?}"
        );
    }

    // ════════════════════════════════════════════════════════════════
    //  Outer-loop bundle resolution: assumption-bundle Step 5
    // ════════════════════════════════════════════════════════════════

    use super::super::product_config::ValuationBasisConfig;

    /// Build a default `ValuationBasisConfig` with just `name` and
    /// `assumption_set` set — enough for outer-loop resolution tests.
    fn basis(name: &str, assumption_set: Option<&str>) -> ValuationBasisConfig {
        ValuationBasisConfig {
            name: name.to_string(),
            method: Some("placeholder_method".to_string()),
            edition: None,
            assumption_set: assumption_set.map(String::from),
            tax_multiplier: None,
            derived_from: None,
            company_expense: None,
            recipe: None,
            hydrated: false,
        }
    }

    #[test]
    fn outer_loop_explicit_override_wins() {
        let tmp = write_bundle_dir(&[("bundle_one.toml", BUNDLE_TOML)]);
        let mut registry = ValuationAssumptionRegistry::new();
        registry
            .load_directory(tmp.path(), AssumptionSource::Production)
            .unwrap();

        let bases = vec![
            basis("statutory", Some("step1_demo_bundle")),
            basis("best_estimate", Some("step1_demo_bundle")),
        ];

        let choice = resolve_outer_loop_set(
            Some("step1_demo_bundle"),
            &bases,
            &registry,
            NaiveDate::from_ymd_opt(2025, 6, 1).unwrap(),
        )
        .unwrap();
        assert_eq!(choice.assumption_set, "step1_demo_bundle");
        assert_eq!(choice.basis_name, "best_estimate");
        assert_eq!(choice.source, OuterLoopSource::Explicit);
    }

    #[test]
    fn outer_loop_explicit_override_unresolvable_errors() {
        let tmp = write_bundle_dir(&[("bundle_one.toml", BUNDLE_TOML)]);
        let mut registry = ValuationAssumptionRegistry::new();
        registry
            .load_directory(tmp.path(), AssumptionSource::Production)
            .unwrap();

        let bases = vec![basis("statutory", Some("step1_demo_bundle"))];

        let err = resolve_outer_loop_set(
            Some("no_such_bundle_anywhere"),
            &bases,
            &registry,
            NaiveDate::from_ymd_opt(2025, 6, 1).unwrap(),
        )
        .unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("no_such_bundle_anywhere"), "got: {msg}");
        assert!(msg.contains("does not resolve"), "got: {msg}");
    }

    #[test]
    fn outer_loop_defaults_to_product_best_estimate() {
        let tmp = write_bundle_dir(&[("bundle_one.toml", BUNDLE_TOML)]);
        let mut registry = ValuationAssumptionRegistry::new();
        registry
            .load_directory(tmp.path(), AssumptionSource::Production)
            .unwrap();

        let bases = vec![
            basis("statutory", Some("step1_demo_bundle")),
            basis("best_estimate", Some("step1_demo_bundle")),
        ];

        let choice = resolve_outer_loop_set(
            None,
            &bases,
            &registry,
            NaiveDate::from_ymd_opt(2025, 6, 1).unwrap(),
        )
        .unwrap();
        assert_eq!(choice.assumption_set, "step1_demo_bundle");
        assert_eq!(choice.basis_name, "best_estimate");
        assert_eq!(choice.source, OuterLoopSource::ProductBestEstimate);
    }

    #[test]
    fn outer_loop_falls_back_to_statutory_when_no_best_estimate() {
        let tmp = write_bundle_dir(&[("bundle_one.toml", BUNDLE_TOML)]);
        let mut registry = ValuationAssumptionRegistry::new();
        registry
            .load_directory(tmp.path(), AssumptionSource::Production)
            .unwrap();

        let bases = vec![basis("statutory", Some("step1_demo_bundle"))];

        let choice = resolve_outer_loop_set(
            None,
            &bases,
            &registry,
            NaiveDate::from_ymd_opt(2025, 6, 1).unwrap(),
        )
        .unwrap();
        assert_eq!(choice.assumption_set, "step1_demo_bundle");
        assert_eq!(choice.basis_name, "statutory");
        assert_eq!(choice.source, OuterLoopSource::ProductStatutoryFallback);
    }

    #[test]
    fn outer_loop_errors_when_neither_basis_present() {
        let tmp = write_bundle_dir(&[("bundle_one.toml", BUNDLE_TOML)]);
        let mut registry = ValuationAssumptionRegistry::new();
        registry
            .load_directory(tmp.path(), AssumptionSource::Production)
            .unwrap();

        let bases = vec![basis("guaranteed_gpv", Some("step1_demo_bundle"))];

        let err = resolve_outer_loop_set(
            None,
            &bases,
            &registry,
            NaiveDate::from_ymd_opt(2025, 6, 1).unwrap(),
        )
        .unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("neither a 'best_estimate' nor 'statutory'"),
            "got: {msg}"
        );
    }

    // ── basis_overrides (REQ-092) ─────────────────────────────────

    #[test]
    fn basis_override_takes_precedence_over_product_default() {
        let mut overrides = std::collections::BTreeMap::new();
        overrides.insert("statutory".to_string(), "vm20_q1_override".to_string());

        let bases = vec![
            basis("statutory", Some("ul_standard_statutory_2025Q1")),
            basis("best_estimate", Some("ul_standard_best_estimate_2025Q1")),
        ];

        let set = resolve_basis_set("statutory", &overrides, &bases);
        assert_eq!(set, "vm20_q1_override");
    }

    #[test]
    fn basis_no_override_uses_product_default() {
        let overrides = std::collections::BTreeMap::new();

        let bases = vec![
            basis("statutory", Some("ul_standard_statutory_2025Q1")),
            basis("best_estimate", Some("ul_standard_best_estimate_2025Q1")),
        ];

        let set = resolve_basis_set("best_estimate", &overrides, &bases);
        assert_eq!(set, "ul_standard_best_estimate_2025Q1");
    }

    #[test]
    fn basis_unknown_returns_empty() {
        let overrides = std::collections::BTreeMap::new();
        let bases: Vec<ValuationBasisConfig> = Vec::new();

        // No matching basis and no override → empty string (resolves to no
        // bundle, surfacing a clear downstream error).
        let set = resolve_basis_set("any_basis", &overrides, &bases);
        assert_eq!(set, "");
    }

    // xxx-axxx (T-470, REQ-452): policy_year_factors TOML exposure.
    #[test]
    fn policy_year_factors_toml_builds_engine_adjustment() {
        let cfg: MortalityAdjustmentConfig = toml::from_str(
            r#"
name = "Regulation XXX X-Factor"
type = "policy_year_factors"
factors = [[1, 0.35], [2, 0.5]]
"#,
        )
        .unwrap();
        let adj = cfg.to_mortality_adjustment().unwrap();
        match &adj.adjustment_type {
            actuarial_math::mortality::AdjustmentType::PolicyYearFactors(map) => {
                assert_eq!(map.get(&1), Some(&0.35));
                assert_eq!(map.get(&2), Some(&0.5));
            }
            other => panic!("expected PolicyYearFactors, got {other:?}"),
        }

        // Missing `factors` errors in the house style.
        let bad: MortalityAdjustmentConfig = toml::from_str(
            r#"
name = "broken"
type = "policy_year_factors"
"#,
        )
        .unwrap();
        let err = bad.to_mortality_adjustment().unwrap_err().to_string();
        assert!(
            err.contains("policy_year_factors requires a 'factors' field"),
            "{err}"
        );
    }
}

/// The declaration half of `spec/generational-mortality-improvement` (FR-5,
/// acceptance 5 and 7): a bundle names a scale, the resolver finds it,
/// builds it and attaches it — or refuses, naming the scale.
#[cfg(test)]
mod improvement_declaration_tests {
    use super::*;
    use crate::assumption_bundle::AssumptionBundle;
    use actuarial_math::common::RateTableRegistry;
    use actuarial_math::mortality::{MortalityLookupParams, get_effective_mortality_rate};

    /// The annuitant classes are categorical by sex; the scale is too.
    fn male() -> HashMap<String, String> {
        HashMap::from([
            ("Gender".to_string(), "M".to_string()),
            ("Risk_Class".to_string(), "NS".to_string()),
        ])
    }

    fn synthetic_registry() -> RateTableRegistry {
        use actuarial_math::common::{RateTableBuilder, RateTableSet};

        let insert_male_ns = |reg: &mut RateTableRegistry, name: &str, table| {
            let mut set =
                RateTableSet::new(name, vec!["Gender".to_string(), "Risk_Class".to_string()]);
            set.insert(vec!["M".to_string(), "NS".to_string()], table);
            reg.insert(name, set);
        };

        let synth_base_q = |attained: u32| -> f64 {
            let x = attained as f64;
            (0.0005 + 0.000025 * x * x / 10.0).min(0.40)
        };
        let synth_s1d = |age: u32| -> f64 {
            if age <= 85 {
                0.015
            } else if age < 105 {
                0.015 * (105 - age) as f64 / 20.0
            } else {
                0.0
            }
        };

        let mut base = RateTableBuilder::new("synth_annuitant_base")
            .add_dimension("Issue_Age", 0, 120)
            .add_dimension("Duration", 1, 50)
            .build_with_fill(0.0)
            .unwrap();
        let mut static_2026 = RateTableBuilder::new("synth_annuitant_static_2026")
            .add_dimension("Issue_Age", 0, 120)
            .add_dimension("Duration", 1, 50)
            .build_with_fill(0.0)
            .unwrap();
        for issue_age in 0..=120u32 {
            for duration in 1..=50u32 {
                let attained = issue_age + duration - 1;
                let q = synth_base_q(attained);
                base.set(&[issue_age, duration], q).unwrap();
                let q_2026 = q * (1.0 - synth_s1d(attained.min(105))).powi(14);
                static_2026.set(&[issue_age, duration], q_2026).unwrap();
            }
        }

        let mut scale_1d = RateTableBuilder::new("synth_scale_1d")
            .add_dimension("Age", 0, 105)
            .build_with_fill(0.0)
            .unwrap();
        for age in 0..=105u32 {
            scale_1d.set(&[age], synth_s1d(age)).unwrap();
        }

        let mut scale_2d = RateTableBuilder::new("synth_scale_2d")
            .add_dimension("Age", 20, 120)
            .add_dimension("Year", 1951, 2030)
            .build_with_fill(0.0)
            .unwrap();
        for age in 20..=120u32 {
            for year in 1951..=2030u32 {
                let s = if age < 120 {
                    0.01 + 0.00005 * (year - 1951) as f64
                } else {
                    0.0
                };
                scale_2d.set(&[age, year], s).unwrap();
            }
        }

        let mut reg = RateTableRegistry::new();
        insert_male_ns(&mut reg, "synth_annuitant_base", base);
        insert_male_ns(&mut reg, "synth_annuitant_static_2026", static_2026);
        insert_male_ns(&mut reg, "synth_scale_1d", scale_1d);
        insert_male_ns(&mut reg, "synth_scale_2d", scale_2d);
        reg
    }

    fn bundle(mortality: &str) -> AssumptionBundle {
        AssumptionBundle::from_toml(&format!(
            r#"
bundle_id       = "improvement_test"
effective_start = "2025-01-01"
[discount]
rate = 0.04
[inflation]
mode = "Flat"
rate = 0.0
[mortality]
{mortality}
"#
        ))
        .expect("bundle parses")
    }

    /// A declared scale reaches the built set, and the rate it produces is
    /// the base rate times the scale's cumulative factor.
    #[test]
    fn a_declared_scale_is_resolved_and_applied() {
        let reg = synthetic_registry();
        let b = bundle(
            r#"table = "synth_annuitant_base"
improvement = { scale = "synth_scale_1d", base_year = 2012 }"#,
        );
        let set = crate::assumption_bundle::build_mortality_from_bundle(&b, &reg, &male()).unwrap();
        let scale = set.improvement.as_ref().expect("the scale is attached");
        assert_eq!(scale.name, "synth_scale_1d");
        assert_eq!(scale.base_year, 2012);

        // Issue age 65, duration 1, in 2026: the base rate times F(65, 2026).
        let base = set
            .base_table
            .base_rate(&MortalityLookupParams::new(65, 1))
            .unwrap();
        let improved = get_effective_mortality_rate(&set, None, 65, 1, Some(2026)).unwrap();
        assert!((improved - base * scale.factor(65, 2026)).abs() < 1e-15);
        assert!(
            improved < base,
            "scale improves mortality after the base year"
        );
    }

    /// Acceptance 5: the static table and the generational declaration agree
    /// at the year the static table was projected to, and diverge after it —
    /// the generational rates lower, because improvement keeps running.
    #[test]
    fn the_static_table_equals_the_generational_one_in_its_own_year() {
        let reg = synthetic_registry();
        let generational = crate::assumption_bundle::build_mortality_from_bundle(
            &bundle(
                r#"table = "synth_annuitant_base"
improvement = { scale = "synth_scale_1d", base_year = 2012 }"#,
            ),
            &reg,
            &male(),
        )
        .unwrap();
        let static_2026 = crate::assumption_bundle::build_mortality_from_bundle(
            &bundle(r#"table = "synth_annuitant_static_2026""#),
            &reg,
            &male(),
        )
        .unwrap();

        // A policy issued in 2026, duration 1: both tables are stated as of
        // 2026, so they agree to the static table's rounding.
        let gen_1 = get_effective_mortality_rate(&generational, None, 65, 1, Some(2026)).unwrap();
        let sta_1 = get_effective_mortality_rate(&static_2026, None, 65, 1, None).unwrap();
        assert!(
            (gen_1 - sta_1).abs() < 1e-9,
            "month one: generational {gen_1} vs static {sta_1}"
        );

        // Duration 11 — calendar year 2036 — the static table holds 2026's
        // improvement and the generational one has had ten more years of it.
        let gen_11 = get_effective_mortality_rate(&generational, None, 65, 11, Some(2036)).unwrap();
        let sta_11 = get_effective_mortality_rate(&static_2026, None, 65, 11, None).unwrap();
        assert!(
            gen_11 < sta_11,
            "duration 11: generational {gen_11} should be below static {sta_11}"
        );
    }

    /// The two-dimensional shape loads and cumulates by calendar year.
    #[test]
    fn the_two_dimensional_scale_loads() {
        let reg = synthetic_registry();
        let table = reg
            .resolve_with_characteristics("synth_scale_2d", &male())
            .expect("synth_scale_2d is in the registry");
        let cfg = ImprovementConfig {
            scale: "synth_scale_2d".to_string(),
            base_year: 2014,
        };
        let scale = improvement_scale_from_rate_table(&cfg, table).unwrap();
        assert_eq!(scale.age_range(), (20, 120));
        assert_eq!(scale.factor(70, 2014), 1.0);
        let one_year = 1.0 - table.get(&[70, 2014]).unwrap();
        assert!((scale.factor(70, 2015) - one_year).abs() < 1e-15);
    }

    /// FR-5's two refusals, each naming the scale.
    #[test]
    fn a_scale_that_does_not_fit_is_refused() {
        let reg = synthetic_registry();

        // A scale the registry does not hold.
        let err = crate::assumption_bundle::build_mortality_from_bundle(
            &bundle(
                r#"table = "synth_annuitant_base"
improvement = { scale = "scale_zz", base_year = 2012 }"#,
            ),
            &reg,
            &male(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("scale_zz"), "{err}");

        // A two-dimensional scale whose published years exclude the base year.
        let err = crate::assumption_bundle::build_mortality_from_bundle(
            &bundle(
                r#"table = "synth_annuitant_base"
improvement = { scale = "synth_scale_2d", base_year = 1900 }"#,
            ),
            &reg,
            &male(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("1900") && err.contains("synth_scale_2d"),
            "{err}"
        );
    }

    /// A scale narrower than the table it improves holds at BOTH ends: the
    /// nearest published age's rate, which is how a pension scale published
    /// from age 20 serves a table that starts at issue age 0.
    #[test]
    fn a_scale_narrower_than_the_table_holds_at_both_ends() {
        let reg = synthetic_registry();
        let set = crate::assumption_bundle::build_mortality_from_bundle(
            &bundle(
                r#"table = "synth_annuitant_base"
improvement = { scale = "synth_scale_2d", base_year = 2014 }"#,
            ),
            &reg,
            &male(),
        )
        .expect("2D scale pairs with a table that starts below its first age");
        let scale = set.improvement.as_ref().unwrap();
        assert_eq!(scale.age_range(), (20, 120));

        // Below the first published age, and above the last, the nearest
        // published age's factor.
        assert_eq!(scale.factor(5, 2030), scale.factor(20, 2030));
        assert_eq!(scale.factor(130, 2030), scale.factor(120, 2030));
        // A real factor, not a silent 1.0: a young life is improved on the
        // youngest published rate.
        assert_ne!(scale.factor(5, 2030), 1.0);
    }

    /// The narrow pairing is warned about once, not once per affinity cell,
    /// and the warning is keyed by the pairing rather than latched globally.
    #[test]
    fn a_narrow_scale_is_warned_about_once_per_pairing() {
        let reg = synthetic_registry();
        reset_narrow_scale_warnings_for_tests();

        let narrow = bundle(
            r#"table = "synth_annuitant_base"
improvement = { scale = "synth_scale_2d", base_year = 2014 }"#,
        );
        let table_name = reg
            .resolve_with_characteristics("synth_annuitant_base", &male())
            .unwrap()
            .name
            .clone();

        // The first build of this pairing claims the warning; the second —
        // the hundred-and-twenty-second affinity cell — does not.
        crate::assumption_bundle::build_mortality_from_bundle(&narrow, &reg, &male()).unwrap();
        assert!(
            !first_narrow_pairing("synth_scale_2d", &table_name),
            "the build should have claimed the warning for this pairing"
        );
        crate::assumption_bundle::build_mortality_from_bundle(&narrow, &reg, &male()).unwrap();
        assert!(!first_narrow_pairing("synth_scale_2d", &table_name));

        // A different pairing is a different line, not silence.
        assert!(first_narrow_pairing("synth_scale_2d", "some_other_table"));

        // A scale that reaches the table's first age claims nothing: the 1D
        // scale starts at age 0 and the annuitant table starts there.
        reset_narrow_scale_warnings_for_tests();
        crate::assumption_bundle::build_mortality_from_bundle(
            &bundle(
                r#"table = "synth_annuitant_base"
improvement = { scale = "synth_scale_1d", base_year = 2012 }"#,
            ),
            &reg,
            &male(),
        )
        .unwrap();
        assert!(
            first_narrow_pairing("synth_scale_1d", &table_name),
            "a scale covering the table's ages should not have warned"
        );
        reset_narrow_scale_warnings_for_tests();
    }

    /// FR-8: a bundle that declares no scale builds the set it always did.
    #[test]
    fn no_declaration_attaches_nothing() {
        let reg = synthetic_registry();
        let set = crate::assumption_bundle::build_mortality_from_bundle(
            &bundle(r#"table = "synth_annuitant_base""#),
            &reg,
            &male(),
        )
        .unwrap();
        assert!(set.improvement.is_none());
    }
}
