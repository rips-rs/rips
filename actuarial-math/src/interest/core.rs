//! Core interest rate calculations
//!
//! This module provides the fundamental building blocks for interest theory calculations,
//! essential for actuarial valuations, financial mathematics, and time value of money computations.
//!
//! # Overview
//!
//! Interest rates can be expressed in multiple equivalent forms:
//! - **Effective interest rate** (i): Interest rate per period with compound interest
//! - **Nominal interest rate** (i^(m)): Stated annual rate with m compounding periods
//! - **Force of interest** (delta): Continuous compounding rate
//! - **Discount rate** (d): Reduction in present value
//!
//! # Mathematical Foundations
//!
//! ## Present Value and Accumulation
//!
//! The **accumulation factor** represents growth over time:
//! ```text
//! (1 + i)^n
//! ```
//!
//! The **present value factor** represents discounting:
//! ```text
//! v^n = 1/(1 + i)^n = (1 + i)^(-n)
//! ```
//!
//! These satisfy the fundamental relationship: `v^n * (1 + i)^n = 1`
//!
//! ## Rate Conversions
//!
//! **Nominal to effective:**
//! ```text
//! i = (1 + i^(m)/m)^m - 1
//! ```
//!
//! **Force of interest:**
//! ```text
//! delta = ln(1 + i)
//! i = e^delta - 1
//! ```
//!
//! **Discount rate:**
//! ```text
//! d = i/(1 + i) = 1 - v
//! ```
//!
//! # Examples
//!
//! ```
//! use actuarial_math::interest::core::{present_value_factor, effective_from_nominal, force_of_interest};
//!
//! // Basic present value calculation
//! let rate = 0.05; // 5% annual
//! let years = 10.0;
//! let pv = present_value_factor(rate, years).unwrap();
//! let future_value = 1000.0;
//! let present = future_value * pv; // ~$613.91
//!
//! // Convert between rate forms
//! let nominal = 0.12; // 12% nominal
//! let monthly = 12;
//! let effective = effective_from_nominal(nominal, monthly).unwrap(); // ~12.68%
//!
//! // Force of interest for continuous compounding
//! let delta = force_of_interest(0.05).unwrap(); // ~4.88%
//! ```
//!
//! # Numerical Stability
//!
//! All functions include:
//! - Range validation for rates and periods
//! - Overflow/underflow protection
//! - Special case handling (zero rates, zero periods)
//! - NaN and infinity checks

use crate::interest::error::{InterestError, InterestResult};

/// Minimum acceptable interest rate (-99%)
const MIN_RATE: f64 = -0.99;
/// Maximum acceptable interest rate (1000%)
const MAX_RATE: f64 = 10.0;
/// Epsilon for floating point comparisons
const EPSILON: f64 = 1e-10;

/// Calculate present value factor
///
/// Computes the discount factor for a given interest rate and time period:
/// ```text
/// v^n = (1 + i)^(-n) = 1/(1 + i)^n
/// ```
///
/// where:
/// - v = present value factor
/// - i = effective interest rate per period
/// - n = number of periods
///
/// # Arguments
/// * `rate` - Annual effective interest rate (e.g., 0.05 for 5%)
/// * `periods` - Number of periods (can be fractional for partial periods)
///
/// # Returns
/// The present value factor, a number between 0 and 1 (for positive rates)
///
/// # Errors
/// Returns `InterestError` if:
/// - Rate is outside bounds [-0.99, 10.0]
/// - Period is negative
/// - Calculation would overflow/underflow
///
/// # Examples
/// ```
/// use actuarial_math::interest::core::present_value_factor;
///
/// // $1000 in 10 years at 5%
/// let pv_factor = present_value_factor(0.05, 10.0).unwrap();
/// let present_value = 1000.0 * pv_factor; // ~$613.91
/// assert!((pv_factor - 0.6139132535).abs() < 1e-9);
///
/// // Fractional periods
/// let pv_half_year = present_value_factor(0.06, 0.5).unwrap();
/// assert!((pv_half_year - 0.9712858624).abs() < 1e-6);
/// ```
///
/// # Actuarial Notation
/// In actuarial notation, this is written as v^n where v = 1/(1+i)
pub fn present_value_factor(rate: f64, periods: f64) -> InterestResult<f64> {
    validate_rate(rate)?;
    validate_periods(periods)?;

    // Handle special cases
    if periods.abs() < EPSILON {
        return Ok(1.0);
    }

    if rate.abs() < EPSILON {
        return Ok(1.0);
    }

    // Check for potential overflow
    if periods * crate::common::det_math::ln(1.0 + rate) > 700.0 {
        return Err(InterestError::Overflow {
            description: format!(
                "Present value calculation would underflow for rate {} and {} periods",
                rate, periods
            ),
        });
    }

    Ok(crate::common::det_math::pow(1.0 + rate, -periods))
}

/// Calculate accumulation factor
///
/// Computes the growth factor for compound interest over time:
/// ```text
/// (1 + i)^n
/// ```
///
/// where:
/// - i = effective interest rate per period
/// - n = number of periods
///
/// This represents how much $1 grows to after n periods at rate i.
///
/// # Arguments
/// * `rate` - Annual effective interest rate (e.g., 0.05 for 5%)
/// * `periods` - Number of periods (can be fractional)
///
/// # Returns
/// The accumulation factor, typically greater than 1 (for positive rates)
///
/// # Errors
/// Returns `InterestError` if:
/// - Rate is outside bounds [-0.99, 10.0]
/// - Period is negative
/// - Calculation would overflow
///
/// # Examples
/// ```
/// use actuarial_math::interest::core::accumulation_factor;
///
/// // $1000 invested for 10 years at 5%
/// let acc_factor = accumulation_factor(0.05, 10.0).unwrap();
/// let future_value = 1000.0 * acc_factor; // ~$1628.89
/// assert!((acc_factor - 1.628894627).abs() < 1e-9);
/// ```
///
/// # Relationship to Present Value
/// The accumulation and present value factors are inverses:
/// ```
/// use actuarial_math::interest::core::{accumulation_factor, present_value_factor};
///
/// let rate = 0.05;
/// let periods = 10.0;
/// let acc = accumulation_factor(rate, periods).unwrap();
/// let pv = present_value_factor(rate, periods).unwrap();
/// assert!((acc * pv - 1.0).abs() < 1e-10);
/// ```
pub fn accumulation_factor(rate: f64, periods: f64) -> InterestResult<f64> {
    validate_rate(rate)?;
    validate_periods(periods)?;

    // Handle special cases
    if periods.abs() < EPSILON {
        return Ok(1.0);
    }

    if rate.abs() < EPSILON {
        return Ok(1.0);
    }

    // Check for potential overflow
    if periods * crate::common::det_math::ln(1.0 + rate) > 700.0 {
        return Err(InterestError::Overflow {
            description: format!(
                "Accumulation calculation would overflow for rate {} and {} periods",
                rate, periods
            ),
        });
    }

    Ok(crate::common::det_math::pow(1.0 + rate, periods))
}

/// Calculate force of interest delta = ln(1+i)
///
/// The force of interest is the continuously compounded equivalent rate.
///
/// # Arguments
/// * `rate` - Annual effective interest rate
///
/// # Examples
/// ```
/// use actuarial_math::interest::core::force_of_interest;
///
/// let delta = force_of_interest(0.05).unwrap();
/// assert!((delta - 0.04879016417).abs() < 1e-9);
/// ```
pub fn force_of_interest(rate: f64) -> InterestResult<f64> {
    validate_rate(rate)?;

    if rate <= -1.0 {
        return Err(InterestError::InvalidRate {
            rate,
            term_months: None,
        });
    }

    Ok(crate::common::det_math::ln(1.0 + rate))
}

/// Convert nominal interest rate to effective rate
///
/// i = (1 + i^(m)/m)^m - 1
///
/// # Arguments
/// * `nominal` - Nominal annual interest rate
/// * `frequency` - Number of compounding periods per year
///
/// # Examples
/// ```
/// use actuarial_math::interest::core::effective_from_nominal;
///
/// // 5% nominal compounded monthly
/// let eff = effective_from_nominal(0.05, 12).unwrap();
/// assert!((eff - 0.05116190).abs() < 1e-7);
/// ```
pub fn effective_from_nominal(nominal: f64, frequency: u32) -> InterestResult<f64> {
    validate_rate(nominal)?;

    if frequency == 0 {
        return Err(InterestError::InvalidFrequency { frequency });
    }

    // Handle continuous compounding (frequency -> infinity)
    if frequency > 365 * 24 {
        return Ok(crate::common::det_math::exp(nominal) - 1.0);
    }

    let m = frequency as f64;
    Ok(crate::common::det_math::pow(1.0 + nominal / m, m) - 1.0)
}

/// Convert effective interest rate to nominal rate
///
/// i^(m) = m * ((1+i)^(1/m) - 1)
///
/// # Arguments
/// * `effective` - Annual effective interest rate
/// * `frequency` - Number of compounding periods per year
///
/// # Examples
/// ```
/// use actuarial_math::interest::core::nominal_from_effective;
///
/// // 5% effective to nominal monthly
/// let nom = nominal_from_effective(0.05, 12).unwrap();
/// assert!((nom - 0.04888949).abs() < 1e-7);
/// ```
pub fn nominal_from_effective(effective: f64, frequency: u32) -> InterestResult<f64> {
    validate_rate(effective)?;

    if frequency == 0 {
        return Err(InterestError::InvalidFrequency { frequency });
    }

    // Handle continuous compounding
    if frequency > 365 * 24 {
        return force_of_interest(effective);
    }

    let m = frequency as f64;
    Ok(m * (crate::common::det_math::pow(1.0 + effective, 1.0 / m) - 1.0))
}

/// Calculate discount rate from accumulation factor
///
/// d = 1 - v = i/(1+i)
///
/// # Arguments
/// * `rate` - Annual effective interest rate
///
/// # Examples
/// ```
/// use actuarial_math::interest::core::discount_from_accumulation;
///
/// let d = discount_from_accumulation(0.05).unwrap();
/// assert!((d - 0.0476190476).abs() < 1e-9);
/// ```
pub fn discount_from_accumulation(rate: f64) -> InterestResult<f64> {
    validate_rate(rate)?;

    if (rate + 1.0).abs() < EPSILON {
        return Err(InterestError::DivisionByZero {
            context: "discount rate calculation".to_string(),
        });
    }

    Ok(rate / (1.0 + rate))
}

/// Convert an annual effective rate to its compound monthly equivalent:
/// `(1 + r)^(1/12) - 1`.
///
/// Short-circuits `annual == 0.0` to `0.0` without invoking `powf`.
#[inline]
pub fn monthly_equivalent(annual: f64) -> f64 {
    if annual == 0.0 {
        0.0
    } else {
        crate::common::det_math::compound_monthly_rate(annual)
    }
}

/// Validate that an interest rate is within acceptable bounds
fn validate_rate(rate: f64) -> InterestResult<()> {
    if rate.is_nan() || rate.is_infinite() {
        return Err(InterestError::InvalidRate {
            rate,
            term_months: None,
        });
    }

    if !(MIN_RATE..=MAX_RATE).contains(&rate) {
        return Err(InterestError::RateOutOfBounds {
            rate,
            min: MIN_RATE,
            max: MAX_RATE,
        });
    }

    Ok(())
}

/// Validate that a period count is non-negative
fn validate_periods(periods: f64) -> InterestResult<()> {
    if periods.is_nan() || periods.is_infinite() {
        return Err(InterestError::InvalidPeriod { periods });
    }

    if periods < 0.0 {
        return Err(InterestError::InvalidPeriod { periods });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_EPSILON: f64 = 1e-10;

    #[test]
    fn test_present_value_factor() {
        // Standard calculation
        let pv = present_value_factor(0.05, 10.0).unwrap();
        assert!((pv - 0.6139132535407591).abs() < TEST_EPSILON);

        // Zero periods
        let pv = present_value_factor(0.05, 0.0).unwrap();
        assert_eq!(pv, 1.0);

        // Zero rate
        let pv = present_value_factor(0.0, 10.0).unwrap();
        assert_eq!(pv, 1.0);

        // Fractional periods
        let pv = present_value_factor(0.05, 2.5).unwrap();
        assert!((pv - 0.8851701341936808).abs() < TEST_EPSILON);

        // Negative rate (deflation)
        let pv = present_value_factor(-0.02, 5.0).unwrap();
        assert!((pv - 1.1062916170754487).abs() < TEST_EPSILON);
    }

    #[test]
    fn test_accumulation_factor() {
        // Standard calculation
        let acc = accumulation_factor(0.05, 10.0).unwrap();
        assert!((acc - 1.6288946267774416).abs() < TEST_EPSILON);

        // Verify pv * acc = 1
        let pv = present_value_factor(0.05, 10.0).unwrap();
        let acc = accumulation_factor(0.05, 10.0).unwrap();
        assert!((pv * acc - 1.0).abs() < TEST_EPSILON);
    }

    #[test]
    fn test_force_of_interest() {
        // Standard calculation
        let delta = force_of_interest(0.05).unwrap();
        assert!((delta - 0.04879016416943205).abs() < TEST_EPSILON);

        // Zero rate
        let delta = force_of_interest(0.0).unwrap();
        assert_eq!(delta, 0.0);

        // Negative rate
        let delta = force_of_interest(-0.02).unwrap();
        assert!((delta - -0.02020270731751947).abs() < TEST_EPSILON);
    }

    #[test]
    fn test_effective_from_nominal() {
        // Monthly compounding
        let eff = effective_from_nominal(0.05, 12).unwrap();
        assert!((eff - 0.05116189788).abs() < 1e-9);

        // Quarterly compounding
        let eff = effective_from_nominal(0.08, 4).unwrap();
        assert!((eff - 0.08243216).abs() < 1e-7);

        // Annual compounding (should equal nominal)
        let eff = effective_from_nominal(0.06, 1).unwrap();
        assert!((eff - 0.06).abs() < TEST_EPSILON);
    }

    #[test]
    fn test_nominal_from_effective() {
        // Monthly compounding
        let nom = nominal_from_effective(0.05, 12).unwrap();
        assert!((nom - 0.04888948557).abs() < 1e-9);

        // Verify round-trip conversion
        let original_eff = 0.05;
        let nom = nominal_from_effective(original_eff, 12).unwrap();
        let eff = effective_from_nominal(nom, 12).unwrap();
        assert!((eff - original_eff).abs() < 1e-9);
    }

    #[test]
    fn test_discount_from_accumulation() {
        // Standard calculation
        let d = discount_from_accumulation(0.05).unwrap();
        assert!((d - 0.047619047619047616).abs() < TEST_EPSILON);

        // Verify relationship: d = i/(1+i)
        let rate = 0.06;
        let d = discount_from_accumulation(rate).unwrap();
        assert!((d - rate / (1.0 + rate)).abs() < TEST_EPSILON);
    }

    #[test]
    fn test_rate_validation() {
        // Invalid rates
        assert!(present_value_factor(f64::NAN, 1.0).is_err());
        assert!(present_value_factor(f64::INFINITY, 1.0).is_err());
        assert!(present_value_factor(-1.5, 1.0).is_err());
        assert!(present_value_factor(15.0, 1.0).is_err());

        // Valid boundary rates
        assert!(present_value_factor(-0.99, 1.0).is_ok());
        assert!(present_value_factor(10.0, 1.0).is_ok());
    }

    #[test]
    fn test_period_validation() {
        // Invalid periods
        assert!(present_value_factor(0.05, -1.0).is_err());
        assert!(present_value_factor(0.05, f64::NAN).is_err());
        assert!(present_value_factor(0.05, f64::NEG_INFINITY).is_err());

        // Valid periods
        assert!(present_value_factor(0.05, 0.0).is_ok());
        assert!(present_value_factor(0.05, 100.0).is_ok());
        assert!(present_value_factor(0.05, 0.5).is_ok());
    }

    #[test]
    fn test_overflow_protection() {
        // This would overflow without protection
        assert!(accumulation_factor(5.0, 1000.0).is_err());
        assert!(present_value_factor(5.0, 1000.0).is_err());
    }

    #[test]
    fn test_monthly_equivalent() {
        assert_eq!(monthly_equivalent(0.0), 0.0);
        for &r in &[-0.02, 0.01, 0.04, 0.12] {
            let m = monthly_equivalent(r);
            assert!(
                ((1.0 + m).powi(12) - (1.0 + r)).abs() < 1e-12,
                "r={r}, m={m}"
            );
        }
    }
}
