//! Error types for interest rate calculations

use thiserror::Error;

/// Result type for interest calculations
pub type InterestResult<T> = Result<T, InterestError>;

/// Errors that can occur during interest rate calculations
#[derive(Debug, Error)]
pub enum InterestError {
    /// Invalid interest rate value
    #[error("Invalid interest rate: {rate} at term {term_months:?} months")]
    InvalidRate { rate: f64, term_months: Option<u32> },

    /// Interest rate outside acceptable bounds
    #[error("Interest rate {rate} outside acceptable bounds [{min}, {max}]")]
    RateOutOfBounds { rate: f64, min: f64, max: f64 },

    /// Invalid time period
    #[error("Invalid time period: {periods} (must be >= 0)")]
    InvalidPeriod { periods: f64 },

    /// Invalid number of compounding periods
    #[error("Invalid compounding frequency: {frequency} (must be > 0)")]
    InvalidFrequency { frequency: u32 },

    /// Interpolation failed
    #[error("Interpolation failed: {reason}")]
    InterpolationError { reason: String },

    /// Extrapolation beyond curve boundaries
    #[error(
        "Extrapolation beyond curve boundaries: term {term_months} months outside range [{min_months}, {max_months}]"
    )]
    ExtrapolationError {
        term_months: u32,
        min_months: u32,
        max_months: u32,
    },

    /// Scenario generation failed
    #[error("Scenario generation failed: {reason}")]
    ScenarioError { reason: String },

    /// Numerical instability detected
    #[error("Numerical instability detected: {description}")]
    NumericalInstability { description: String },

    /// Calculation would result in overflow
    #[error("Calculation overflow: {description}")]
    Overflow { description: String },

    /// Division by zero or near-zero
    #[error("Division by zero in {context}")]
    DivisionByZero { context: String },

    /// Invalid date for calculations
    #[error("Invalid date: {description}")]
    InvalidDate { description: String },

    /// IO error (for file operations)
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    /// CSV parsing error
    #[error("CSV error: {0}")]
    CsvError(#[from] csv::Error),

    /// Generic parsing error
    #[error("Parse error: {description}")]
    ParseError { description: String },

    /// Invalid term specification
    #[error("Invalid term: {0} months")]
    InvalidTerm(f64),

    /// Invalid data provided
    #[error("Invalid data: {0}")]
    InvalidData(String),

    /// Validation error
    #[error("Validation error: {0}")]
    ValidationError(String),
}
