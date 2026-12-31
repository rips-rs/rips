//! Error handling types specific to multi-decrement calculations
//!
//! This module provides comprehensive error types for decrement calculations,
//! including validation errors, rate lookup errors, convergence errors, and
//! data loading errors.

use crate::decrement::core::DecrementType;
use std::fmt;

/// Comprehensive error types for multi-decrement calculations
#[derive(Debug)]
pub enum DecrementError {
    /// Invalid decrement rate encountered
    InvalidRate {
        decrement_type: DecrementType,
        attained_age: Option<u32>, // None when age is not applicable or unknown
        policy_year: Option<u32>,  // None when policy year is not applicable
        rate: f64,
        reason: String,
    },
    /// Required data is missing for calculation
    MissingData {
        decrement_type: DecrementType,
        required_key: String,
    },
    /// Correlation matrix or dependency modeling error
    CorrelationError {
        decrement1: DecrementType,
        decrement2: DecrementType,
        correlation: f64,
        reason: String,
    },
    /// Error during cohort projection
    ProjectionError { period: u32, reason: String },
    /// Statistical credibility blending error
    CredibilityError {
        company_experience_years: u32,
        minimum_required: u32,
    },
    /// UDD (Uniform Distribution of Decrements) convergence error
    UddConvergenceError {
        iteration: u32,
        tolerance: f64,
        current_error: f64,
    },
    /// General validation error
    ValidationError { component: String, reason: String },
    /// IO or data loading error
    DataError { source: String, reason: String },
    /// Error integrating with mortality system
    MortalityIntegrationError {
        context: String,
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// Invalid configuration error
    InvalidConfiguration {
        decrement_type: DecrementType,
        field: String,
        reason: String,
    },
}

impl fmt::Display for DecrementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecrementError::InvalidRate {
                decrement_type,
                attained_age,
                policy_year,
                rate,
                reason,
                ..
            } => {
                let age_str = attained_age.map_or("N/A".to_string(), |a| a.to_string());
                let py_str = policy_year.map_or("N/A".to_string(), |py| py.to_string());
                write!(
                    f,
                    "Invalid {decrement_type} rate {rate} at attained age {age_str} policy year {py_str}: {reason}"
                )
            }
            DecrementError::MissingData {
                decrement_type,
                required_key,
            } => {
                write!(f, "Missing data for {decrement_type}: {required_key}")
            }
            DecrementError::CorrelationError {
                decrement1,
                decrement2,
                correlation,
                reason,
            } => {
                write!(
                    f,
                    "Correlation error between {decrement1} and {decrement2} ({correlation}): {reason}"
                )
            }
            DecrementError::ProjectionError { period, reason } => {
                write!(f, "Projection error at period {period}: {reason}")
            }
            DecrementError::CredibilityError {
                company_experience_years,
                minimum_required,
            } => {
                write!(
                    f,
                    "Insufficient credibility: {company_experience_years} years experience, {minimum_required} required"
                )
            }
            DecrementError::UddConvergenceError {
                iteration,
                tolerance,
                current_error,
            } => {
                write!(
                    f,
                    "UDD convergence failed at iteration {iteration} (tolerance: {tolerance}, error: {current_error})"
                )
            }
            DecrementError::ValidationError { component, reason } => {
                write!(f, "Validation error in {component}: {reason}")
            }
            DecrementError::DataError { source, reason } => {
                write!(f, "Data error from {source}: {reason}")
            }
            DecrementError::MortalityIntegrationError { context, source } => {
                write!(f, "Mortality integration error in {context}: {source}")
            }
            DecrementError::InvalidConfiguration {
                decrement_type,
                field,
                reason,
            } => {
                write!(
                    f,
                    "Invalid configuration for {decrement_type} in field {field}: {reason}"
                )
            }
        }
    }
}

impl std::error::Error for DecrementError {}

/// Result type for decrement operations
pub type DecrementResult<T> = Result<T, DecrementError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_invalid_rate_error_display() {
        let error = DecrementError::InvalidRate {
            decrement_type: DecrementType::Mortality,
            attained_age: Some(45),
            policy_year: Some(10),
            rate: 1.5,
            reason: "Rate exceeds 1.0".to_string(),
        };
        let display = format!("{}", error);
        assert!(display.contains("Mortality"));
        assert!(display.contains("45"));
        assert!(display.contains("10"));
        assert!(display.contains("1.5"));
    }

    #[test]
    fn test_invalid_rate_error_display_no_age() {
        let error = DecrementError::InvalidRate {
            decrement_type: DecrementType::Lapse,
            attained_age: None,
            policy_year: Some(5),
            rate: -0.1,
            reason: "Negative rate".to_string(),
        };
        let display = format!("{}", error);
        assert!(display.contains("Lapse"));
        assert!(display.contains("N/A"));
        assert!(display.contains("-0.1"));
    }

    #[test]
    fn test_missing_data_error_display() {
        let error = DecrementError::MissingData {
            decrement_type: DecrementType::DisabilityIncidence,
            required_key: "incidence_rates".to_string(),
        };
        let display = format!("{}", error);
        assert!(display.contains("Disability Incidence"));
        assert!(display.contains("incidence_rates"));
    }

    #[test]
    fn test_correlation_error_display() {
        let error = DecrementError::CorrelationError {
            decrement1: DecrementType::Mortality,
            decrement2: DecrementType::Lapse,
            correlation: 1.5,
            reason: "Correlation exceeds 1.0".to_string(),
        };
        let display = format!("{}", error);
        assert!(display.contains("Mortality"));
        assert!(display.contains("Lapse"));
        assert!(display.contains("1.5"));
    }

    #[test]
    fn test_projection_error_display() {
        let error = DecrementError::ProjectionError {
            period: 120,
            reason: "Negative survival probability".to_string(),
        };
        let display = format!("{}", error);
        assert!(display.contains("120"));
        assert!(display.contains("Negative survival probability"));
    }

    #[test]
    fn test_credibility_error_display() {
        let error = DecrementError::CredibilityError {
            company_experience_years: 3,
            minimum_required: 5,
        };
        let display = format!("{}", error);
        assert!(display.contains("3"));
        assert!(display.contains("5"));
    }

    #[test]
    fn test_udd_convergence_error_display() {
        let error = DecrementError::UddConvergenceError {
            iteration: 100,
            tolerance: 1e-8,
            current_error: 1e-5,
        };
        let display = format!("{}", error);
        assert!(display.contains("100"));
        assert!(display.contains("UDD convergence failed"));
    }

    #[test]
    fn test_validation_error_display() {
        let error = DecrementError::ValidationError {
            component: "LapseTable".to_string(),
            reason: "Empty rates vector".to_string(),
        };
        let display = format!("{}", error);
        assert!(display.contains("LapseTable"));
        assert!(display.contains("Empty rates vector"));
    }

    #[test]
    fn test_data_error_display() {
        let error = DecrementError::DataError {
            source: "lapse_rates.csv".to_string(),
            reason: "File not found".to_string(),
        };
        let display = format!("{}", error);
        assert!(display.contains("lapse_rates.csv"));
        assert!(display.contains("File not found"));
    }

    #[test]
    fn test_invalid_configuration_error_display() {
        let error = DecrementError::InvalidConfiguration {
            decrement_type: DecrementType::Lapse,
            field: "adjustment_factor".to_string(),
            reason: "Must be positive".to_string(),
        };
        let display = format!("{}", error);
        assert!(display.contains("Lapse"));
        assert!(display.contains("adjustment_factor"));
        assert!(display.contains("Must be positive"));
    }

    #[test]
    fn test_error_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        // DecrementError contains Box<dyn Error + Send + Sync> so it should be Send + Sync.
        // This is a compile-time check.
        assert_send_sync::<DecrementError>();
    }
}
