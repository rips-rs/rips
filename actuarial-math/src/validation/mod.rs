//! Validation Module
//!
//! This module provides input validation and sanitization utilities
//! for actuarial calculations.
//!
//! # Overview
//!
//! The validation module protects against:
//! - Invalid input ranges (negative ages, impossible rates)
//! - Resource exhaustion (excessively large inputs)
//! - Malformed data (NaN, infinity)
//! - Type confusion attacks
//!
//! # Example
//!
//! ```rust
//! use actuarial_math::validation::{validate_rate, validate_age};
//!
//! // Validate a mortality rate
//! let rate = validate_rate(0.05).expect("valid rate");
//! assert!((rate - 0.05).abs() < 1e-10);
//!
//! // Validate an age
//! let age = validate_age(45).expect("valid age");
//! assert_eq!(age, 45);
//! ```

// - Resource limit checks

use crate::error::{ActuarialError, ActuarialResult};

/// Maximum allowed age for actuarial calculations
pub const MAX_AGE: u32 = 120;

/// Maximum allowed projection period (years)
pub const MAX_PROJECTION_YEARS: u32 = 100;

/// Maximum allowed array size to prevent memory exhaustion
pub const MAX_ARRAY_SIZE: usize = 10_000_000;

/// Validation result type alias
pub type ValidationResult<T> = ActuarialResult<T>;

/// Validate that a rate is in the valid range [0, 1]
///
/// # Arguments
/// * `rate` - The rate to validate
///
/// # Returns
/// The rate if valid, or an error if not
pub fn validate_rate(rate: f64) -> ValidationResult<f64> {
    if rate.is_nan() {
        return Err(ActuarialError::validation("Rate cannot be NaN"));
    }
    if rate.is_infinite() {
        return Err(ActuarialError::validation("Rate cannot be infinite"));
    }
    if rate < 0.0 {
        return Err(ActuarialError::out_of_range("rate", rate, 0.0, 1.0));
    }
    if rate > 1.0 {
        return Err(ActuarialError::out_of_range("rate", rate, 0.0, 1.0));
    }
    Ok(rate)
}

/// Validate that an interest rate is reasonable
///
/// Interest rates can be negative but typically not below -100%
///
/// # Arguments
/// * `rate` - The interest rate to validate
///
/// # Returns
/// The rate if valid, or an error if not
pub fn validate_interest_rate(rate: f64) -> ValidationResult<f64> {
    if rate.is_nan() {
        return Err(ActuarialError::validation("Interest rate cannot be NaN"));
    }
    if rate.is_infinite() {
        return Err(ActuarialError::validation(
            "Interest rate cannot be infinite",
        ));
    }
    if rate <= -1.0 {
        return Err(ActuarialError::invalid_parameter(
            "rate",
            rate,
            "Interest rate must be greater than -100%",
        ));
    }
    Ok(rate)
}

/// Validate that an age is in a reasonable range
///
/// # Arguments
/// * `age` - The age to validate
///
/// # Returns
/// The age if valid, or an error if not
pub fn validate_age(age: u32) -> ValidationResult<u32> {
    if age > MAX_AGE {
        return Err(ActuarialError::out_of_range(
            "age",
            age as f64,
            0.0,
            MAX_AGE as f64,
        ));
    }
    Ok(age)
}

/// Validate that a projection period is reasonable
///
/// # Arguments
/// * `years` - The number of years to validate
///
/// # Returns
/// The years if valid, or an error if not
pub fn validate_projection_years(years: u32) -> ValidationResult<u32> {
    if years == 0 {
        return Err(ActuarialError::invalid_parameter(
            "years",
            years,
            "Projection period must be at least 1 year",
        ));
    }
    if years > MAX_PROJECTION_YEARS {
        return Err(ActuarialError::out_of_range(
            "years",
            years as f64,
            1.0,
            MAX_PROJECTION_YEARS as f64,
        ));
    }
    Ok(years)
}

/// Validate that an array size is within limits
///
/// # Arguments
/// * `size` - The array size to validate
///
/// # Returns
/// The size if valid, or an error if too large
pub fn validate_array_size(size: usize) -> ValidationResult<usize> {
    if size > MAX_ARRAY_SIZE {
        return Err(ActuarialError::validation(format!(
            "Array size {} exceeds maximum allowed size {}",
            size, MAX_ARRAY_SIZE
        )));
    }
    Ok(size)
}

/// Validate that a floating point value is finite
///
/// # Arguments
/// * `value` - The value to validate
/// * `name` - Name of the parameter (for error messages)
///
/// # Returns
/// The value if finite, or an error if NaN or infinite
pub fn validate_finite(value: f64, name: &'static str) -> ValidationResult<f64> {
    if value.is_nan() {
        return Err(ActuarialError::validation(format!(
            "{} cannot be NaN",
            name
        )));
    }
    if value.is_infinite() {
        return Err(ActuarialError::validation(format!(
            "{} cannot be infinite",
            name
        )));
    }
    Ok(value)
}

/// Validate that a value is positive
///
/// # Arguments
/// * `value` - The value to validate
/// * `name` - Name of the parameter (for error messages)
///
/// # Returns
/// The value if positive, or an error if not
pub fn validate_positive(value: f64, name: &'static str) -> ValidationResult<f64> {
    validate_finite(value, name)?;
    if value <= 0.0 {
        return Err(ActuarialError::invalid_parameter(
            name,
            value,
            "Value must be positive",
        ));
    }
    Ok(value)
}

/// Validate that a value is non-negative
///
/// # Arguments
/// * `value` - The value to validate
/// * `name` - Name of the parameter (for error messages)
///
/// # Returns
/// The value if non-negative, or an error if negative
pub fn validate_non_negative(value: f64, name: &'static str) -> ValidationResult<f64> {
    validate_finite(value, name)?;
    if value < 0.0 {
        return Err(ActuarialError::invalid_parameter(
            name,
            value,
            "Value must be non-negative",
        ));
    }
    Ok(value)
}

/// Sanitize a string by removing control characters and limiting length
///
/// # Arguments
/// * `input` - The string to sanitize
/// * `max_len` - Maximum allowed length
///
/// # Returns
/// The sanitized string
pub fn sanitize_string(input: &str, max_len: usize) -> String {
    input
        .chars()
        .filter(|c| !c.is_control())
        .take(max_len)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_rate() {
        assert!(validate_rate(0.0).is_ok());
        assert!(validate_rate(0.5).is_ok());
        assert!(validate_rate(1.0).is_ok());

        assert!(validate_rate(-0.1).is_err());
        assert!(validate_rate(1.1).is_err());
        assert!(validate_rate(f64::NAN).is_err());
        assert!(validate_rate(f64::INFINITY).is_err());
    }

    #[test]
    fn test_validate_interest_rate() {
        assert!(validate_interest_rate(0.05).is_ok());
        assert!(validate_interest_rate(-0.05).is_ok());
        assert!(validate_interest_rate(0.0).is_ok());

        assert!(validate_interest_rate(-1.0).is_err());
        assert!(validate_interest_rate(-2.0).is_err());
    }

    #[test]
    fn test_validate_age() {
        assert!(validate_age(0).is_ok());
        assert!(validate_age(65).is_ok());
        assert!(validate_age(120).is_ok());

        assert!(validate_age(121).is_err());
    }

    #[test]
    fn test_validate_projection_years() {
        assert!(validate_projection_years(1).is_ok());
        assert!(validate_projection_years(50).is_ok());
        assert!(validate_projection_years(100).is_ok());

        assert!(validate_projection_years(0).is_err());
        assert!(validate_projection_years(101).is_err());
    }

    #[test]
    fn test_sanitize_string() {
        assert_eq!(sanitize_string("hello", 10), "hello");
        assert_eq!(sanitize_string("hello\nworld", 20), "helloworld");
        assert_eq!(sanitize_string("hello", 3), "hel");
    }
}
