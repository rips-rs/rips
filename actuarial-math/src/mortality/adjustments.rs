//! Company-specific mortality adjustments based on experience studies
//!
//! These adjustments are applied to base mortality tables to reflect company
//! experience and are typically configured externally (JSON, database).
//! Adjustments are pre-computed into final tables for performance.

use std::collections::HashMap;

/// Company mortality adjustment that can be applied to base tables
///
/// These represent company experience studies, credibility adjustments,
/// regulatory margins, etc. Applied during table pre-computation.
///
/// Usage:
/// ```rust
/// use actuarial_math::mortality::{MortalityAdjustment, AdjustmentType};
///
/// // Loaded from external configuration
/// let adjustments = vec![
///     MortalityAdjustment::new(
///         "Company Experience".to_string(),
///         AdjustmentType::OverallFactor(0.92), // 8% better than table
///     ),
///     MortalityAdjustment::new(
///         "Regulatory Margin".to_string(),
///         AdjustmentType::OverallFactor(1.05), // 5% margin
///     ),
/// ];
/// ```
#[derive(Debug, Clone)]
pub struct MortalityAdjustment {
    pub name: String,
    pub adjustment_type: AdjustmentType,
}

impl MortalityAdjustment {
    pub fn new(name: String, adjustment_type: AdjustmentType) -> Self {
        Self {
            name,
            adjustment_type,
        }
    }

    /// Apply this adjustment to a base mortality rate
    pub fn apply(&self, base_rate: f64, issue_age: u32, policy_year: u32) -> f64 {
        self.adjustment_type
            .apply(base_rate, issue_age, policy_year)
    }

    /// Validate that the adjustment parameters are well-formed (e.g. non-overlapping age ranges).
    pub fn validate(&self) -> crate::ActuarialResult<()> {
        self.adjustment_type.validate().map_err(|reason| {
            crate::ActuarialError::Validation(format!(
                "Mortality adjustment '{}': {}",
                self.name, reason
            ))
        })
    }
}

/// Types of mortality adjustments supported
///
/// Covers both multiplicative and additive patterns seen in company experience studies.
///
/// # Multiplicative Adjustments
/// - Overall factors (most common)
/// - Age-varying factors (for experience that varies by age)
/// - Duration-varying factors (for experience that varies by policy year)
/// - Custom lookup tables (for complex company-specific patterns)
///
/// # Additive Adjustments
/// - Constant flat extras (e.g., +0.0005 per thousand)
/// - Age-specific additive amounts
/// - Age-group additive amounts
///
/// # Examples
///
/// ```rust
/// use actuarial_math::mortality::{AdjustmentType, AgeRange};
/// use std::collections::HashMap;
///
/// // Multiplicative: 8% better than table
/// let mult = AdjustmentType::OverallFactor(0.92);
///
/// // Additive: flat extra of 0.5 per thousand
/// let add = AdjustmentType::AdditiveConstant(0.0005);
///
/// // Age-specific additive
/// let mut age_amounts = HashMap::new();
/// age_amounts.insert(60, 0.001);
/// age_amounts.insert(65, 0.0015);
/// let age_add = AdjustmentType::AdditiveByAge(age_amounts);
/// ```
#[derive(Debug, Clone)]
pub enum AdjustmentType {
    /// Simple multiplicative factor applied uniformly
    /// Common for overall company experience (e.g., 0.85 = 15% better than table)
    OverallFactor(f64),

    /// Multiplicative factors that vary by age
    /// Used when company experience differs by age band
    AgeGroupFactors(HashMap<AgeRange, f64>),

    /// Multiplicative factors that vary by policy year
    /// Used for select period vs ultimate differences
    PolicyYearFactors(HashMap<u32, f64>),

    /// Custom lookup table for complex patterns
    /// Company-specific A/E ratios or other adjustments
    CustomLookup(HashMap<(u32, u32), f64>), // (issue_age, duration) -> factor

    /// Trend projection based on recent experience
    /// For forward-looking adjustments
    TrendProjection {
        base_factor: f64,        // Current adjustment
        annual_improvement: f64, // Annual improvement rate
        max_years: u32,          // Maximum years to project
    },

    // ============ Additive Adjustments ============
    /// Add a constant amount to all mortality rates
    ///
    /// # Example
    /// ```rust
    /// use actuarial_math::mortality::AdjustmentType;
    ///
    /// // Add 0.5 per thousand to all rates
    /// let flat_extra = AdjustmentType::AdditiveConstant(0.0005);
    /// ```
    AdditiveConstant(f64),

    /// Add age-specific amounts to mortality rates
    ///
    /// Amounts are keyed by attained age (issue_age + policy_year - 1).
    /// Ages not in the map receive no adjustment (0.0 added).
    ///
    /// # Example
    /// ```rust
    /// use actuarial_math::mortality::AdjustmentType;
    /// use std::collections::HashMap;
    ///
    /// let mut age_amounts = HashMap::new();
    /// age_amounts.insert(60, 0.001);  // Add 1 per thousand at age 60
    /// age_amounts.insert(65, 0.0015); // Add 1.5 per thousand at age 65
    ///
    /// let age_extra = AdjustmentType::AdditiveByAge(age_amounts);
    /// ```
    AdditiveByAge(HashMap<u32, f64>),

    /// Add amounts within age ranges
    ///
    /// # Example
    /// ```rust
    /// use actuarial_math::mortality::{AdjustmentType, AgeRange};
    ///
    /// let age_groups = vec![
    ///     (AgeRange::new(60, 69), 0.001),  // Ages 60-69: +1 per thousand
    ///     (AgeRange::new(70, 79), 0.002),  // Ages 70-79: +2 per thousand
    /// ];
    ///
    /// let group_extra = AdjustmentType::AdditiveByAgeGroup(age_groups);
    /// ```
    AdditiveByAgeGroup(Vec<(AgeRange, f64)>),

    /// Add amounts that vary by policy year (duration)
    ///
    /// Useful for temporary flat extras that expire after a certain number of years.
    /// Policy years not in the map receive no adjustment (0.0 added).
    ///
    /// # Example
    /// ```rust
    /// use actuarial_math::mortality::AdjustmentType;
    /// use std::collections::HashMap;
    ///
    /// let mut year_offsets = HashMap::new();
    /// year_offsets.insert(1, 0.0025);  // Years 1: +2.5 per thousand
    /// year_offsets.insert(2, 0.0025);  // Years 2: +2.5 per thousand
    /// // ... continues for duration of flat extra
    ///
    /// let year_extra = AdjustmentType::PolicyYearOffsets(year_offsets);
    /// ```
    PolicyYearOffsets(HashMap<u32, f64>),
}

impl AdjustmentType {
    /// Returns true if this adjustment is additive (vs multiplicative)
    ///
    /// # Example
    /// ```rust
    /// use actuarial_math::mortality::AdjustmentType;
    ///
    /// assert!(AdjustmentType::AdditiveConstant(0.001).is_additive());
    /// assert!(!AdjustmentType::OverallFactor(0.9).is_additive());
    /// ```
    pub fn is_additive(&self) -> bool {
        matches!(
            self,
            AdjustmentType::AdditiveConstant(_)
                | AdjustmentType::AdditiveByAge(_)
                | AdjustmentType::AdditiveByAgeGroup(_)
                | AdjustmentType::PolicyYearOffsets(_)
        )
    }

    /// Returns true if this adjustment is multiplicative
    ///
    /// # Example
    /// ```rust
    /// use actuarial_math::mortality::AdjustmentType;
    ///
    /// assert!(AdjustmentType::OverallFactor(0.9).is_multiplicative());
    /// assert!(!AdjustmentType::AdditiveConstant(0.001).is_multiplicative());
    /// ```
    pub fn is_multiplicative(&self) -> bool {
        !self.is_additive()
    }

    pub fn apply(&self, base_rate: f64, issue_age: u32, policy_year: u32) -> f64 {
        match self {
            // ======= Multiplicative Types =======
            AdjustmentType::OverallFactor(factor) => base_rate * factor,

            AdjustmentType::AgeGroupFactors(factors) => {
                let attained_age = issue_age + policy_year - 1;
                let factor = factors
                    .iter()
                    .find(|(range, _)| range.contains(attained_age))
                    .map(|(_, factor)| *factor)
                    .unwrap_or(1.0);
                base_rate * factor
            }

            AdjustmentType::PolicyYearFactors(factors) => {
                let factor = factors.get(&policy_year).copied().unwrap_or(1.0);
                base_rate * factor
            }

            AdjustmentType::CustomLookup(lookup) => {
                let factor = lookup
                    .get(&(issue_age, policy_year))
                    .copied()
                    .unwrap_or(1.0);
                base_rate * factor
            }

            AdjustmentType::TrendProjection {
                base_factor,
                annual_improvement,
                max_years,
            } => {
                let years_to_apply = policy_year.min(*max_years);
                let improvement = (1.0 + annual_improvement).powi(years_to_apply as i32);
                base_rate * base_factor * improvement
            }

            // ======= Additive Types =======
            AdjustmentType::AdditiveConstant(amount) => base_rate + amount,

            AdjustmentType::AdditiveByAge(amounts) => {
                let attained_age = issue_age + policy_year - 1;
                let amount = amounts.get(&attained_age).copied().unwrap_or(0.0);
                base_rate + amount
            }

            AdjustmentType::AdditiveByAgeGroup(ranges) => {
                let attained_age = issue_age + policy_year - 1;
                let amount = ranges
                    .iter()
                    .find(|(range, _)| range.contains(attained_age))
                    .map(|(_, amt)| *amt)
                    .unwrap_or(0.0);
                base_rate + amount
            }

            AdjustmentType::PolicyYearOffsets(offsets) => {
                let amount = offsets.get(&policy_year).copied().unwrap_or(0.0);
                base_rate + amount
            }
        }
    }

    /// Validate adjustment configuration, rejecting non-finite values and inverted or overlapping age ranges.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            AdjustmentType::OverallFactor(f) => {
                if !f.is_finite() {
                    return Err(format!("overall factor must be finite, got {f}"));
                }
                Ok(())
            }
            AdjustmentType::AgeGroupFactors(factors) => {
                for (r, &f) in factors {
                    if !f.is_finite() {
                        return Err(format!(
                            "age group factor for [{}..={}] must be finite, got {f}",
                            r.min_age, r.max_age
                        ));
                    }
                }
                let ranges: Vec<AgeRange> = factors.keys().cloned().collect();
                validate_disjoint_age_ranges(&ranges)
            }
            AdjustmentType::PolicyYearFactors(factors) => {
                for (&yr, &f) in factors {
                    if !f.is_finite() {
                        return Err(format!("policy year {yr} factor must be finite, got {f}"));
                    }
                }
                Ok(())
            }
            AdjustmentType::CustomLookup(lookup) => {
                for (&(age, dur), &f) in lookup {
                    if !f.is_finite() {
                        return Err(format!(
                            "custom lookup factor at (age={age}, duration={dur}) must be finite, got {f}"
                        ));
                    }
                }
                Ok(())
            }
            AdjustmentType::TrendProjection {
                base_factor,
                annual_improvement,
                ..
            } => {
                if !base_factor.is_finite() {
                    return Err(format!(
                        "trend projection base_factor must be finite, got {base_factor}"
                    ));
                }
                if !annual_improvement.is_finite() {
                    return Err(format!(
                        "trend projection annual_improvement must be finite, got {annual_improvement}"
                    ));
                }
                Ok(())
            }
            AdjustmentType::AdditiveConstant(a) => {
                if !a.is_finite() {
                    return Err(format!("additive constant must be finite, got {a}"));
                }
                Ok(())
            }
            AdjustmentType::AdditiveByAge(amounts) => {
                for (&age, &a) in amounts {
                    if !a.is_finite() {
                        return Err(format!(
                            "additive adjustment at age {age} must be finite, got {a}"
                        ));
                    }
                }
                Ok(())
            }
            AdjustmentType::AdditiveByAgeGroup(groups) => {
                for (r, a) in groups {
                    if !a.is_finite() {
                        return Err(format!(
                            "additive adjustment for [{}..={}] must be finite, got {a}",
                            r.min_age, r.max_age
                        ));
                    }
                }
                let ranges: Vec<AgeRange> = groups.iter().map(|(r, _)| r.clone()).collect();
                validate_disjoint_age_ranges(&ranges)
            }
            AdjustmentType::PolicyYearOffsets(offsets) => {
                for (&yr, &a) in offsets {
                    if !a.is_finite() {
                        return Err(format!(
                            "policy year {yr} additive offset must be finite, got {a}"
                        ));
                    }
                }
                Ok(())
            }
        }
    }
}

/// Validate that every `AgeRange` has `min_age <= max_age` and that no two ranges overlap.
pub fn validate_disjoint_age_ranges(ranges: &[AgeRange]) -> Result<(), String> {
    for r in ranges {
        if r.min_age > r.max_age {
            return Err(format!(
                "invalid age range [{}..={}]: min_age exceeds max_age",
                r.min_age, r.max_age
            ));
        }
    }
    let mut sorted: Vec<&AgeRange> = ranges.iter().collect();
    sorted.sort_by_key(|r| (r.min_age, r.max_age));
    for pair in sorted.windows(2) {
        if pair[0].overlaps(pair[1]) {
            return Err(format!(
                "overlapping age ranges [{}..={}] and [{}..={}]",
                pair[0].min_age, pair[0].max_age, pair[1].min_age, pair[1].max_age
            ));
        }
    }
    Ok(())
}

/// Age range for age-varying adjustments
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AgeRange {
    pub min_age: u32,
    pub max_age: u32,
}

impl AgeRange {
    pub fn new(min_age: u32, max_age: u32) -> Self {
        Self { min_age, max_age }
    }

    pub fn contains(&self, age: u32) -> bool {
        age >= self.min_age && age <= self.max_age
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.min_age <= other.max_age && other.min_age <= self.max_age
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_overall_factor_adjustment() {
        let adjustment = MortalityAdjustment::new(
            "Company Experience".to_string(),
            AdjustmentType::OverallFactor(0.9),
        );

        // Test that it applies uniformly
        assert!((adjustment.apply(0.01, 30, 1) - 0.009).abs() < 1e-10);
        assert!((adjustment.apply(0.02, 50, 10) - 0.018).abs() < 1e-10);
        assert!((adjustment.apply(0.1, 65, 20) - 0.09).abs() < 1e-10);
    }

    #[test]
    fn test_age_group_factors() {
        let mut age_factors = HashMap::new();
        age_factors.insert(AgeRange::new(20, 39), 0.8);
        age_factors.insert(AgeRange::new(40, 59), 0.9);
        age_factors.insert(AgeRange::new(60, 79), 1.1);

        let adjustment = MortalityAdjustment::new(
            "Age-based Experience".to_string(),
            AdjustmentType::AgeGroupFactors(age_factors),
        );

        // Test different age groups
        assert!((adjustment.apply(0.01, 25, 1) - 0.008).abs() < 1e-10); // Young group
        assert!((adjustment.apply(0.01, 45, 1) - 0.009).abs() < 1e-10); // Middle group
        assert!((adjustment.apply(0.01, 65, 1) - 0.011).abs() < 1e-10); // Older group
        assert!((adjustment.apply(0.01, 85, 1) - 0.01).abs() < 1e-10); // No matching group (factor = 1.0)
    }

    #[test]
    fn test_duration_factors() {
        let mut duration_factors = HashMap::new();
        duration_factors.insert(1, 0.7);
        duration_factors.insert(2, 0.8);
        duration_factors.insert(3, 0.9);
        // Durations > 3 use factor 1.0

        let adjustment = MortalityAdjustment::new(
            "Select Period Adjustment".to_string(),
            AdjustmentType::PolicyYearFactors(duration_factors),
        );

        // Test different durations
        assert!((adjustment.apply(0.01, 30, 1) - 0.007).abs() < 1e-10);
        assert!((adjustment.apply(0.01, 30, 2) - 0.008).abs() < 1e-10);
        assert!((adjustment.apply(0.01, 30, 3) - 0.009).abs() < 1e-10);
        assert!((adjustment.apply(0.01, 30, 4) - 0.01).abs() < 1e-10); // No factor for duration 4
    }

    #[test]
    fn test_custom_lookup() {
        let mut lookup = HashMap::new();
        lookup.insert((30, 1), 0.85);
        lookup.insert((30, 2), 0.87);
        lookup.insert((40, 1), 0.90);
        lookup.insert((40, 2), 0.92);

        let adjustment = MortalityAdjustment::new(
            "Custom A/E Ratios".to_string(),
            AdjustmentType::CustomLookup(lookup),
        );

        // Test specific lookups
        assert!((adjustment.apply(0.01, 30, 1) - 0.0085).abs() < 1e-10);
        assert!((adjustment.apply(0.01, 30, 2) - 0.0087).abs() < 1e-10);
        assert!((adjustment.apply(0.01, 40, 1) - 0.009).abs() < 1e-10);
        assert!((adjustment.apply(0.01, 50, 1) - 0.01).abs() < 1e-10); // Not in lookup
    }

    #[test]
    fn test_trend_projection() {
        let adjustment = MortalityAdjustment::new(
            "Mortality Improvement".to_string(),
            AdjustmentType::TrendProjection {
                base_factor: 0.95,
                annual_improvement: -0.02, // 2% annual improvement
                max_years: 10,
            },
        );

        // Test improvement over time
        let base_rate = 0.01;

        // Year 1: 0.95 * (1 - 0.02)^1 = 0.95 * 0.98 = 0.931
        let year1_rate = adjustment.apply(base_rate, 30, 1);
        assert!((year1_rate - 0.00931).abs() < 0.00001);

        // Year 5: 0.95 * (1 - 0.02)^5 = 0.95 * 0.9039 = 0.8587
        let year5_rate = adjustment.apply(base_rate, 30, 5);
        assert!((year5_rate - 0.008587).abs() < 0.00001);

        // Year 10 (max): 0.95 * (1 - 0.02)^10 = 0.95 * 0.8171 = 0.7762
        let year10_rate = adjustment.apply(base_rate, 30, 10);
        assert!((year10_rate - 0.007762).abs() < 0.00001);

        // Year 15 (capped at 10): Same as year 10
        let year15_rate = adjustment.apply(base_rate, 30, 15);
        assert_eq!(year15_rate, year10_rate);
    }

    #[test]
    fn test_age_range() {
        let range = AgeRange::new(25, 45);

        assert!(!range.contains(24));
        assert!(range.contains(25));
        assert!(range.contains(35));
        assert!(range.contains(45));
        assert!(!range.contains(46));
    }

    #[test]
    fn test_multiple_adjustments_sequential() {
        use crate::mortality::base_table::MortalityTable;
        use crate::mortality::{MortalityLookupParams, PrecomputedMortalityTable};

        // Create a simple base table
        let rates = vec![0.01, 0.02, 0.03, 0.04];
        let base = MortalityTable::new(rates, 30, 31, 2, 0);

        // Apply multiple adjustments
        let adjustments = vec![
            MortalityAdjustment::new("Experience".to_string(), AdjustmentType::OverallFactor(0.9)),
            MortalityAdjustment::new("Margin".to_string(), AdjustmentType::OverallFactor(1.05)),
        ];

        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&base, &adjustments);

        // Should apply both factors: 0.01 * 0.9 * 1.05 = 0.00945
        assert_eq!(
            precomputed
                .base_rate(&MortalityLookupParams {
                    issue_age: 30,
                    policy_year: 1
                })
                .unwrap(),
            0.01 * 0.9 * 1.05
        );
        assert_eq!(
            precomputed
                .base_rate(&MortalityLookupParams {
                    issue_age: 31,
                    policy_year: 2
                })
                .unwrap(),
            0.04 * 0.9 * 1.05
        );
    }

    // ============ Additive Adjustment Tests ============

    #[test]
    fn test_additive_constant() {
        let adjustment = MortalityAdjustment::new(
            "Flat Extra".to_string(),
            AdjustmentType::AdditiveConstant(0.0005),
        );

        assert!((adjustment.apply(0.001, 30, 1) - 0.0015).abs() < 1e-10);
        assert!((adjustment.apply(0.002, 50, 10) - 0.0025).abs() < 1e-10);
    }

    #[test]
    fn test_additive_by_age() {
        let mut age_amounts = HashMap::new();
        age_amounts.insert(60, 0.001);
        age_amounts.insert(65, 0.002);

        let adjustment = MortalityAdjustment::new(
            "Age Extra".to_string(),
            AdjustmentType::AdditiveByAge(age_amounts),
        );

        // Attained age 60: issue 60, policy year 1
        assert!((adjustment.apply(0.001, 60, 1) - 0.002).abs() < 1e-10);

        // Attained age 65: issue 65, policy year 1
        assert!((adjustment.apply(0.001, 65, 1) - 0.003).abs() < 1e-10);

        // Unmapped age gets 0.0
        assert!((adjustment.apply(0.001, 50, 1) - 0.001).abs() < 1e-10);
    }

    #[test]
    fn test_additive_by_age_group() {
        let ranges = vec![
            (AgeRange::new(60, 69), 0.001),
            (AgeRange::new(70, 79), 0.002),
        ];

        let adjustment = MortalityAdjustment::new(
            "Age Group Extra".to_string(),
            AdjustmentType::AdditiveByAgeGroup(ranges),
        );

        // Within first range
        assert!((adjustment.apply(0.001, 65, 1) - 0.002).abs() < 1e-10);

        // Within second range
        assert!((adjustment.apply(0.001, 75, 1) - 0.003).abs() < 1e-10);

        // Outside all ranges
        assert!((adjustment.apply(0.001, 50, 1) - 0.001).abs() < 1e-10);
    }

    #[test]
    fn test_is_additive() {
        assert!(AdjustmentType::AdditiveConstant(0.001).is_additive());

        let mut amounts = HashMap::new();
        amounts.insert(60, 0.001);
        assert!(AdjustmentType::AdditiveByAge(amounts).is_additive());

        let ranges = vec![(AgeRange::new(60, 70), 0.001)];
        assert!(AdjustmentType::AdditiveByAgeGroup(ranges).is_additive());

        assert!(!AdjustmentType::OverallFactor(0.9).is_additive());
    }

    #[test]
    fn test_is_multiplicative() {
        assert!(AdjustmentType::OverallFactor(0.9).is_multiplicative());
        assert!(!AdjustmentType::AdditiveConstant(0.001).is_multiplicative());
    }

    #[test]
    fn test_age_group_factors_validation_rejects_overlapping_ranges() {
        let mut disjoint = HashMap::new();
        disjoint.insert(AgeRange::new(20, 39), 0.8);
        disjoint.insert(AgeRange::new(40, 59), 0.9);
        let ok_adj = MortalityAdjustment::new(
            "Disjoint".to_string(),
            AdjustmentType::AgeGroupFactors(disjoint),
        );
        assert!(ok_adj.validate().is_ok());

        let mut overlapping = HashMap::new();
        overlapping.insert(AgeRange::new(20, 40), 0.8);
        overlapping.insert(AgeRange::new(40, 59), 0.9);
        let bad_adj = MortalityAdjustment::new(
            "Overlapping".to_string(),
            AdjustmentType::AgeGroupFactors(overlapping),
        );
        let err = bad_adj.validate().unwrap_err().to_string();
        assert!(err.contains("overlapping age ranges"), "{err}");

        let mut inverted = HashMap::new();
        inverted.insert(AgeRange::new(50, 40), 0.8);
        let inv_adj = MortalityAdjustment::new(
            "Inverted".to_string(),
            AdjustmentType::AgeGroupFactors(inverted),
        );
        assert!(inv_adj.validate().is_err());
    }

    #[test]
    fn test_adjustment_validation_rejects_non_finite_values() {
        let cases = vec![
            AdjustmentType::OverallFactor(f64::NAN),
            AdjustmentType::OverallFactor(f64::INFINITY),
            AdjustmentType::AdditiveConstant(f64::NEG_INFINITY),
            AdjustmentType::TrendProjection {
                base_factor: f64::NAN,
                annual_improvement: 0.01,
                max_years: 20,
            },
            AdjustmentType::TrendProjection {
                base_factor: 1.0,
                annual_improvement: f64::INFINITY,
                max_years: 20,
            },
        ];
        for adj_type in cases {
            let adj = MortalityAdjustment::new("NonFinite".to_string(), adj_type);
            assert!(adj.validate().is_err(), "expected error for {adj:?}");
        }
    }
}
