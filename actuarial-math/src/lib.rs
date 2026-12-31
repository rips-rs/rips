//! Actuarial Math Library
//!
//! High-performance actuarial calculations for the RIPS insurance projection system.
//! This library provides pure mathematical functions with no database dependencies,
//! migrated and adapted from the actuarial-rs library.
//!
//! # Architecture
//!
//! The library is organized into the following modules:
//!
//! - [`ad`] - Forward-mode automatic differentiation (`Dual<T, N>`, `DualScalar`)
//! - [`mortality`] - Mortality tables, improvements, and adjustments
//! - [`interest`] - Yield curves, annuities, present values, and day count conventions
//! - [`decrement`] - Multi-decrement modeling (disability, lapse, mortality)
//! - [`parallel`] - Parallel processing infrastructure for large-scale projections
//! - [`common`] - Shared utilities including lineage tracking and metadata
//! - [`validation`] - Input validation and sanitization
//! - [`fixed`] - Fixed product engine for Term/Whole Life (parallel batch processing)
//! - The Universal Life cycle driver now lives in the `flexible-engine`
//!   crate, which depends on this one (see ADR-004).
//! - [`attribution`] - Assumption attribution and decomposition waterfall analysis
//! - [`git`] - Git source provenance for reproducible data loading
//!
//! # Design Principles
//!
//! 1. **Sync-First**: All calculations are synchronous for predictable performance
//! 2. **Parallel-Friendly**: Immutable data structures work with rayon
//! 3. **Two-Tier Storage**: HashMap for construction, dense arrays for production
//! 4. **Audit Trails**: Table lineage tracking with SHA-256 fingerprinting
//!
//! # Example
//!
//! ```rust,ignore
//! use actuarial_math::interest::{present_value_factor, annuity_immediate};
//! use actuarial_math::mortality::MortalityTable;
//!
//! // Calculate present value
//! let pv = present_value_factor(0.05, 10);
//!
//! // Calculate annuity
//! let annuity = annuity_immediate(0.05, 20);
//! ```

/// Stand-in for `std::assert_matches::assert_matches!`, which is still unstable
/// as of Rust 1.96 (verified by compiler probe — despite release-notes claims).
/// Asserts that a value matches a pattern, panicking with the value's `Debug`
/// representation on failure — unlike `assert!(matches!(..))`, which loses the
/// value. Mirrors the std macro's pattern/guard grammar exactly, so when std
/// stabilizes it this macro can be deleted and callers switched to
/// `use std::assert_matches::assert_matches;` with no call-site changes.
#[macro_export]
macro_rules! assert_matches {
    ($value:expr, $($pattern:pat_param)|+ $(if $guard:expr)? $(,)?) => {
        match $value {
            $($pattern)|+ $(if $guard)? => {}
            ref v => panic!(
                "assertion failed: `{:?}` does not match `{}`",
                v,
                stringify!($($pattern)|+ $(if $guard)?)
            ),
        }
    };
}

// Forward-mode automatic differentiation (`spec/pathwise-ad-greeks`)
pub mod ad;

// Core modules - migrated from actuarial-rs
pub mod adjustment_order;
pub mod common;
pub mod decrement;
pub mod error;
pub mod interest;
pub mod mortality;
pub mod parallel;
pub mod validation;

// RIPS-specific modules - new implementations
pub mod attribution;
pub mod config;
pub mod fixed;

/// The policy-month driver and its product families (ADR-005).
pub mod policy_month;

/// Annuity chassis: the deferred monthly march (`spec/variable-annuity`).
pub mod annuity;

// Phase 4: System Integration
pub mod integration;

// Phase 5: Product Library
pub mod product;

// Phase 1: Git Source Provenance
pub mod git;

// Composable assumption architecture

// Reinsurance treaty modeling
pub mod reinsurance;

// Stochastic economic scenario generation (3-factor CIR)
pub mod scenario;

// GPU-accelerated stochastic inner loops (feature-gated)
pub mod gpu;
pub mod gpvad;

// Optimal-transport (1D Wasserstein) robust tail risk & scenario drift (#444)
pub mod optimal_transport;

// Pure-Rust numerical optimization (Goldfarb-Idnani convex QP, #449)
pub mod optimization;

// Dynamic Variable Annuity hedging primitives (#450)
pub mod hedging;

// Calculation trace — per-policy DAG of computed values for variance analysis
pub mod trace;

// Re-export adjustment order for convenience
pub use adjustment_order::AdjustmentOrder;

// Re-export error types
pub use error::{ActuarialError, ActuarialResult};

/// Crate-root re-export so call sites can say `actuarial_math::ProjectionBasis`
/// rather than reaching through a module. Preferred at the call sites Phase 4
/// rewrites (`spec/separate-flexible-crate` Task 1, decision 3).
pub use common::ProjectionBasis;

// Re-export integration types
pub use integration::{GeneratedJournalEntry, GeneratedTransaction};

// Re-export attribution types
pub use attribution::{
    AttributionConfig, AttributionInput, AttributionProduct, AttributionResult,
    DecompositionStrategy, run_attribution,
};

// Re-export product library types
pub use product::{
    AssumptionSet, CashFlowCategory, CashFlowItem, PeriodCashFlows, PolicyInputs,
    ProductDefinition, ProductLibrary, ProductProjection, ProductProjectionSummary,
    SimpleAssumptionSet,
};

// Re-export extensible transaction generation
pub use integration::transaction_generator::{
    ExtensibleAccountMappings, generate_transactions_from_cash_flows,
};

// Re-export git types
pub use git::{GitError, GitRepoConfig, GitRepoConfigs, GitResult, GitSourceManager};

// Version information
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Library metadata for audit trails
pub fn library_info() -> LibraryInfo {
    LibraryInfo {
        name: "actuarial-math",
        version: VERSION,
        source: "rips-workspace",
    }
}

/// Library metadata structure
#[derive(Debug, Clone, Copy)]
pub struct LibraryInfo {
    pub name: &'static str,
    pub version: &'static str,
    pub source: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_library_info() {
        let info = library_info();
        assert_eq!(info.name, "actuarial-math");
        assert!(!info.version.is_empty());
    }
}
