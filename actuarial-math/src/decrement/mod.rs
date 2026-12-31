//! Decrement Module
//!
//! This module provides multi-decrement modeling for disability, lapse, and mortality
//! as competing risks.
//!
//! # Overview
//!
//! The decrement module supports:
//! - Core decrement traits and types (`Decrement`, `StaticAssumption`, `DynamicAssumption`)
//! - Lapse tables (multi-dimensional)
//! - UDD (Uniform Distribution of Deaths) calculations
//! - Error handling for decrement operations
//!
//! # Two-Tier Architecture
//!
//! The module implements a two-tier assumption architecture:
//!
//! - **Tier 1 (Static)**: Pre-built dimension-specific tables (`StaticAssumption` trait)
//!   - Table dimensions (sex, product_type, etc.) determined at construction
//!   - Minimal lookup parameters (age, policy_year, duration)
//!   - Immutable, thread-safe, optimized for performance
//!
//! - **Tier 2 (Dynamic)**: Path-dependent scenario adjustments (`DynamicAssumption` trait)
//!   - Applied on top of static base rates
//!   - Scenario-specific (economic, policyholder behavior, etc.)
//!
//! # Example
//!
//! ```rust,ignore
//! use actuarial_math::decrement::{
//!     LapseTable, LapseMetadata, LapseBasis, LapseLookupParams,
//!     StaticAssumption,
//! };
//!
//! // Create a simple lapse table
//! let metadata = LapseMetadata::new(
//!     "Company_Lapse_2024".to_string(),
//!     "Company Experience".to_string(),
//!     "1.0".to_string(),
//!     LapseBasis::HealthyLife,
//! );
//! let rates = vec![0.10, 0.08, 0.06, 0.05, 0.04];
//! let table = LapseTable::new_simple(rates, metadata, 1, 5)?;
//!
//! // Look up a rate
//! let params = LapseLookupParams {
//!     issue_age: 35,
//!     policy_year: 3,
//! };
//! let rate = table.base_rate(&params);
//! ```

// Submodules
pub mod core;
pub mod error;
pub mod lapse;

// Re-export key items from core
pub use core::{
    AgeRange, ContextParameter, Decrement, DecrementContext, DecrementMetadata, DecrementType,
    DynamicAssumption, MorbidityType, PolicyYearRange, ScenarioContext, Sex, StaticAssumption,
    StaticAssumptionRegistry,
};

// Re-export error types
pub use error::{DecrementError, DecrementResult};

// Re-export lapse types
pub use lapse::{
    AdjustmentConditions, AdjustmentType, FaceAmountBand, LapseAdjustment, LapseBasis, LapseKey,
    LapseLookupParams, LapseMetadata, LapseRateStorage, LapseTable, PremiumMode, ProductType,
};

use crate::error::ActuarialError;

impl From<DecrementError> for ActuarialError {
    fn from(err: DecrementError) -> Self {
        ActuarialError::Decrement(format!("{}", err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sex_display() {
        assert_eq!(Sex::Male.to_string(), "Male");
        assert_eq!(Sex::Female.to_string(), "Female");
        assert_eq!(Sex::Unisex.to_string(), "Unisex");
    }

    #[test]
    fn test_decrement_type_from_core() {
        // Ensure types from core are re-exported correctly
        let dt = DecrementType::Mortality;
        assert_eq!(format!("{}", dt), "Mortality");

        let dt2 = DecrementType::Lapse;
        assert_eq!(format!("{}", dt2), "Lapse");
    }

    #[test]
    fn test_morbidity_type() {
        let mt = MorbidityType::CriticalIllness;
        assert_eq!(format!("{}", mt), "Critical Illness");

        let mt2 = MorbidityType::LongTermCare;
        assert_eq!(format!("{}", mt2), "Long-Term Care");
    }

    #[test]
    fn test_lapse_table_reexport() {
        let metadata = LapseMetadata::new(
            "Test".to_string(),
            "Test Source".to_string(),
            "1.0".to_string(),
            LapseBasis::HealthyLife,
        );

        let rates = vec![0.05, 0.04, 0.03];
        let table = LapseTable::new_simple(rates, metadata, 1, 3).unwrap();

        let params = LapseLookupParams {
            issue_age: 35,
            policy_year: 2,
        };
        let rate = StaticAssumption::base_rate(&table, &params);
        assert_eq!(rate, Some(0.04));
    }
}
