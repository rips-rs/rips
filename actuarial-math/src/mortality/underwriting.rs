//! Policy-specific underwriting adjustments (substandard, flat extras)
//!
//! These are applied to individual policies during calculation and represent
//! underwriting decisions made at issue. Unlike company adjustments, these
//! are stored with policy data and applied on-the-fly.

/// Geometric tapering configuration for substandard mortality ratings.
///
/// At older ages, a flat substandard multiple (e.g., 225%) can produce
/// mortality rates exceeding 1.0 (100%), which is mathematically invalid.
/// Geometric tapering decays the "extra" mortality toward zero as attained
/// age increases past a pivot age, ensuring the substandard rate converges
/// smoothly to the standard table rate before the terminal age.
///
/// # Formula
///
/// For attained age `x` above the pivot age:
/// ```text
/// q_sub(x) = q_std(x) * [1 + (extra_mortality * decay_ratio^(x - pivot_age))]
/// ```
///
/// Where `extra_mortality = substandard_multiple - 1.0`.
///
/// Below the pivot age, the full flat multiple applies: `q_std(x) * substandard_multiple`.
///
/// # Example
///
/// A 225% rating with pivot age 80 and decay ratio 0.90:
/// - At age 79: `q_std * 2.25` (full rating)
/// - At age 85: `q_std * [1 + 1.25 * 0.90^5]` = `q_std * 1.738`
/// - At age 95: `q_std * [1 + 1.25 * 0.90^15]` = `q_std * 1.257`
/// - At age 99: extra is negligible, converges to `q_std`
#[derive(Debug, Clone)]
pub struct SubstandardTapering {
    /// Attained age at which tapering begins. Below this age,
    /// the full substandard multiple applies.
    pub pivot_age: u32,
    /// Decay ratio per year above pivot age (typically 0.80–0.95).
    /// Smaller values cause faster convergence to standard rates.
    pub decay_ratio: f64,
}

impl SubstandardTapering {
    /// Create a new tapering configuration.
    ///
    /// # Arguments
    /// * `pivot_age` — Age at which tapering begins (e.g., 80)
    /// * `decay_ratio` — Geometric decay factor per year (e.g., 0.90)
    pub fn new(pivot_age: u32, decay_ratio: f64) -> Self {
        Self {
            pivot_age,
            decay_ratio,
        }
    }

    /// Calculate the effective substandard multiple at a given attained age.
    ///
    /// Returns the full `substandard_multiple` below the pivot age, and a
    /// geometrically decayed multiple above it.
    pub fn effective_multiple(&self, substandard_multiple: f64, attained_age: u32) -> f64 {
        if attained_age <= self.pivot_age {
            return substandard_multiple;
        }
        let extra = substandard_multiple - 1.0;
        let years_past_pivot = (attained_age - self.pivot_age) as f64;
        1.0 + extra * crate::common::det_math::pow(self.decay_ratio, years_past_pivot)
    }
}

/// Policy-specific underwriting adjustments applied during calculation
///
/// These represent individual underwriting decisions and are stored with
/// policy data. Applied on top of company-adjusted base mortality rates.
///
/// Usage:
/// ```rust
/// use actuarial_math::mortality::{UnderwritingAdjustments, FlatExtra, SubstandardTapering};
///
/// let underwriting = UnderwritingAdjustments {
///     substandard_multiple: 2.25, // 225% table rate
///     flat_extras: vec![
///         FlatExtra::new(2.50, 10), // $2.50 per $1000 for 10 years
///     ],
///     tapering: Some(SubstandardTapering::new(80, 0.90)),
/// };
///
/// assert!(underwriting.substandard_multiple == 2.25);
/// ```
#[derive(Debug, Clone)]
pub struct UnderwritingAdjustments {
    /// Substandard multiple (permanent for policy life)
    /// 1.0 = standard, 1.25 = 125% table, 1.50 = 150% table, etc.
    pub substandard_multiple: f64,

    /// Flat extra premiums (temporary, each has its own duration)
    pub flat_extras: Vec<FlatExtra>,

    /// Optional geometric tapering for the substandard multiple at older ages.
    /// When set, the extra mortality decays toward zero past the pivot age,
    /// preventing rates from exceeding 1.0 at terminal ages.
    pub tapering: Option<SubstandardTapering>,
}

impl UnderwritingAdjustments {
    pub fn standard() -> Self {
        Self {
            substandard_multiple: 1.0,
            flat_extras: Vec::new(),
            tapering: None,
        }
    }

    pub fn new(substandard_multiple: f64, flat_extras: Vec<FlatExtra>) -> Self {
        Self {
            substandard_multiple,
            flat_extras,
            tapering: None,
        }
    }

    /// Set geometric tapering for the substandard multiple.
    pub fn with_tapering(mut self, tapering: SubstandardTapering) -> Self {
        self.tapering = Some(tapering);
        self
    }

    /// Convert underwriting adjustments into mortality adjustments for pre-computation
    ///
    /// This allows underwriting to be baked into assumption sets rather than
    /// applied at runtime, improving performance for parallel processing.
    ///
    /// # Example
    /// ```
    /// use actuarial_math::mortality::{UnderwritingAdjustments, FlatExtra, MortalityAdjustment, AdjustmentType};
    ///
    /// // Substandard 150% + $2.50 flat extra for 10 years
    /// let underwriting = UnderwritingAdjustments::new(
    ///     1.5,
    ///     vec![FlatExtra::new(2.50, 10)],
    /// );
    ///
    /// let adjustments = underwriting.to_mortality_adjustments();
    /// // Results in:
    /// // - OverallFactor(1.5) for the table rating
    /// // - PolicyYearOffsets for the flat extra
    /// ```
    pub fn to_mortality_adjustments(&self) -> Vec<crate::mortality::MortalityAdjustment> {
        use crate::mortality::{AdjustmentType, MortalityAdjustment};
        use std::collections::HashMap;

        let mut adjustments = Vec::new();

        // Add substandard multiple if not standard (1.0), baking tapering by attained age when configured
        if (self.substandard_multiple - 1.0).abs() > 1e-10 {
            if let Some(ref tapering) = self.tapering {
                use crate::mortality::AgeRange;
                let max_age = tapering.pivot_age.saturating_add(120);
                let mut age_factors = HashMap::with_capacity(122);
                age_factors.insert(
                    AgeRange::new(0, tapering.pivot_age),
                    self.substandard_multiple,
                );
                for age in (tapering.pivot_age + 1)..=max_age {
                    age_factors.insert(
                        AgeRange::new(age, age),
                        tapering.effective_multiple(self.substandard_multiple, age),
                    );
                }
                adjustments.push(MortalityAdjustment::new(
                    "Substandard Table Rating (Tapered)".to_string(),
                    AdjustmentType::AgeGroupFactors(age_factors),
                ));
            } else {
                adjustments.push(MortalityAdjustment::new(
                    "Substandard Table Rating".to_string(),
                    AdjustmentType::OverallFactor(self.substandard_multiple),
                ));
            }
        }

        // Add flat extras as policy-year-specific additive adjustments
        if !self.flat_extras.is_empty() {
            // Combine all flat extras by policy year
            let mut year_extras: HashMap<u32, f64> = HashMap::new();
            for flat_extra in &self.flat_extras {
                for year in 1..=flat_extra.duration_years {
                    *year_extras.entry(year).or_insert(0.0) +=
                        flat_extra.additional_mortality_rate();
                }
            }

            if !year_extras.is_empty() {
                adjustments.push(MortalityAdjustment::new(
                    "Flat Extras".to_string(),
                    AdjustmentType::PolicyYearOffsets(year_extras),
                ));
            }
        }

        adjustments
    }
}

/// Flat extra premium charged for specific duration
///
/// Represents additional mortality charge (usually per $1000 of insurance)
/// that applies for a limited number of policy years then expires.
///
/// Common examples:
/// - Medical conditions: $2.50 per $1000 for 10 years
/// - Hazardous occupation: $5.00 per $1000 for 5 years
/// - Aviation: $3.00 per $1000 permanently (duration = policy term)
#[derive(Debug, Clone)]
pub struct FlatExtra {
    /// Amount per $1000 of insurance (e.g., 2.50 = $2.50 per $1000)
    pub amount_per_thousand: f64,

    /// Number of policy years this flat extra applies
    pub duration_years: u32,
}

impl FlatExtra {
    pub fn new(amount_per_thousand: f64, duration_years: u32) -> Self {
        Self {
            amount_per_thousand,
            duration_years,
        }
    }

    /// Check if this flat extra applies in the given policy year
    pub fn applies_in_year(&self, policy_year: u32) -> bool {
        policy_year <= self.duration_years
    }

    /// Calculate the additional mortality rate from this flat extra
    pub fn additional_mortality_rate(&self) -> f64 {
        self.amount_per_thousand / 1000.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_standard_underwriting() {
        let underwriting = UnderwritingAdjustments::standard();

        assert_eq!(underwriting.substandard_multiple, 1.0);
        assert!(underwriting.flat_extras.is_empty());
    }

    #[test]
    fn test_substandard_underwriting() {
        let underwriting = UnderwritingAdjustments::new(1.5, vec![]);

        assert_eq!(underwriting.substandard_multiple, 1.5);
        assert!(underwriting.flat_extras.is_empty());
    }

    #[test]
    fn test_flat_extra_creation() {
        let flat_extra = FlatExtra::new(2.50, 10);

        assert_eq!(flat_extra.amount_per_thousand, 2.50);
        assert_eq!(flat_extra.duration_years, 10);
    }

    #[test]
    fn test_flat_extra_applies_in_year() {
        let flat_extra = FlatExtra::new(2.50, 10);

        assert!(flat_extra.applies_in_year(1));
        assert!(flat_extra.applies_in_year(5));
        assert!(flat_extra.applies_in_year(10));
        assert!(!flat_extra.applies_in_year(11));
        assert!(!flat_extra.applies_in_year(20));
    }

    #[test]
    fn test_flat_extra_additional_mortality_rate() {
        let flat_extra1 = FlatExtra::new(2.50, 10);
        assert_eq!(flat_extra1.additional_mortality_rate(), 0.0025);

        let flat_extra2 = FlatExtra::new(5.00, 5);
        assert_eq!(flat_extra2.additional_mortality_rate(), 0.005);

        let flat_extra3 = FlatExtra::new(1.00, 20);
        assert_eq!(flat_extra3.additional_mortality_rate(), 0.001);
    }

    #[test]
    fn test_complex_underwriting() {
        let flat_extras = vec![
            FlatExtra::new(2.50, 10), // Medical condition
            FlatExtra::new(5.00, 5),  // Hazardous occupation
            FlatExtra::new(1.00, 20), // Minor risk
        ];

        let underwriting = UnderwritingAdjustments::new(1.25, flat_extras);

        assert_eq!(underwriting.substandard_multiple, 1.25);
        assert_eq!(underwriting.flat_extras.len(), 3);

        // Check flat extras
        assert_eq!(underwriting.flat_extras[0].amount_per_thousand, 2.50);
        assert_eq!(underwriting.flat_extras[1].amount_per_thousand, 5.00);
        assert_eq!(underwriting.flat_extras[2].amount_per_thousand, 1.00);
    }

    #[test]
    fn test_underwriting_with_mod_apply() {
        use crate::mortality::apply_underwriting_adjustments;

        let flat_extras = vec![FlatExtra::new(2.50, 10), FlatExtra::new(1.00, 5)];

        let underwriting = UnderwritingAdjustments::new(1.25, flat_extras);
        let issue_age = 35;

        // Test year 1 - all flat extras apply
        let base_rate = 0.01;
        let year1_rate =
            apply_underwriting_adjustments(base_rate, &underwriting, 1, issue_age).unwrap();
        // 0.01 * 1.25 + 0.0025 + 0.001 = 0.0125 + 0.0035 = 0.016
        assert!((year1_rate - 0.016).abs() < 1e-10);

        // Test year 6 - only first flat extra applies
        let year6_rate =
            apply_underwriting_adjustments(base_rate, &underwriting, 6, issue_age).unwrap();
        // 0.01 * 1.25 + 0.0025 = 0.0125 + 0.0025 = 0.015
        assert!((year6_rate - 0.015).abs() < 1e-10);

        // Test year 11 - no flat extras apply
        let year11_rate =
            apply_underwriting_adjustments(base_rate, &underwriting, 11, issue_age).unwrap();
        // 0.01 * 1.25 = 0.0125
        assert_eq!(year11_rate, 0.0125);
    }

    // ── Geometric tapering tests ──────────────────────────────────

    #[test]
    fn test_tapering_below_pivot_returns_full_multiple() {
        let tapering = SubstandardTapering::new(80, 0.90);
        // At age 79, below pivot — full multiple
        assert!((tapering.effective_multiple(2.25, 79) - 2.25).abs() < 1e-10);
        // At pivot age exactly — full multiple
        assert!((tapering.effective_multiple(2.25, 80) - 2.25).abs() < 1e-10);
    }

    #[test]
    fn test_tapering_above_pivot_decays() {
        let tapering = SubstandardTapering::new(80, 0.90);
        // At age 85: 1 + (1.25 * 0.90^5) = 1 + 1.25 * 0.59049 = 1.7381
        let m85 = tapering.effective_multiple(2.25, 85);
        assert!((m85 - 1.7381125).abs() < 1e-4);

        // At age 95: 1 + (1.25 * 0.90^15) = 1 + 1.25 * 0.20589 = 1.2574
        let m95 = tapering.effective_multiple(2.25, 95);
        assert!((m95 - 1.2574).abs() < 1e-3);

        // At age 99: 1 + (1.25 * 0.90^19) = 1.169
        let m99 = tapering.effective_multiple(2.25, 99);
        assert!((m99 - 1.169).abs() < 0.01);
        assert!(m99 < 1.20); // well below the original 2.25
    }

    #[test]
    fn test_tapering_standard_rate_unchanged() {
        let tapering = SubstandardTapering::new(80, 0.90);
        // Standard (1.0) — no extra, tapering has nothing to decay
        assert!((tapering.effective_multiple(1.0, 90) - 1.0).abs() < 1e-10);
    }

    #[test]
    fn test_tapering_in_apply_underwriting() {
        use crate::mortality::apply_underwriting_adjustments;

        let underwriting = UnderwritingAdjustments::new(2.25, vec![])
            .with_tapering(SubstandardTapering::new(80, 0.90));

        let issue_age = 35;

        // At policy year 10 (attained age 44): below pivot, full 225%
        let rate_young =
            apply_underwriting_adjustments(0.005, &underwriting, 10, issue_age).unwrap();
        assert!((rate_young - 0.005 * 2.25).abs() < 1e-10);

        // At policy year 46 (attained age 80 == pivot_age): still full 225%
        let rate_pivot =
            apply_underwriting_adjustments(0.05, &underwriting, 46, issue_age).unwrap();
        assert!((rate_pivot - 0.05 * 2.25).abs() < 1e-10);

        // At policy year 51 (attained age 85): tapered 5 years past pivot
        // effective_multiple = 1 + 1.25 * 0.90^5 = 1.7381125
        let rate_old = apply_underwriting_adjustments(0.10, &underwriting, 51, issue_age).unwrap();
        let expected = 0.10 * (1.0 + 1.25 * 0.90_f64.powi(5));
        assert!((rate_old - expected).abs() < 1e-6);
    }

    #[test]
    fn test_to_mortality_adjustments_bakes_tapering() {
        use crate::mortality::{
            MortalityLookupParams, MortalityTable, PrecomputedMortalityTable,
            apply_underwriting_adjustments,
        };

        let underwriting = UnderwritingAdjustments::new(2.25, vec![FlatExtra::new(2.0, 5)])
            .with_tapering(SubstandardTapering::new(80, 0.90));

        let adjustments = underwriting.to_mortality_adjustments();
        for adj in &adjustments {
            adj.validate().unwrap();
        }

        let base = MortalityTable::new(vec![0.02; 70], 35, 35, 70, 0);
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&base, &adjustments);

        for py in [1, 5, 6, 46, 47, 51, 65] {
            let baked = precomputed
                .base_rate(&MortalityLookupParams {
                    issue_age: 35,
                    policy_year: py,
                })
                .unwrap();
            let runtime = apply_underwriting_adjustments(0.02, &underwriting, py, 35).unwrap();
            assert!(
                (baked - runtime).abs() < 1e-12,
                "py={py}: baked={baked} vs runtime={runtime}"
            );
        }
    }

    #[test]
    fn test_apply_underwriting_clamps_to_one() {
        use crate::mortality::apply_underwriting_adjustments;

        // Without tapering, a high substandard on high base rate would exceed 1.0
        let underwriting = UnderwritingAdjustments::new(3.0, vec![]);

        // base_rate 0.50 * 3.0 = 1.50, should clamp to 1.0
        let rate = apply_underwriting_adjustments(0.50, &underwriting, 1, 35).unwrap();
        assert!((rate - 1.0).abs() < 1e-10);
    }

    #[test]
    fn test_tapering_prevents_exceeding_one() {
        use crate::mortality::apply_underwriting_adjustments;

        // With tapering, the rate at old ages should stay below 1.0
        let underwriting = UnderwritingAdjustments::new(2.25, vec![])
            .with_tapering(SubstandardTapering::new(80, 0.90));

        // q_std at age 99 = 0.80 (high but below 1.0)
        // Without tapering: 0.80 * 2.25 = 1.80 (exceeds 1.0!)
        // With tapering at age 99 (issue 35, year 64):
        //   effective = 1 + 1.25 * 0.90^19 = 1.186
        //   0.80 * 1.186 = 0.949 (safely below 1.0)
        let rate = apply_underwriting_adjustments(0.80, &underwriting, 64, 35).unwrap();
        assert!(rate < 1.0);
        assert!(rate > 0.80); // still above standard
    }

    #[test]
    fn test_edge_cases() {
        // Test zero substandard multiple (should still work)
        let underwriting = UnderwritingAdjustments::new(0.0, vec![]);
        assert_eq!(underwriting.substandard_multiple, 0.0);

        // Test very high substandard multiple
        let underwriting = UnderwritingAdjustments::new(10.0, vec![]);
        assert_eq!(underwriting.substandard_multiple, 10.0);

        // Test zero flat extra
        let flat_extra = FlatExtra::new(0.0, 10);
        assert_eq!(flat_extra.additional_mortality_rate(), 0.0);

        // Test permanent flat extra (very long duration)
        let permanent_flat = FlatExtra::new(3.00, 999);
        assert!(permanent_flat.applies_in_year(100));
        assert!(permanent_flat.applies_in_year(500));
    }
}
