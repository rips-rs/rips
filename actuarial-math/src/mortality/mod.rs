//! Mortality rate handling for actuarial calculations
//!
//! This module provides a flexible system for handling mortality assumptions
//! across different valuation contexts (statutory, GAAP, pricing, etc.).
//!
//! # Storage Architecture
//!
//! The module implements a two-tier storage pattern:
//!
//! ## Construction Phase (HashMap-based)
//! - Used during table import, building, and transformation
//! - Improvement scales use `HashMap<u32, f64>` or `HashMap<(u32, u32), f64>`
//! - Provides flexibility for sparse data and complex manipulations
//! - Not optimized for high-frequency lookups
//!
//! ## Production Phase (Dense arrays)
//! - Used for runtime calculations in production systems
//! - Tables stored as dense `Vec<f64>` arrays with computed offsets, built
//!   once per run and shared by reference
//! - Optimized for cache efficiency and parallel processing
//!
//! # Two-Tier Adjustments
//!
//! 1. **Company adjustments**: Pre-computed into `PrecomputedMortalityTable`
//! 2. **Policy adjustments**: Applied at runtime via `UnderwritingAdjustments`
//!
//! # Key Concepts
//! - Base mortality tables use dense array storage for performance
//! - Company adjustments are pre-computed into base assumption sets
//! - Policy-specific underwriting (substandard, flat extras) applied during calculation
//! - Different mortality contexts use different base tables and adjustment policies
//!
//! # Example
//!
//! ```rust
//! use actuarial_math::mortality::{MortalityTable, PrecomputedMortalityTable, MortalityAdjustment, AdjustmentType, MortalityLookupParams};
//!
//! // Create a base mortality table
//! let rates = vec![0.001; 660]; // 66 ages * 10 years
//! let base_table = MortalityTable::new(rates, 20, 85, 10, 5);
//!
//! // Apply company adjustments
//! let adjustments = vec![
//!     MortalityAdjustment::new("Experience".to_string(), AdjustmentType::OverallFactor(0.95)),
//! ];
//! let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&base_table, &adjustments);
//!
//! // Look up a rate
//! let params = MortalityLookupParams::new(35, 5);
//! let rate = precomputed.base_rate(&params);
//! ```

pub mod adjustments;
pub mod base_table;
pub mod improvement;
pub mod underwriting;

// Re-export key types from adjustments
pub use adjustments::{
    AdjustmentType, AgeRange, MortalityAdjustment, validate_disjoint_age_ranges,
};
pub use improvement::ImprovementScale;

// Re-export key types from base_table
pub use base_table::{MortalityLookupParams, MortalityTable, PrecomputedMortalityTable};

// Re-export key types from underwriting
pub use underwriting::{FlatExtra, SubstandardTapering, UnderwritingAdjustments};

// Note: ActuarialError and ActuarialResult are available from crate::error if needed

/// Mortality assumption set containing a pre-computed mortality table and
/// optional generational mortality improvement scale.
#[derive(Debug, Clone)]
pub struct MortalityAssumptionSet {
    /// The pre-computed base mortality table with company adjustments applied
    pub base_table: PrecomputedMortalityTable,
    /// Generational improvement applied at lookup by the calendar year the
    /// policy attains each age (`spec/generational-mortality-improvement`);
    /// `None` reads the grid as it is.
    pub improvement: Option<std::sync::Arc<ImprovementScale>>,
}

impl MortalityAssumptionSet {
    /// Create a new mortality assumption set from a pre-computed table
    pub fn new(base_table: PrecomputedMortalityTable) -> Self {
        Self {
            base_table,
            improvement: None,
        }
    }

    /// Attach a generational improvement scale.
    pub fn with_improvement(mut self, scale: std::sync::Arc<ImprovementScale>) -> Self {
        self.improvement = Some(scale);
        self
    }

    /// The setup-time check of `spec/generational-mortality-improvement`
    /// D-2: a set that carries an improvement scale can only serve a policy
    /// whose state knows its issue year. Called once per policy when the
    /// assumptions are attached, so the lookup never has to refuse.
    pub fn require_issue_year(&self, issue_year: Option<u32>) -> crate::ActuarialResult<()> {
        match (&self.improvement, issue_year) {
            (Some(scale), None) => Err(crate::ActuarialError::Mortality(format!(
                "mortality set carries improvement scale '{}' but the policy has no issue year",
                scale.name
            ))),
            _ => Ok(()),
        }
    }

    /// Return a new assumption set with all rates scaled by the given factor.
    /// Useful for sensitivity testing (e.g., 1.2 = 20% increase in mortality).
    /// The improvement scale, if any, rides along.
    pub fn with_overall_factor(&self, factor: f64) -> Self {
        Self {
            base_table: self.base_table.scaled(factor),
            improvement: self.improvement.clone(),
        }
    }
}

/// Set once when a set carrying an improvement scale is looked up with no
/// calendar year, so the configuration error is said once per process and
/// the march is not spammed. The setup-time validation (D-2) is the real
/// guard; this is the belt to its braces.
static WARNED_NO_CALENDAR_YEAR: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Test hook: the warning fires again after this.
#[doc(hidden)]
pub fn reset_no_calendar_year_warning_for_tests() {
    WARNED_NO_CALENDAR_YEAR.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// Calculate effective mortality rate considering base assumptions and optional underwriting
///
/// Usage:
/// ```ignore
/// // Statutory valuation with underwriting, on a generational table: the
/// // calendar year the policy year starts in
/// let stat_rate = get_effective_mortality_rate(
///     &statutory_assumptions,
///     Some(&policy_underwriting),
///     issue_age,
///     policy_year,
///     Some(issue_year + policy_year - 1),
/// );
///
/// // Experience study without underwriting adjustments, no calendar year
/// let study_rate = get_effective_mortality_rate(
///     &study_assumptions,
///     None,
///     issue_age,
///     policy_year,
///     None,
/// );
/// ```
///
/// `calendar_year` is the year the policy year starts in. With an
/// improvement scale on the set the base rate is multiplied by the scale's
/// cumulative factor at the attained age for that year
/// (`spec/generational-mortality-improvement` FR-2); without one it is
/// ignored. A set with a scale looked up with `None` is a configuration
/// error the setup should have refused — it reads the base rate and says so
/// once.
pub fn get_effective_mortality_rate(
    base_assumptions: &MortalityAssumptionSet,
    underwriting: Option<&UnderwritingAdjustments>,
    issue_age: u32,
    policy_year: u32,
    calendar_year: Option<u32>,
) -> Option<f64> {
    // Get base company-adjusted rate using new API
    let params = MortalityLookupParams {
        issue_age,
        policy_year,
    };
    let mut base_rate = base_assumptions.base_table.base_rate(&params)?;
    if !base_rate.is_finite() {
        return None;
    }
    if let Some(scale) = base_assumptions.improvement.as_ref() {
        match calendar_year {
            Some(year) => {
                base_rate *= scale.factor(issue_age + policy_year - 1, year);
            }
            None => {
                if !WARNED_NO_CALENDAR_YEAR.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    tracing::error!(
                        scale = %scale.name,
                        "mortality set carries an improvement scale but the lookup names no \
                         calendar year; the base-year rate is used (the policy has no issue year)"
                    );
                }
            }
        }
    }
    if !base_rate.is_finite() {
        return None;
    }

    // Apply underwriting if provided
    match underwriting {
        Some(uw) => apply_underwriting_adjustments(base_rate, uw, policy_year, issue_age),
        None => Some(base_rate.clamp(0.0, 1.0)),
    }
}

/// Apply policy-specific underwriting adjustments to a base mortality rate.
///
/// When geometric tapering is configured, the substandard "extra" mortality
/// decays toward zero past the pivot age, preventing rates from exceeding
/// 1.0 at terminal ages.
///
/// The final rate is clamped to [0.0, 1.0] as a safety net.
///
/// # Arguments
/// * `base_rate` - The base mortality rate from the table
/// * `underwriting` - Policy-specific underwriting adjustments
/// * `policy_year` - The current policy year (for flat extra duration checks)
/// * `issue_age` - Issue age of the insured (needed for tapering attained age calculation)
///
/// # Returns
/// The adjusted mortality rate after applying substandard multiple, tapering, and flat extras
pub fn apply_underwriting_adjustments(
    base_rate: f64,
    underwriting: &UnderwritingAdjustments,
    policy_year: u32,
    issue_age: u32,
) -> Option<f64> {
    let attained_age = issue_age + policy_year.saturating_sub(1);

    // Apply substandard multiple, with geometric tapering if configured
    let effective_multiple = match &underwriting.tapering {
        Some(tapering) => {
            tapering.effective_multiple(underwriting.substandard_multiple, attained_age)
        }
        None => underwriting.substandard_multiple,
    };

    let mut final_rate = base_rate * effective_multiple;

    // Apply temporary flat extras (only during their duration)
    for flat_extra in &underwriting.flat_extras {
        if policy_year <= flat_extra.duration_years {
            final_rate += flat_extra.amount_per_thousand / 1000.0;
        }
    }

    // Reject non-finite results before clamping so NaN never slips through.
    if !final_rate.is_finite() {
        return None;
    }

    // Safety clamp: mortality rate must be in [0, 1]
    Some(final_rate.clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mortality_lookup_params_new() {
        let params = MortalityLookupParams::new(35, 10);
        assert_eq!(params.issue_age, 35);
        assert_eq!(params.policy_year, 10);
    }

    /// A flat 1.5%/year one-dimensional scale (Scale G2's shape) on a table
    /// whose issue-age-65 row is 0.009007 at duration 1 and 0.02 at duration 10.
    fn improved_set() -> MortalityAssumptionSet {
        let mut rates = Vec::new();
        for _issue_age in 60..=70 {
            for policy_year in 1..=10 {
                rates.push(if policy_year == 10 { 0.02 } else { 0.009007 });
            }
        }
        let base = MortalityTable::new(rates, 60, 70, 10, 0);
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&base, &[]);
        let scale = ImprovementScale::one_dimensional(
            "g2_like",
            2012,
            &(0..=120).map(|age| (age, 0.015)).collect::<Vec<_>>(),
        )
        .unwrap();
        MortalityAssumptionSet::new(precomputed).with_improvement(std::sync::Arc::new(scale))
    }

    /// Acceptance 2 (`spec/generational-mortality-improvement`): two policies
    /// on the same set, issued in 2012 and 2026, both aged 65.
    #[test]
    fn cohorts_on_one_set_differ_by_the_scale_factor() {
        let set = improved_set();
        // Year one: the 2012 cohort reads the base-year rate as is.
        let q_2012 = get_effective_mortality_rate(&set, None, 65, 1, Some(2012)).unwrap();
        let q_2026 = get_effective_mortality_rate(&set, None, 65, 1, Some(2026)).unwrap();
        assert!((q_2012 - 0.009007).abs() < 1e-15);
        assert!((q_2026 - 0.009007 * 0.985f64.powi(14)).abs() < 1e-15);
        // Duration 10: each carries the factor for the year it reaches 74.
        let q10_2012 = get_effective_mortality_rate(&set, None, 65, 10, Some(2021)).unwrap();
        let q10_2026 = get_effective_mortality_rate(&set, None, 65, 10, Some(2035)).unwrap();
        assert!((q10_2012 - 0.02 * 0.985f64.powi(9)).abs() < 1e-15);
        assert!((q10_2026 - 0.02 * 0.985f64.powi(23)).abs() < 1e-15);
    }

    /// Acceptance 4: a set with a scale refuses a policy with no issue year
    /// at setup, naming the scale; the lookup itself never refuses.
    #[test]
    fn scale_without_issue_year_is_a_setup_error_naming_the_scale() {
        let set = improved_set();
        let err = set.require_issue_year(None).unwrap_err().to_string();
        assert!(err.contains("g2_like"), "{err}");
        assert!(set.require_issue_year(Some(2020)).is_ok());
        // A set with no scale needs no year.
        let rates = vec![0.001, 0.002, 0.003, 0.002, 0.003, 0.004];
        let base = MortalityTable::new(rates, 20, 21, 3, 2);
        let plain = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&base, &[]),
        );
        assert!(plain.require_issue_year(None).is_ok());
        // The lookup with no year reads the base-year rate and says so once.
        reset_no_calendar_year_warning_for_tests();
        let q = get_effective_mortality_rate(&set, None, 65, 1, None).unwrap();
        assert!((q - 0.009007).abs() < 1e-15);
    }

    /// `with_overall_factor` keeps the scale (tasks.md PR-1).
    #[test]
    fn overall_factor_keeps_the_scale() {
        let set = improved_set().with_overall_factor(1.2);
        assert!(set.improvement.is_some());
        let q = get_effective_mortality_rate(&set, None, 65, 1, Some(2026)).unwrap();
        assert!((q - 0.009007 * 1.2 * 0.985f64.powi(14)).abs() < 1e-14);
    }

    #[test]
    fn test_get_effective_mortality_rate_without_underwriting() {
        // Create a simple table
        let rates = vec![0.001, 0.002, 0.003, 0.002, 0.003, 0.004];
        let base = MortalityTable::new(rates, 20, 21, 3, 2);
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&base, &[]);
        let assumptions = MortalityAssumptionSet::new(precomputed);

        // Test without underwriting
        let rate = get_effective_mortality_rate(&assumptions, None, 20, 1, None);
        assert_eq!(rate, Some(0.001));
    }

    #[test]
    fn test_get_effective_mortality_rate_with_underwriting() {
        // Create a simple table
        let rates = vec![0.01, 0.02, 0.03, 0.02, 0.03, 0.04];
        let base = MortalityTable::new(rates, 20, 21, 3, 2);
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&base, &[]);
        let assumptions = MortalityAssumptionSet::new(precomputed);

        // Create underwriting with 125% table rating and flat extra
        let underwriting = UnderwritingAdjustments::new(
            1.25,
            vec![FlatExtra::new(2.50, 5)], // $2.50 per $1000 for 5 years
        );

        // Test year 1 (flat extra applies)
        let rate = get_effective_mortality_rate(&assumptions, Some(&underwriting), 20, 1, None);
        // 0.01 * 1.25 + 0.0025 = 0.0125 + 0.0025 = 0.015
        assert!((rate.unwrap() - 0.015).abs() < 1e-10);

        // Test year 6 (flat extra no longer applies)
        let rate = get_effective_mortality_rate(&assumptions, Some(&underwriting), 20, 3, None);
        // 0.03 * 1.25 + 0.0025 = 0.0375 + 0.0025 = 0.04 (still in flat extra period for 5 years)
        // Wait, policy year 3 is still within 5 years, so flat extra applies
        assert!((rate.unwrap() - 0.04).abs() < 1e-10);
    }

    #[test]
    fn test_apply_underwriting_adjustments() {
        let underwriting = UnderwritingAdjustments::new(
            1.5, // 150% table rating
            vec![
                FlatExtra::new(2.50, 10), // $2.50 for 10 years
                FlatExtra::new(1.00, 5),  // $1.00 for 5 years
            ],
        );

        let issue_age = 35;

        // Year 1: both flat extras apply
        let rate = apply_underwriting_adjustments(0.01, &underwriting, 1, issue_age).unwrap();
        // 0.01 * 1.5 + 0.0025 + 0.001 = 0.015 + 0.0035 = 0.0185
        assert!((rate - 0.0185).abs() < 1e-10);

        // Year 6: only first flat extra applies
        let rate = apply_underwriting_adjustments(0.01, &underwriting, 6, issue_age).unwrap();
        // 0.01 * 1.5 + 0.0025 = 0.015 + 0.0025 = 0.0175
        assert!((rate - 0.0175).abs() < 1e-10);

        // Year 11: no flat extras apply
        let rate = apply_underwriting_adjustments(0.01, &underwriting, 11, issue_age).unwrap();
        // 0.01 * 1.5 = 0.015
        assert!((rate - 0.015).abs() < 1e-10);
    }

    #[test]
    fn test_mortality_assumption_set() {
        let rates = vec![0.001; 30]; // 3 ages * 10 years
        let base = MortalityTable::new(rates, 20, 22, 10, 0);
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&base, &[]);
        let assumptions = MortalityAssumptionSet::new(precomputed);

        let params = MortalityLookupParams::new(21, 5);
        let rate = assumptions.base_table.base_rate(&params);
        assert_eq!(rate, Some(0.001));
    }

    #[test]
    fn terminal_age_company_adjustments_clamp_and_avoid_monthly_nan() {
        use crate::policy_month::conventions::monthly_rate;

        // Terminal age has q = 1.0; company adjustments push q > 1.0 before clamping.
        let base = MortalityTable::new(vec![0.01, 1.0], 99, 99, 2, 0);
        let adjs = vec![
            MortalityAdjustment::new("margin".to_string(), AdjustmentType::OverallFactor(1.25)),
            MortalityAdjustment::new("extra".to_string(), AdjustmentType::AdditiveConstant(0.05)),
        ];
        let pre = PrecomputedMortalityTable::from_base_and_adjustments(&base, &adjs);
        let set = MortalityAssumptionSet::new(pre);

        // Without underwriting (underwriting = None), terminal q must clamp to 1.0 so monthly_rate is 1.0 (not NaN).
        let q = get_effective_mortality_rate(&set, None, 99, 2, None).unwrap();
        assert_eq!(q, 1.0);
        let q_m = monthly_rate(q);
        assert!(q_m.is_finite() && (q_m - 1.0).abs() < 1e-15, "q_m={q_m}");

        // Negative additive adjustment clamps to 0.0.
        let neg_adjs = vec![MortalityAdjustment::new(
            "neg".to_string(),
            AdjustmentType::AdditiveConstant(-0.05),
        )];
        let pre_neg = PrecomputedMortalityTable::from_base_and_adjustments(&base, &neg_adjs);
        let set_neg = MortalityAssumptionSet::new(pre_neg);
        assert_eq!(
            get_effective_mortality_rate(&set_neg, None, 99, 1, None),
            Some(0.0)
        );

        // Negative mortality improvement (factor > 1.0) on q = 1.0 with underwriting = None also clamps to 1.0.
        let neg_imp = ImprovementScale::one_dimensional("neg_imp", 2020, &[(100, -0.05)]).unwrap();
        let set_imp = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&base, &[]),
        )
        .with_improvement(std::sync::Arc::new(neg_imp));
        let q_imp = get_effective_mortality_rate(&set_imp, None, 99, 2, Some(2025)).unwrap();
        assert_eq!(q_imp, 1.0);
        assert!(monthly_rate(q_imp).is_finite());

        // Non-finite underwriting returns None instead of Some(NaN).
        let nan_uw = UnderwritingAdjustments::new(f64::NAN, vec![]);
        assert!(get_effective_mortality_rate(&set, Some(&nan_uw), 99, 1, None).is_none());
    }
}
