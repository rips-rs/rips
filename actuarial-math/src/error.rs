//! Error types for the actuarial-math library
//!
//! This module provides a unified error type for all actuarial calculations.

use thiserror::Error;

/// Result type alias for actuarial operations
pub type ActuarialResult<T> = Result<T, ActuarialError>;

/// Unified error type for actuarial calculations
#[derive(Error, Debug)]
pub enum ActuarialError {
    /// Error in mortality calculations
    #[error("Mortality error: {0}")]
    Mortality(String),

    /// Error in interest rate calculations
    #[error("Interest error: {0}")]
    Interest(String),

    /// Error in decrement calculations
    #[error("Decrement error: {0}")]
    Decrement(String),

    /// Error in parallel processing
    #[error("Parallel processing error: {0}")]
    Parallel(String),

    /// Error in validation
    #[error("Validation error: {0}")]
    Validation(String),

    /// Error in fixed product engine
    #[error("Fixed product engine error: {0}")]
    FixedProduct(String),

    /// Error in flexible product engine
    #[error("Flexible product engine error: {0}")]
    FlexibleProduct(String),

    /// Error in integration layer
    #[error("Integration error: {0}")]
    Integration(String),

    /// Error in scripting
    #[error("Scripting error: {0}")]
    Scripting(String),

    /// Error in CSV parsing
    #[error("CSV error: {0}")]
    Csv(#[from] csv::Error),

    /// Error in JSON parsing
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// I/O error
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Invalid parameter value
    #[error("Invalid parameter: {name} = {value}, {reason}")]
    InvalidParameter {
        name: &'static str,
        value: String,
        reason: String,
    },

    /// Value out of range
    #[error("Value out of range: {name} = {value}, expected {min} to {max}")]
    OutOfRange {
        name: &'static str,
        value: f64,
        min: f64,
        max: f64,
    },

    /// Missing data
    #[error("Missing data: {0}")]
    MissingData(String),

    /// Numerical computation error
    #[error("Numerical error: {0}")]
    Numerical(String),
}

impl ActuarialError {
    /// Create a mortality error
    pub fn mortality(msg: impl Into<String>) -> Self {
        Self::Mortality(msg.into())
    }

    /// Create an interest error
    pub fn interest(msg: impl Into<String>) -> Self {
        Self::Interest(msg.into())
    }

    /// Create a decrement error
    pub fn decrement(msg: impl Into<String>) -> Self {
        Self::Decrement(msg.into())
    }

    /// Create a validation error
    pub fn validation(msg: impl Into<String>) -> Self {
        Self::Validation(msg.into())
    }

    /// Create an invalid parameter error
    pub fn invalid_parameter(
        name: &'static str,
        value: impl ToString,
        reason: impl Into<String>,
    ) -> Self {
        Self::InvalidParameter {
            name,
            value: value.to_string(),
            reason: reason.into(),
        }
    }

    /// Create an out of range error
    pub fn out_of_range(name: &'static str, value: f64, min: f64, max: f64) -> Self {
        Self::OutOfRange {
            name,
            value,
            min,
            max,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_display() {
        let err = ActuarialError::mortality("test error");
        assert!(err.to_string().contains("Mortality error"));
    }

    #[test]
    fn test_invalid_parameter() {
        let err = ActuarialError::invalid_parameter("age", 150, "must be <= 120");
        assert!(err.to_string().contains("age"));
        assert!(err.to_string().contains("150"));
    }
}
