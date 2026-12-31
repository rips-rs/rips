//! Annuity calculations
//!
//! This module provides comprehensive annuity functions for actuarial and financial calculations.
//! An annuity is a series of payments made at regular intervals.
//!
//! # Types of Annuities
//!
//! ## Basic Annuities
//! - **Annuity Immediate** (`a_n|i`): Payments at end of each period
//! - **Annuity Due** (`a_n|i` with umlaut): Payments at beginning of each period
//! - **Perpetuity**: Infinite series of payments
//!
//! ## Special Annuities
//! - **Deferred Annuity**: Payments start after a waiting period
//! - **Increasing Annuity**: Payments increase by constant amount each period
//! - **Decreasing Annuity**: Payments decrease by constant amount each period
//! - **Continuous Annuity**: Payments flow continuously
//!
//! # Mathematical Formulas
//!
//! ## Annuity Immediate
//! ```text
//! a_n|i = (1 - v^n)/i = (1 - (1+i)^(-n))/i
//! ```
//! Sum of present values: v + v^2 + v^3 + ... + v^n
//!
//! ## Annuity Due
//! ```text
//! a_n|i (due) = (1 - v^n)/d = (1 + i) * a_n|i
//! ```
//! Sum: 1 + v + v^2 + ... + v^(n-1)
//!
//! ## Perpetuity
//! ```text
//! a_inf|i = 1/i  (immediate)
//! a_inf|i (due) = (1+i)/i = 1/d  (due)
//! ```
//!
//! ## Increasing Annuity
//! ```text
//! (Ia)_n|i = (a_n|i (due) - n*v^n)/i
//! ```
//! Payments: 1, 2, 3, ..., n
//!
//! # Examples
//!
//! ```
//! use actuarial_math::interest::annuity::{annuity_immediate, annuity_due, increasing_annuity};
//!
//! // Basic annuity - $1000/year for 10 years at 5%
//! let ann_imm = annuity_immediate(0.05, 10).unwrap();
//! let pv = 1000.0 * ann_imm; // ~$7,721.73
//!
//! // Annuity due (payments at start)
//! let ann_due = annuity_due(0.05, 10).unwrap();
//! let pv_due = 1000.0 * ann_due; // ~$8,107.82
//!
//! // Increasing annuity (1, 2, 3, ..., 10)
//! let inc_ann = increasing_annuity(0.05, 10).unwrap();
//! let pv_inc = 1000.0 * inc_ann; // First payment $1000
//! ```
//!
//! # Actuarial Notation
//!
//! Standard actuarial notation used throughout:
//! - `a_n|` or `a_{n|}` = annuity immediate
//! - `a_n|` with umlaut or `a_{n|}` with umlaut = annuity due
//! - `a_inf|` = perpetuity immediate
//! - `(Ia)_n|` = increasing annuity
//! - `(Da)_n|` = decreasing annuity
//! - `m|a_n|` = deferred annuity (m periods)

use crate::interest::core::{force_of_interest, present_value_factor};
use crate::interest::error::{InterestError, InterestResult};

/// Small value threshold for rate comparisons
const RATE_EPSILON: f64 = 1e-10;

/// Calculate annuity immediate a_n = v + v^2 + ... + v^n
///
/// For n payments at the end of each period.
///
/// # Arguments
/// * `rate` - Annual effective interest rate
/// * `periods` - Number of payment periods
///
/// # Examples
/// ```
/// use actuarial_math::interest::annuity::annuity_immediate;
///
/// let a = annuity_immediate(0.05, 10).unwrap();
/// assert!((a - 7.7217349293).abs() < 1e-9);
/// ```
pub fn annuity_immediate(rate: f64, periods: u32) -> InterestResult<f64> {
    if periods == 0 {
        return Ok(0.0);
    }

    // For very small rates, use approximation to avoid division by near-zero
    if rate.abs() < RATE_EPSILON {
        return Ok(periods as f64);
    }

    let _v = present_value_factor(rate, 1.0)?;
    let v_n = present_value_factor(rate, periods as f64)?;

    Ok((1.0 - v_n) / rate)
}

/// Calculate annuity due a_n (due) = 1 + v + v^2 + ... + v^(n-1)
///
/// For n payments at the beginning of each period.
///
/// # Arguments
/// * `rate` - Annual effective interest rate
/// * `periods` - Number of payment periods
///
/// # Examples
/// ```
/// use actuarial_math::interest::annuity::annuity_due;
///
/// let a = annuity_due(0.05, 10).unwrap();
/// assert!((a - 8.1078216758).abs() < 1e-9);
/// ```
pub fn annuity_due(rate: f64, periods: u32) -> InterestResult<f64> {
    if periods == 0 {
        return Ok(0.0);
    }

    // For very small rates, use approximation
    if rate.abs() < RATE_EPSILON {
        return Ok(periods as f64);
    }

    // a_n (due) = (1 + i) * a_n = a_n + a_(n-1)
    let a_n = annuity_immediate(rate, periods)?;
    Ok((1.0 + rate) * a_n)
}

/// Calculate deferred annuity m|a_n = v^m * a_n
///
/// For n payments starting after m periods deferral.
///
/// # Arguments
/// * `rate` - Annual effective interest rate
/// * `defer_periods` - Number of periods to defer
/// * `payment_periods` - Number of payment periods
///
/// # Examples
/// ```
/// use actuarial_math::interest::annuity::deferred_annuity;
///
/// // 10 payments deferred 5 years
/// let def_a = deferred_annuity(0.05, 5, 10).unwrap();
/// assert!((def_a - 6.0501813675).abs() < 1e-9);
/// ```
pub fn deferred_annuity(
    rate: f64,
    defer_periods: u32,
    payment_periods: u32,
) -> InterestResult<f64> {
    if payment_periods == 0 {
        return Ok(0.0);
    }

    let v_m = present_value_factor(rate, defer_periods as f64)?;
    let a_n = annuity_immediate(rate, payment_periods)?;

    Ok(v_m * a_n)
}

/// Calculate increasing annuity (Ia)_n = v + 2v^2 + 3v^3 + ... + nv^n
///
/// For linearly increasing payments.
///
/// # Arguments
/// * `rate` - Annual effective interest rate
/// * `periods` - Number of payment periods
///
/// # Examples
/// ```
/// use actuarial_math::interest::annuity::increasing_annuity;
///
/// let ia = increasing_annuity(0.05, 10).unwrap();
/// assert!((ia - 39.3737828047).abs() < 1e-6);
/// ```
pub fn increasing_annuity(rate: f64, periods: u32) -> InterestResult<f64> {
    if periods == 0 {
        return Ok(0.0);
    }

    // For very small rates, use approximation
    if rate.abs() < RATE_EPSILON {
        let n = periods as f64;
        return Ok(n * (n + 1.0) / 2.0);
    }

    // (Ia)_n = (a_n (due) - n*v^n) / i
    let a_due = annuity_due(rate, periods)?;
    let n = periods as f64;
    let v_n = present_value_factor(rate, n)?;

    Ok((a_due - n * v_n) / rate)
}

/// Calculate decreasing annuity (Da)_n = nv + (n-1)v^2 + ... + v^n
///
/// For linearly decreasing payments.
///
/// # Arguments
/// * `rate` - Annual effective interest rate
/// * `periods` - Number of payment periods
///
/// # Examples
/// ```
/// use actuarial_math::interest::annuity::decreasing_annuity;
///
/// let da = decreasing_annuity(0.05, 10).unwrap();
/// assert!((da - 45.5653014163).abs() < 1e-6);
/// ```
pub fn decreasing_annuity(rate: f64, periods: u32) -> InterestResult<f64> {
    if periods == 0 {
        return Ok(0.0);
    }

    // For very small rates, use approximation
    if rate.abs() < RATE_EPSILON {
        let n = periods as f64;
        return Ok(n * (n + 1.0) / 2.0);
    }

    // (Da)_n = (n - a_n) / i
    let n = periods as f64;
    let a_n = annuity_immediate(rate, periods)?;

    Ok((n - a_n) / rate)
}

/// Calculate continuous annuity a_bar_n = integral from 0 to n of v^t dt
///
/// For continuous payment stream over n periods.
///
/// # Arguments
/// * `rate` - Annual effective interest rate
/// * `periods` - Number of periods (can be fractional)
///
/// # Examples
/// ```
/// use actuarial_math::interest::annuity::continuous_annuity;
///
/// let a_bar = continuous_annuity(0.05, 10.0).unwrap();
/// assert!((a_bar - 7.9132085950).abs() < 1e-6);
/// ```
pub fn continuous_annuity(rate: f64, periods: f64) -> InterestResult<f64> {
    if periods <= 0.0 {
        return Ok(0.0);
    }

    // For very small rates, use approximation
    if rate.abs() < RATE_EPSILON {
        return Ok(periods);
    }

    // a_bar_n = (1 - v^n) / delta where delta is force of interest
    let delta = force_of_interest(rate)?;

    if delta.abs() < RATE_EPSILON {
        return Ok(periods);
    }

    let v_n = present_value_factor(rate, periods)?;

    Ok((1.0 - v_n) / delta)
}

/// Calculate perpetuity (infinite annuity) a_inf = 1/i
///
/// # Arguments
/// * `rate` - Annual effective interest rate (must be positive)
///
/// # Examples
/// ```
/// use actuarial_math::interest::annuity::perpetuity;
///
/// let a_inf = perpetuity(0.05).unwrap();
/// assert_eq!(a_inf, 20.0);
/// ```
pub fn perpetuity(rate: f64) -> InterestResult<f64> {
    if rate <= 0.0 {
        return Err(InterestError::InvalidRate {
            rate,
            term_months: None,
        });
    }

    Ok(1.0 / rate)
}

/// Calculate perpetuity due a_inf (due) = (1+i)/i
///
/// # Arguments
/// * `rate` - Annual effective interest rate (must be positive)
///
/// # Examples
/// ```
/// use actuarial_math::interest::annuity::perpetuity_due;
///
/// let a_inf_due = perpetuity_due(0.05).unwrap();
/// assert_eq!(a_inf_due, 21.0);
/// ```
pub fn perpetuity_due(rate: f64) -> InterestResult<f64> {
    if rate <= 0.0 {
        return Err(InterestError::InvalidRate {
            rate,
            term_months: None,
        });
    }

    Ok((1.0 + rate) / rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_EPSILON: f64 = 1e-9;

    #[test]
    fn test_annuity_immediate() {
        // Standard calculation
        let a = annuity_immediate(0.05, 10).unwrap();
        assert!((a - 7.721734929253166).abs() < TEST_EPSILON);

        // Zero periods
        let a = annuity_immediate(0.05, 0).unwrap();
        assert_eq!(a, 0.0);

        // One period should equal v
        let a = annuity_immediate(0.05, 1).unwrap();
        let v = present_value_factor(0.05, 1.0).unwrap();
        assert!((a - v).abs() < TEST_EPSILON);

        // Near-zero rate
        let a = annuity_immediate(1e-12, 10).unwrap();
        assert!((a - 10.0).abs() < 1e-6);
    }

    #[test]
    fn test_annuity_due() {
        // Standard calculation
        let a = annuity_due(0.05, 10).unwrap();
        assert!((a - 8.107821675815824).abs() < TEST_EPSILON);

        // Relationship: a_n (due) = (1+i) * a_n
        let rate = 0.06;
        let periods = 15;
        let a_imm = annuity_immediate(rate, periods).unwrap();
        let a_due = annuity_due(rate, periods).unwrap();
        assert!((a_due - (1.0 + rate) * a_imm).abs() < TEST_EPSILON);

        // Zero periods
        let a = annuity_due(0.05, 0).unwrap();
        assert_eq!(a, 0.0);
    }

    #[test]
    fn test_deferred_annuity() {
        // 10 payments deferred 5 years at 5%
        let def_a = deferred_annuity(0.05, 5, 10).unwrap();
        assert!((def_a - 6.050181367549778).abs() < TEST_EPSILON);

        // No deferral should equal immediate annuity
        let def_a = deferred_annuity(0.05, 0, 10).unwrap();
        let a = annuity_immediate(0.05, 10).unwrap();
        assert!((def_a - a).abs() < TEST_EPSILON);

        // Zero payment periods
        let def_a = deferred_annuity(0.05, 5, 0).unwrap();
        assert_eq!(def_a, 0.0);
    }

    #[test]
    fn test_increasing_annuity() {
        // Standard calculation
        let ia = increasing_annuity(0.05, 10).unwrap();
        assert!((ia - 39.373782804729395).abs() < 1e-6);

        // One period should equal v
        let ia = increasing_annuity(0.05, 1).unwrap();
        let v = present_value_factor(0.05, 1.0).unwrap();
        assert!((ia - v).abs() < TEST_EPSILON);

        // Near-zero rate
        let ia = increasing_annuity(1e-12, 5).unwrap();
        assert!((ia - 15.0).abs() < 1e-6); // 1+2+3+4+5 = 15
    }

    #[test]
    fn test_decreasing_annuity() {
        // Standard calculation
        let da = decreasing_annuity(0.05, 10).unwrap();
        assert!((da - 45.56530141630359).abs() < 1e-6);

        // Near-zero rate
        let da = decreasing_annuity(1e-12, 5).unwrap();
        assert!((da - 15.0).abs() < 1e-6); // 5+4+3+2+1 = 15
    }

    #[test]
    fn test_continuous_annuity() {
        // Standard calculation
        let a_bar = continuous_annuity(0.05, 10.0).unwrap();
        assert!((a_bar - 7.91320859504571).abs() < 1e-6);

        // Should be slightly larger than immediate, smaller than due
        let a_imm = annuity_immediate(0.05, 10).unwrap();
        let a_due = annuity_due(0.05, 10).unwrap();
        let a_cont = continuous_annuity(0.05, 10.0).unwrap();
        assert!(a_cont > a_imm);
        assert!(a_cont < a_due);

        // Zero periods
        let a_bar = continuous_annuity(0.05, 0.0).unwrap();
        assert_eq!(a_bar, 0.0);
    }

    #[test]
    fn test_perpetuity() {
        // Standard calculation
        let a_inf = perpetuity(0.05).unwrap();
        assert_eq!(a_inf, 20.0);

        let a_inf = perpetuity(0.04).unwrap();
        assert_eq!(a_inf, 25.0);

        // Should fail for non-positive rates
        assert!(perpetuity(0.0).is_err());
        assert!(perpetuity(-0.01).is_err());
    }

    #[test]
    fn test_perpetuity_due() {
        // Standard calculation
        let a_inf_due = perpetuity_due(0.05).unwrap();
        assert_eq!(a_inf_due, 21.0);

        // Relationship: a_inf (due) = (1+i) * a_inf
        let rate = 0.06;
        let a_inf = perpetuity(rate).unwrap();
        let a_inf_due = perpetuity_due(rate).unwrap();
        assert!((a_inf_due - (1.0 + rate) * a_inf).abs() < TEST_EPSILON);
    }

    #[test]
    fn test_annuity_relationships() {
        let rate = 0.05;
        let n = 20;

        // Test: a_n (due) = 1 + a_(n-1)
        let a_n_minus_1 = annuity_immediate(rate, n - 1).unwrap();
        let a_due = annuity_due(rate, n).unwrap();
        assert!((1.0 + a_n_minus_1 - a_due).abs() < TEST_EPSILON);

        // Test: (Ia)_n + (Da)_n = (n+1) * a_n
        let a_imm = annuity_immediate(rate, n).unwrap();
        let ia = increasing_annuity(rate, n).unwrap();
        let da = decreasing_annuity(rate, n).unwrap();
        let expected = (n as f64 + 1.0) * a_imm;
        assert!((ia + da - expected).abs() < 1e-6);
    }
}
