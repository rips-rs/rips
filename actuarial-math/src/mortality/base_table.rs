//! Base mortality table implementations optimized for actuarial calculations
//!
//! Provides both raw mortality tables and pre-computed tables where company
//! adjustments have been applied for maximum performance during valuation runs.

use std::collections::HashMap;

/// Lookup parameters for mortality rate queries
///
/// Mortality tables use (issue_age, policy_year) indexing for select tables.
/// This is the natural indexing for mortality and cannot be simplified without
/// losing critical information.
///
/// # Design Note
/// These parameters are minimal by design. Dimensions like sex, underwriting class,
/// and smoker status are handled through table selection (using the adjustment layer
/// to build dimension-specific tables), not runtime parameters.
///
/// Usage:
/// ```rust
/// use actuarial_math::mortality::MortalityLookupParams;
///
/// let params = MortalityLookupParams {
///     issue_age: 35,
///     policy_year: 10,
/// };
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MortalityLookupParams {
    /// Issue age of the policy
    pub issue_age: u32,

    /// Policy year (years since policy issue, starting at 1)
    pub policy_year: u32,
}

impl MortalityLookupParams {
    /// Create new lookup parameters
    pub fn new(issue_age: u32, policy_year: u32) -> Self {
        Self {
            issue_age,
            policy_year,
        }
    }
}

/// Raw mortality table with dense array storage for cache efficiency
///
/// Uses (issue_age, duration) indexing via offset calculation.
/// Memory layout: contiguous f64 array for optimal cache performance.
///
/// Usage:
/// ```rust
/// use actuarial_math::mortality::{MortalityTable, MortalityLookupParams};
///
/// // Load from external source (JSON, database, etc.)
/// let rates_vec = vec![0.001; 6600]; // Example: 66 ages x 100 years
/// let cso_2017 = MortalityTable::new(
///     rates_vec,
///     20,  // min_issue_age
///     85,  // max_issue_age
///     100, // max_policy_year
///     25,  // select_period_length
/// );
///
/// let params = MortalityLookupParams { issue_age: 35, policy_year: 10 };
/// let qx = cso_2017.base_rate(&params).unwrap(); // Issue age 35, policy year 10
/// assert!(qx > 0.0 && qx <= 1.0);
/// ```
#[derive(Debug, Clone)]
pub struct MortalityTable {
    /// Flat array of mortality rates for cache efficiency
    rates: Vec<f64>,

    /// Minimum issue age supported (e.g., 20)
    pub min_issue_age: u32,

    /// Maximum issue age supported (calculated from min + age_range)
    pub max_issue_age: u32,

    /// Maximum policy year supported (e.g., 100)
    pub max_policy_year: u32,

    /// Length of select period (0 for ultimate-only tables)
    pub select_period_length: u32,
}

impl MortalityTable {
    pub fn new(
        rates: Vec<f64>,
        min_issue_age: u32,
        max_issue_age: u32,
        max_policy_year: u32,
        select_period_length: u32,
    ) -> Self {
        // Validate all rates are finite and within [0, 1]
        for (i, &rate) in rates.iter().enumerate() {
            if !rate.is_finite() || !(0.0..=1.0).contains(&rate) {
                tracing::warn!(
                    index = i,
                    rate,
                    "mortality rate outside [0,1] range or non-finite"
                );
            }
        }

        Self {
            rates,
            min_issue_age,
            max_issue_age,
            max_policy_year,
            select_period_length,
        }
    }

    /// Create a mortality table from per-1000 rates.
    ///
    /// Input rates are per 1,000 (e.g., 1.5 = 1.5 deaths per 1,000 lives).
    /// They are divided by 1,000 to store as probabilities (0.0-1.0).
    pub fn from_per_thousand(
        rates_per_thousand: Vec<f64>,
        min_issue_age: u32,
        max_issue_age: u32,
        max_policy_year: u32,
        select_period_length: u32,
    ) -> Self {
        let rates: Vec<f64> = rates_per_thousand.iter().map(|r| r / 1000.0).collect();
        Self::new(
            rates,
            min_issue_age,
            max_issue_age,
            max_policy_year,
            select_period_length,
        )
    }

    /// Calculate array offset for (issue_age, policy_year) lookup
    pub(crate) fn calculate_offset(&self, issue_age: u32, policy_year: u32) -> Option<usize> {
        if issue_age < self.min_issue_age
            || issue_age > self.max_issue_age
            || policy_year == 0
            || policy_year > self.max_policy_year
        {
            return None;
        }

        let age_index = (issue_age - self.min_issue_age) as usize;
        let policy_year_index = (policy_year - 1) as usize;
        let width = self.max_policy_year as usize;

        // Use checked arithmetic to prevent overflow
        age_index
            .checked_mul(width)
            .and_then(|base| base.checked_add(policy_year_index))
            .filter(|&offset| offset < self.rates.len())
    }

    /// Get mortality rate using parameter object (v0.6.0+)
    ///
    /// This is the new standardized API for mortality rate lookups.
    ///
    /// # Arguments
    /// * `params` - Lookup parameters containing issue_age and policy_year
    ///
    /// # Returns
    /// * `Some(rate)` - The mortality rate if available
    /// * `None` - If parameters are out of range
    ///
    /// # Example
    /// ```rust
    /// use actuarial_math::mortality::{MortalityTable, MortalityLookupParams};
    ///
    /// # let rates = vec![0.001; 660];
    /// # let table = MortalityTable::new(rates, 20, 85, 10, 5);
    /// let params = MortalityLookupParams {
    ///     issue_age: 35,
    ///     policy_year: 10,
    /// };
    /// let rate = table.base_rate(&params);
    /// ```
    pub fn base_rate(&self, params: &MortalityLookupParams) -> Option<f64> {
        self.calculate_offset(params.issue_age, params.policy_year)
            .and_then(|offset| self.rates.get(offset))
            .copied()
            .map(|rate| rate.clamp(0.0, 1.0))
    }

    /// Create ultimate-only table from age-indexed rates
    pub fn ultimate_only(
        ultimate_rates: HashMap<u32, f64>,
        min_issue_age: u32,
        max_issue_age: u32,
        max_policy_year: u32,
    ) -> Self {
        let mut rates = Vec::new();

        for issue_age in min_issue_age..=max_issue_age {
            for policy_year in 1..=max_policy_year {
                let attained_age = issue_age + policy_year - 1;
                let rate = ultimate_rates.get(&attained_age).copied().unwrap_or(0.0);
                rates.push(rate);
            }
        }

        Self::new(rates, min_issue_age, max_issue_age, max_policy_year, 0)
    }

    /// Get memory size in bytes
    pub fn get_memory_size(&self) -> usize {
        self.rates.len() * std::mem::size_of::<f64>() + std::mem::size_of::<Self>()
    }

    /// Get minimum age
    pub fn min_age(&self) -> u32 {
        self.min_issue_age
    }

    /// Get maximum age
    pub fn max_age(&self) -> u32 {
        self.max_issue_age
    }

    /// Get select period
    pub fn select_period(&self) -> u32 {
        self.select_period_length
    }
}

/// Pre-computed mortality table with all company adjustments applied
///
/// This represents the final mortality rates after applying all company-specific
/// adjustments (experience studies, credibility, margins, etc.). Individual
/// policy underwriting is applied separately during calculations.
///
/// Usage:
/// ```rust
/// use actuarial_math::mortality::{MortalityTable, PrecomputedMortalityTable, MortalityAdjustment, AdjustmentType, MortalityLookupParams};
///
/// let rates_vec = vec![0.001; 6600];
/// let raw_cso_table = MortalityTable::new(rates_vec, 20, 85, 100, 25);
///
/// let company_adjustments = vec![
///     MortalityAdjustment::new("Experience".to_string(), AdjustmentType::OverallFactor(0.95)),
/// ];
///
/// // Pre-compute company-adjusted table once per valuation run
/// let adjusted_table = PrecomputedMortalityTable::from_base_and_adjustments(
///     &raw_cso_table,
///     &company_adjustments,
/// );
///
/// // Fast lookups during parallel processing
/// let params = MortalityLookupParams { issue_age: 35, policy_year: 10 };
/// let rate = adjusted_table.base_rate(&params).unwrap();
/// assert!(rate > 0.0);
/// ```
#[derive(Debug, Clone)]
pub struct PrecomputedMortalityTable {
    /// Final adjusted rates - no runtime adjustment logic needed
    rates: Vec<f64>,
    min_issue_age: u32,
    max_issue_age: u32,
    max_policy_year: u32,
}

impl PrecomputedMortalityTable {
    /// Create pre-computed table with explicit adjustment order control
    ///
    /// This method allows precise control over how multiplicative and additive
    /// adjustments are combined.
    ///
    /// # Arguments
    /// * `base` - The base mortality table
    /// * `adjustments` - Vector of adjustments to apply
    /// * `order` - Controls multiplicative vs additive ordering
    ///
    /// # Examples
    /// ```
    /// use actuarial_math::mortality::{MortalityTable, PrecomputedMortalityTable, MortalityAdjustment, AdjustmentType};
    /// use actuarial_math::AdjustmentOrder;
    ///
    /// let rates = vec![0.001; 100];
    /// let base = MortalityTable::new(rates, 20, 29, 10, 0);
    ///
    /// let adjustments = vec![
    ///     MortalityAdjustment::new("Experience".to_string(), AdjustmentType::OverallFactor(0.9)),
    ///     MortalityAdjustment::new("Margin".to_string(), AdjustmentType::AdditiveConstant(0.0001)),
    /// ];
    ///
    /// // Standard: multiply first, then add
    /// let table = PrecomputedMortalityTable::from_base_and_adjustments_with_order(
    ///     &base,
    ///     &adjustments,
    ///     AdjustmentOrder::MultiplicativeFirst,
    /// );
    /// ```
    pub fn from_base_and_adjustments_with_order(
        base: &MortalityTable,
        adjustments: &[crate::mortality::MortalityAdjustment],
        order: crate::AdjustmentOrder,
    ) -> Self {
        // Validate table dimensions to prevent resource exhaustion
        let num_ages = base
            .max_issue_age
            .saturating_sub(base.min_issue_age)
            .saturating_add(1);
        let total_cells = (num_ages as u64).saturating_mul(base.max_policy_year as u64);

        const MAX_CELLS: u64 = 100_000_000; // 100M cells max (~800MB at 8 bytes/cell)

        if total_cells > MAX_CELLS {
            panic!(
                "Mortality table too large: {} ages x {} years = {} cells exceeds maximum of {} cells (~800MB). \
                Consider splitting into multiple smaller tables or using streaming computation.",
                num_ages, base.max_policy_year, total_cells, MAX_CELLS
            );
        }

        // Pre-order and pre-flatten age-range adjustments once before the
        // `issue_age × policy_year` grid loop so every cell runs O(1) lookups.
        enum CompiledAdj<'a> {
            DenseMult {
                by_age: [f64; 122],
                fallback: &'a crate::mortality::AdjustmentType,
            },
            DenseAdd {
                by_age: [f64; 122],
                fallback: &'a crate::mortality::AdjustmentType,
            },
            Direct(&'a crate::mortality::AdjustmentType),
        }

        fn compile_adj(adj: &crate::mortality::MortalityAdjustment) -> CompiledAdj<'_> {
            use crate::mortality::AdjustmentType;
            match &adj.adjustment_type {
                AdjustmentType::AgeGroupFactors(map) => {
                    let mut by_age = [1.0_f64; 122];
                    for (age, slot) in by_age.iter_mut().enumerate() {
                        if let Some((_, &f)) = map.iter().find(|(r, _)| r.contains(age as u32)) {
                            *slot = f;
                        }
                    }
                    CompiledAdj::DenseMult {
                        by_age,
                        fallback: &adj.adjustment_type,
                    }
                }
                AdjustmentType::AdditiveByAgeGroup(ranges) => {
                    let mut by_age = [0.0_f64; 122];
                    for (age, slot) in by_age.iter_mut().enumerate() {
                        if let Some((_, amt)) = ranges.iter().find(|(r, _)| r.contains(age as u32))
                        {
                            *slot = *amt;
                        }
                    }
                    CompiledAdj::DenseAdd {
                        by_age,
                        fallback: &adj.adjustment_type,
                    }
                }
                other => CompiledAdj::Direct(other),
            }
        }

        let ordered_adjs: Vec<CompiledAdj<'_>> = match order {
            crate::AdjustmentOrder::MultiplicativeFirst => adjustments
                .iter()
                .filter(|a| a.adjustment_type.is_multiplicative())
                .chain(
                    adjustments
                        .iter()
                        .filter(|a| a.adjustment_type.is_additive()),
                )
                .map(compile_adj)
                .collect(),
            crate::AdjustmentOrder::AdditiveFirst => adjustments
                .iter()
                .filter(|a| a.adjustment_type.is_additive())
                .chain(
                    adjustments
                        .iter()
                        .filter(|a| a.adjustment_type.is_multiplicative()),
                )
                .map(compile_adj)
                .collect(),
            crate::AdjustmentOrder::Sequential => adjustments.iter().map(compile_adj).collect(),
        };

        let mut final_rates = Vec::with_capacity(total_cells as usize);

        for issue_age in base.min_issue_age..=base.max_issue_age {
            for policy_year in 1..=base.max_policy_year {
                let mut rate = base
                    .base_rate(&MortalityLookupParams {
                        issue_age,
                        policy_year,
                    })
                    .unwrap_or(0.0);

                if !ordered_adjs.is_empty() {
                    let attained_age = (issue_age + policy_year - 1) as usize;
                    for adj in &ordered_adjs {
                        rate = match adj {
                            CompiledAdj::DenseMult { by_age, fallback } => {
                                if attained_age < by_age.len() {
                                    rate * by_age[attained_age]
                                } else {
                                    fallback.apply(rate, issue_age, policy_year)
                                }
                            }
                            CompiledAdj::DenseAdd { by_age, fallback } => {
                                if attained_age < by_age.len() {
                                    rate + by_age[attained_age]
                                } else {
                                    fallback.apply(rate, issue_age, policy_year)
                                }
                            }
                            CompiledAdj::Direct(a) => a.apply(rate, issue_age, policy_year),
                        };
                    }
                }

                assert!(
                    rate.is_finite(),
                    "precomputed mortality rate at issue_age={issue_age}, policy_year={policy_year} is non-finite ({rate})"
                );
                final_rates.push(rate.clamp(0.0, 1.0));
            }
        }

        Self {
            rates: final_rates,
            min_issue_age: base.min_issue_age,
            max_issue_age: base.max_issue_age,
            max_policy_year: base.max_policy_year,
        }
    }

    /// Create pre-computed table with default adjustment order (MultiplicativeFirst)
    ///
    /// This is the backward-compatible version that defaults to the standard
    /// actuarial convention of multiplying first, then adding.
    ///
    /// # Examples
    /// ```
    /// use actuarial_math::mortality::{MortalityTable, PrecomputedMortalityTable, MortalityAdjustment, AdjustmentType};
    ///
    /// let rates = vec![0.001; 100];
    /// let base = MortalityTable::new(rates, 20, 29, 10, 0);
    ///
    /// let adjustments = vec![
    ///     MortalityAdjustment::new("Experience".to_string(), AdjustmentType::OverallFactor(0.9)),
    /// ];
    ///
    /// // Uses MultiplicativeFirst by default
    /// let table = PrecomputedMortalityTable::from_base_and_adjustments(&base, &adjustments);
    /// ```
    pub fn from_base_and_adjustments(
        base: &MortalityTable,
        adjustments: &[crate::mortality::MortalityAdjustment],
    ) -> Self {
        Self::from_base_and_adjustments_with_order(
            base,
            adjustments,
            crate::AdjustmentOrder::default(),
        )
    }

    /// Calculate array offset - same logic as base table
    pub(crate) fn calculate_offset(&self, issue_age: u32, policy_year: u32) -> Option<usize> {
        if issue_age < self.min_issue_age
            || issue_age > self.max_issue_age
            || policy_year == 0
            || policy_year > self.max_policy_year
        {
            return None;
        }

        let age_index = (issue_age - self.min_issue_age) as usize;
        let policy_year_index = (policy_year - 1) as usize;
        let width = self.max_policy_year as usize;

        Some(age_index * width + policy_year_index)
    }

    /// Get mortality rate using parameter object (v0.6.0+)
    ///
    /// This is the new standardized API for mortality rate lookups.
    ///
    /// # Arguments
    /// * `params` - Lookup parameters containing issue_age and policy_year
    ///
    /// # Returns
    /// * `Some(rate)` - The pre-computed mortality rate if available
    /// * `None` - If parameters are out of range
    pub fn base_rate(&self, params: &MortalityLookupParams) -> Option<f64> {
        self.calculate_offset(params.issue_age, params.policy_year)
            .and_then(|offset| self.rates.get(offset))
            .copied()
            .filter(|rate| rate.is_finite())
            .map(|rate| rate.clamp(0.0, 1.0))
    }

    /// Return the maximum policy year covered by this pre-computed table.
    pub fn max_policy_year(&self) -> u32 {
        self.max_policy_year
    }

    /// Return a new table with all rates scaled by the given factor, clamped to `[0.0, 1.0]`.
    pub fn scaled(&self, factor: f64) -> Self {
        assert!(
            factor.is_finite() && factor >= 0.0,
            "mortality scaling factor must be finite and non-negative, got {factor}"
        );
        let rates = self
            .rates
            .iter()
            .map(|&r| (r * factor).clamp(0.0, 1.0))
            .collect();
        Self {
            rates,
            min_issue_age: self.min_issue_age,
            max_issue_age: self.max_issue_age,
            max_policy_year: self.max_policy_year,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mortality_lookup_params() {
        let params = MortalityLookupParams {
            issue_age: 35,
            policy_year: 10,
        };

        assert_eq!(params.issue_age, 35);
        assert_eq!(params.policy_year, 10);

        // Test Copy trait
        let params2 = params;
        assert_eq!(params2.issue_age, 35);
        assert_eq!(params.issue_age, 35); // Original still accessible

        // Test PartialEq
        assert_eq!(params, params2);
    }

    #[test]
    fn test_mortality_table_base_rate() {
        let rates = vec![
            0.001, 0.002, 0.003, // Age 20
            0.002, 0.003, 0.004, // Age 21
            0.003, 0.004, 0.005, // Age 22
        ];

        let table = MortalityTable::new(rates, 20, 22, 3, 2);

        // Test base_rate with parameter object
        let params = MortalityLookupParams {
            issue_age: 20,
            policy_year: 1,
        };
        assert_eq!(table.base_rate(&params), Some(0.001));

        let params = MortalityLookupParams {
            issue_age: 21,
            policy_year: 2,
        };
        assert_eq!(table.base_rate(&params), Some(0.003));

        let params = MortalityLookupParams {
            issue_age: 22,
            policy_year: 3,
        };
        assert_eq!(table.base_rate(&params), Some(0.005));

        // Test out of range
        let params = MortalityLookupParams {
            issue_age: 19,
            policy_year: 1,
        };
        assert_eq!(table.base_rate(&params), None);
    }

    #[test]
    fn test_precomputed_table_base_rate() {
        use crate::mortality::{AdjustmentType, MortalityAdjustment};

        let rates = vec![0.001, 0.002, 0.003, 0.002, 0.003, 0.004];

        let base = MortalityTable::new(rates, 20, 21, 3, 2);

        // Apply a 90% factor (10% improvement)
        let adjustments = vec![MortalityAdjustment::new(
            "Experience".to_string(),
            AdjustmentType::OverallFactor(0.9),
        )];

        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&base, &adjustments);

        // Test base_rate with parameter object
        let params = MortalityLookupParams {
            issue_age: 20,
            policy_year: 1,
        };
        assert_eq!(precomputed.base_rate(&params), Some(0.001 * 0.9));

        let params = MortalityLookupParams {
            issue_age: 21,
            policy_year: 3,
        };
        assert_eq!(precomputed.base_rate(&params), Some(0.004 * 0.9));
    }

    #[test]
    fn test_mortality_table_creation() {
        // Create a simple 3x3 mortality table for testing
        // Ages 20-22, durations 1-3
        let rates = vec![
            0.001, 0.002, 0.003, // Age 20
            0.002, 0.003, 0.004, // Age 21
            0.003, 0.004, 0.005, // Age 22
        ];

        let table = MortalityTable::new(rates.clone(), 20, 22, 3, 2);

        assert_eq!(table.min_issue_age, 20);
        assert_eq!(table.max_issue_age, 22);
        assert_eq!(table.max_policy_year, 3);
        assert_eq!(table.select_period_length, 2);
    }

    #[test]
    fn test_mortality_table_get_rate() {
        let rates = vec![
            0.001, 0.002, 0.003, // Age 20
            0.002, 0.003, 0.004, // Age 21
            0.003, 0.004, 0.005, // Age 22
        ];

        let table = MortalityTable::new(rates, 20, 22, 3, 2);

        // Test valid lookups
        assert_eq!(
            table.base_rate(&MortalityLookupParams {
                issue_age: 20,
                policy_year: 1
            }),
            Some(0.001)
        );
        assert_eq!(
            table.base_rate(&MortalityLookupParams {
                issue_age: 21,
                policy_year: 2
            }),
            Some(0.003)
        );
        assert_eq!(
            table.base_rate(&MortalityLookupParams {
                issue_age: 22,
                policy_year: 3
            }),
            Some(0.005)
        );

        // Test edge cases
        assert_eq!(
            table.base_rate(&MortalityLookupParams {
                issue_age: 19,
                policy_year: 1
            }),
            None
        ); // Below min age
        assert_eq!(
            table.base_rate(&MortalityLookupParams {
                issue_age: 23,
                policy_year: 1
            }),
            None
        ); // Above max age
        assert_eq!(
            table.base_rate(&MortalityLookupParams {
                issue_age: 20,
                policy_year: 0
            }),
            None
        ); // Duration 0
        assert_eq!(
            table.base_rate(&MortalityLookupParams {
                issue_age: 20,
                policy_year: 4
            }),
            None
        ); // Beyond max duration
    }

    #[test]
    fn test_calculate_offset() {
        // Create a properly sized rates vector for testing offset calculation
        // Need (max_age - min_age + 1) * max_policy_year = 6 * 10 = 60 rates
        let rates = vec![0.0; 60];
        let table = MortalityTable::new(rates, 20, 25, 10, 5);

        // Test offset calculation
        assert_eq!(table.calculate_offset(20, 1), Some(0));
        assert_eq!(table.calculate_offset(20, 10), Some(9));
        assert_eq!(table.calculate_offset(21, 1), Some(10));
        assert_eq!(table.calculate_offset(25, 10), Some(59));

        // Test invalid inputs
        assert_eq!(table.calculate_offset(19, 1), None);
        assert_eq!(table.calculate_offset(26, 1), None);
        assert_eq!(table.calculate_offset(20, 0), None);
        assert_eq!(table.calculate_offset(20, 11), None);
    }

    #[test]
    fn test_ultimate_only_table() {
        let mut ultimate_rates = HashMap::new();
        ultimate_rates.insert(20, 0.001);
        ultimate_rates.insert(21, 0.0015);
        ultimate_rates.insert(22, 0.002);
        ultimate_rates.insert(23, 0.0025);
        ultimate_rates.insert(24, 0.003);

        let table = MortalityTable::ultimate_only(ultimate_rates, 20, 22, 3);

        // Check that rates are properly mapped by attained age
        assert_eq!(
            table.base_rate(&MortalityLookupParams {
                issue_age: 20,
                policy_year: 1
            }),
            Some(0.001)
        ); // Age 20, duration 1 = attained age 20
        assert_eq!(
            table.base_rate(&MortalityLookupParams {
                issue_age: 20,
                policy_year: 2
            }),
            Some(0.0015)
        ); // Age 20, duration 2 = attained age 21
        assert_eq!(
            table.base_rate(&MortalityLookupParams {
                issue_age: 21,
                policy_year: 2
            }),
            Some(0.002)
        ); // Age 21, duration 2 = attained age 22
        assert_eq!(
            table.base_rate(&MortalityLookupParams {
                issue_age: 22,
                policy_year: 3
            }),
            Some(0.003)
        ); // Age 22, duration 3 = attained age 24

        // Check select period is 0 for ultimate-only
        assert_eq!(table.select_period_length, 0);
    }

    #[test]
    fn test_precomputed_table_from_base() {
        let rates = vec![0.001, 0.002, 0.003, 0.002, 0.003, 0.004];

        let base = MortalityTable::new(rates, 20, 21, 3, 2);
        let adjustments = vec![]; // No adjustments for this test

        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&base, &adjustments);

        // Should match base table when no adjustments
        assert_eq!(
            precomputed.base_rate(&MortalityLookupParams {
                issue_age: 20,
                policy_year: 1
            }),
            Some(0.001)
        );
        assert_eq!(
            precomputed.base_rate(&MortalityLookupParams {
                issue_age: 21,
                policy_year: 3
            }),
            Some(0.004)
        );
    }

    #[test]
    fn test_precomputed_table_with_adjustments() {
        use crate::mortality::{AdjustmentType, MortalityAdjustment};

        let rates = vec![0.001, 0.002, 0.003, 0.002, 0.003, 0.004];

        let base = MortalityTable::new(rates, 20, 21, 3, 2);

        // Apply a 90% factor (10% improvement)
        let adjustments = vec![MortalityAdjustment::new(
            "Experience".to_string(),
            AdjustmentType::OverallFactor(0.9),
        )];

        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&base, &adjustments);

        // Rates should be 90% of original
        assert_eq!(
            precomputed.base_rate(&MortalityLookupParams {
                issue_age: 20,
                policy_year: 1
            }),
            Some(0.001 * 0.9)
        );
        assert_eq!(
            precomputed.base_rate(&MortalityLookupParams {
                issue_age: 21,
                policy_year: 3
            }),
            Some(0.004 * 0.9)
        );
    }

    #[test]
    fn test_large_table_performance() {
        // Create a realistic-sized table (ages 20-85, 100 durations)
        let num_ages = 66;
        let num_durations = 100;
        let total_rates = num_ages * num_durations;

        // Generate rates that increase with age and decrease with duration (select effect)
        let rates: Vec<f64> = (0..total_rates)
            .map(|i| {
                let age_index = i / num_durations;
                let duration_index = i % num_durations;
                let base_rate = 0.001 * (1.0 + age_index as f64 * 0.05);
                let select_factor = if duration_index < 25 {
                    0.8 + (duration_index as f64 * 0.008)
                } else {
                    1.0
                };
                base_rate * select_factor
            })
            .collect();

        let table = MortalityTable::new(rates, 20, 85, 100, 25);

        // Test some lookups
        assert!(
            table
                .base_rate(&MortalityLookupParams {
                    issue_age: 20,
                    policy_year: 1
                })
                .unwrap()
                < table
                    .base_rate(&MortalityLookupParams {
                        issue_age: 85,
                        policy_year: 1
                    })
                    .unwrap()
        );
        assert!(
            table
                .base_rate(&MortalityLookupParams {
                    issue_age: 40,
                    policy_year: 1
                })
                .unwrap()
                < table
                    .base_rate(&MortalityLookupParams {
                        issue_age: 40,
                        policy_year: 50
                    })
                    .unwrap()
        );
    }
}
