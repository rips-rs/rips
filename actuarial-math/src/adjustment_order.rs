//! Adjustment Order Control
//!
//! This module provides the `AdjustmentOrder` enum for controlling how
//! multiplicative and additive adjustments are applied to base rates.
//!
//! # Background
//!
//! When applying multiple adjustments to a base rate, the order of operations
//! can significantly affect the result. This is particularly important in
//! actuarial contexts where:
//!
//! - Multiplicative factors represent percentage adjustments (e.g., 0.92 for 8% reduction)
//! - Additive factors represent flat additions (e.g., +0.001 flat extra mortality)
//!
//! # Examples
//!
//! ```rust
//! use actuarial_math::AdjustmentOrder;
//!
//! let base_rate = 0.01;  // 1% base mortality
//! let mult_factor = 0.90;  // 10% reduction
//! let add_factor = 0.002;  // 0.2% flat extra
//!
//! // MultiplicativeFirst: (base * mult) + add = (0.01 * 0.90) + 0.002 = 0.011
//! let result1 = AdjustmentOrder::MultiplicativeFirst.apply(base_rate, mult_factor, add_factor);
//!
//! // AdditiveFirst: (base + add) * mult = (0.01 + 0.002) * 0.90 = 0.0108
//! let result2 = AdjustmentOrder::AdditiveFirst.apply(base_rate, mult_factor, add_factor);
//! ```

use serde::{Deserialize, Serialize};

/// Controls the order in which multiplicative and additive adjustments are applied.
///
/// This enum provides a universal pattern for adjustment ordering across all
/// assumption types (mortality, lapse, disability, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum AdjustmentOrder {
    /// Apply multiplicative adjustments first, then additive.
    /// Formula: `(base * multiplicative) + additive`
    ///
    /// This is the most common approach and is the default.
    /// Use when flat extras should be added after percentage adjustments.
    #[default]
    MultiplicativeFirst,

    /// Apply additive adjustments first, then multiplicative.
    /// Formula: `(base + additive) * multiplicative`
    ///
    /// Use when percentage adjustments should apply to the total including flat extras.
    AdditiveFirst,

    /// Apply adjustments in the exact order they appear in the vector.
    /// Each adjustment is applied sequentially to the running total.
    ///
    /// Use when precise control over adjustment order is needed.
    Sequential,
}

impl AdjustmentOrder {
    /// Apply multiplicative and additive adjustments to a base rate.
    ///
    /// # Arguments
    /// * `base` - The base rate to adjust
    /// * `multiplicative` - The multiplicative factor (1.0 = no change)
    /// * `additive` - The additive factor (0.0 = no change)
    ///
    /// # Returns
    /// The adjusted rate
    ///
    /// # Note
    /// For `Sequential` order, this method treats multiplicative as first,
    /// then additive. Use `apply_sequential` for full control.
    pub fn apply(&self, base: f64, multiplicative: f64, additive: f64) -> f64 {
        match self {
            AdjustmentOrder::MultiplicativeFirst => (base * multiplicative) + additive,
            AdjustmentOrder::AdditiveFirst => (base + additive) * multiplicative,
            AdjustmentOrder::Sequential => (base * multiplicative) + additive,
        }
    }

    /// Apply a sequence of adjustments in order.
    ///
    /// # Arguments
    /// * `base` - The base rate to adjust
    /// * `adjustments` - Slice of (is_multiplicative, factor) tuples
    ///
    /// # Returns
    /// The adjusted rate after all adjustments
    pub fn apply_sequential(&self, base: f64, adjustments: &[(bool, f64)]) -> f64 {
        match self {
            AdjustmentOrder::Sequential => adjustments.iter().fold(
                base,
                |acc, (is_mult, factor)| {
                    if *is_mult { acc * factor } else { acc + factor }
                },
            ),
            _ => {
                // For non-sequential, separate and apply in order
                let mult_product: f64 = adjustments
                    .iter()
                    .filter(|(is_mult, _)| *is_mult)
                    .map(|(_, f)| f)
                    .product();
                let add_sum: f64 = adjustments
                    .iter()
                    .filter(|(is_mult, _)| !*is_mult)
                    .map(|(_, f)| f)
                    .sum();
                self.apply(base, mult_product, add_sum)
            }
        }
    }

    /// Returns the name of this adjustment order
    pub fn name(&self) -> &'static str {
        match self {
            AdjustmentOrder::MultiplicativeFirst => "MultiplicativeFirst",
            AdjustmentOrder::AdditiveFirst => "AdditiveFirst",
            AdjustmentOrder::Sequential => "Sequential",
        }
    }
}

impl std::fmt::Display for AdjustmentOrder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_multiplicative_first() {
        let order = AdjustmentOrder::MultiplicativeFirst;
        let result = order.apply(0.01, 0.90, 0.002);
        assert!((result - 0.011).abs() < 1e-10);
    }

    #[test]
    fn test_additive_first() {
        let order = AdjustmentOrder::AdditiveFirst;
        let result = order.apply(0.01, 0.90, 0.002);
        assert!((result - 0.0108).abs() < 1e-10);
    }

    #[test]
    fn test_default_is_multiplicative_first() {
        assert_eq!(
            AdjustmentOrder::default(),
            AdjustmentOrder::MultiplicativeFirst
        );
    }

    #[test]
    fn test_sequential_adjustments() {
        let order = AdjustmentOrder::Sequential;
        let adjustments = vec![
            (true, 0.90),   // multiply by 0.90
            (false, 0.001), // add 0.001
            (true, 1.10),   // multiply by 1.10
        ];
        let result = order.apply_sequential(0.01, &adjustments);
        // ((0.01 * 0.90) + 0.001) * 1.10 = (0.009 + 0.001) * 1.10 = 0.011
        assert!((result - 0.011).abs() < 1e-10);
    }

    #[test]
    fn test_display() {
        assert_eq!(
            AdjustmentOrder::MultiplicativeFirst.to_string(),
            "MultiplicativeFirst"
        );
        assert_eq!(AdjustmentOrder::AdditiveFirst.to_string(), "AdditiveFirst");
        assert_eq!(AdjustmentOrder::Sequential.to_string(), "Sequential");
    }
}
