//! Interest rate calculations for actuarial valuations
//!
//! This module provides a complete suite of interest rate and time value of money calculations
//! for actuarial science, financial mathematics, and quantitative finance applications.
//!
//! # Module Organization
//!
//! ## Core Functionality ([`core`])
//! Fundamental interest rate calculations:
//! - Present value and accumulation factors
//! - Interest rate conversions (effective, nominal, force of interest)
//! - Discount rate calculations
//!
//! ## Annuities ([`annuity`])
//! Comprehensive annuity calculations:
//! - Basic annuities (immediate, due, perpetuities)
//! - Special annuities (deferred, increasing, decreasing, continuous)
//! - Standard actuarial notation support
//!
//! ## Day Count Conventions ([`day_count`])
//! Year fraction calculations for financial instruments:
//! - 30/360 convention
//! - Actual/360, Actual/365, Actual/Actual
//! - Actual/365.25 for average year calculations
//!
//! ## Error Handling ([`error`])
//! Specialized error types for interest calculations:
//! - Rate validation errors
//! - Period validation errors
//! - Numerical overflow/underflow protection
//!
//! # Quick Start
//!
//! ```
//! use actuarial_math::interest::*;
//!
//! // Basic present value calculation
//! let rate = 0.05;
//! let years = 10.0;
//! let pv = present_value_factor(rate, years).unwrap();
//! let future_payment = 1000.0;
//! let present_value = future_payment * pv; // ~$613.91
//!
//! // Annuity valuation
//! let annuity_factor = annuity_immediate(rate, years as u32).unwrap();
//! let annual_payment = 1000.0;
//! let annuity_pv = annual_payment * annuity_factor; // ~$7,721.73
//! ```
//!
//! # Mathematical Notation
//!
//! This library follows standard actuarial notation:
//! - `i` = effective interest rate
//! - `i^(m)` = nominal rate convertible m times per year
//! - `delta` = force of interest (continuous rate)
//! - `v` = discount factor = 1/(1+i)
//! - `d` = discount rate = i/(1+i)
//! - `a_n|` = annuity immediate for n periods
//! - `a_n|` (with umlaut) = annuity due for n periods
//!
//! # See Also
//!
//! For mortality calculations and life contingent valuations, see the [`mortality`](crate::mortality) module.

pub mod annuity;
pub mod core;
pub mod curve;
pub mod day_count;
pub mod error;
pub mod nelson_siegel;
pub mod smith_wilson;

// Re-export core interest rate functions
pub use core::{
    accumulation_factor, discount_from_accumulation, effective_from_nominal, force_of_interest,
    monthly_equivalent, nominal_from_effective, present_value_factor,
};

// Re-export spot-rate curve types and canonical linear curve interpolation
pub use curve::{
    DiscountSource, KeyRateMethod, SpotCurve, SpotCurveJacobian, bootstrap_par_to_spot,
    bootstrap_par_to_spot_jacobian, interpolate_linear_f64, interpolate_linear_indexed,
    interpolate_linear_months,
};

// Re-export Smith-Wilson UFR extrapolation (esg-curve-construction S1, PR-1)
pub use smith_wilson::{SmithWilsonConfig, SmithWilsonCurve, fit_smith_wilson};

// Re-export Nelson-Siegel / NSS parametric fitting (esg-curve-construction S1, PR-2)
pub use nelson_siegel::{FitOpts, NelsonSiegel, NelsonSiegelSvensson};

// Re-export annuity functions
pub use annuity::{
    annuity_due, annuity_immediate, continuous_annuity, decreasing_annuity, deferred_annuity,
    increasing_annuity, perpetuity, perpetuity_due,
};

// Re-export day count conventions
pub use day_count::{DayCountConvention, year_fraction};

// Re-export error types
pub use error::{InterestError, InterestResult};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_present_value_factor() {
        let pv = present_value_factor(0.05, 10.0).unwrap();
        assert!((pv - 0.6139).abs() < 0.001);
    }

    #[test]
    fn test_accumulation_factor() {
        let acc = accumulation_factor(0.05, 10.0).unwrap();
        assert!((acc - 1.6289).abs() < 0.001);
    }

    #[test]
    fn test_annuity_immediate() {
        let a = annuity_immediate(0.05, 10).unwrap();
        assert!((a - 7.7217).abs() < 0.001);
    }

    #[test]
    fn test_annuity_due() {
        let a = annuity_due(0.05, 10).unwrap();
        let a_imm = annuity_immediate(0.05, 10).unwrap();
        assert!((a - a_imm * 1.05).abs() < 1e-10);
    }

    #[test]
    fn test_perpetuity() {
        let p = perpetuity(0.05).unwrap();
        assert!((p - 20.0).abs() < 1e-10);

        // Negative rate should error
        assert!(perpetuity(-0.01).is_err());
        assert!(perpetuity(0.0).is_err());
    }

    #[test]
    fn test_rate_conversions() {
        // 12% nominal compounded monthly should equal ~12.68% effective
        let effective = effective_from_nominal(0.12, 12).unwrap();
        assert!((effective - 0.1268).abs() < 0.001);

        // Convert back
        let nominal = nominal_from_effective(effective, 12).unwrap();
        assert!((nominal - 0.12).abs() < 1e-10);
    }

    #[test]
    fn test_force_of_interest() {
        let delta = force_of_interest(0.05).unwrap();
        assert!((delta - 0.04879).abs() < 0.001);
    }

    #[test]
    fn test_day_count_convention() {
        use chrono::NaiveDate;

        let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2024, 7, 1).unwrap();

        let frac = DayCountConvention::Actual365
            .year_fraction(start, end)
            .unwrap();
        assert!((frac - 0.4986301369863014).abs() < 1e-10);
    }
}
