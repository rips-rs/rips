//! IRC Section 7702 tax qualification types.
//!
//! Life insurance contracts must satisfy one of two tests to maintain
//! tax-advantaged status:
//!
//! - **GPT** (Guideline Premium Test, §7702(c)): cumulative premiums ≤ max(GSP, cumulative GLP)
//! - **CVAT** (Cash Value Accumulation Test, §7702(d)): cash value ≤ NSP for future benefits
//!
//! Both tests require corridor compliance (DB ≥ AV × corridor factor), which
//! is already enforced by `DeathBenefitOption::calculate_death_benefit()`.
//!
//! `CycleStep::Evaluate7702` is diagnostic: it evaluates compliance at end of
//! month and reports violations on `TaxQualificationState`. Active enforcement
//! is handled separately by `CycleStep::EnforceTaxLimits` before
//! `ApplyPremium` (capping/refunding GPT excess premiums and bumping the CVAT
//! specified amount) when included in the product's cycle.

use serde::{Deserialize, Serialize};

// ============================================================================
// Test Type
// ============================================================================

/// Which IRC §7702 test this product uses. Elected at product filing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TaxQualificationTest {
    /// §7702(c) Guideline Premium Test.
    /// Cumulative premiums paid must not exceed max(GSP, cumulative GLP).
    GPT,
    /// §7702(d) Cash Value Accumulation Test.
    /// Cash value must not exceed the net single premium for future benefits.
    CVAT,
}

// ============================================================================
// Runtime Spec (on UniversalLifeProduct)
// ============================================================================

/// Runtime specification for 7702 compliance, built from product TOML.
///
/// Lives on `UniversalLifeProduct`. The rate table names are resolved at
/// product build time; the actual lookup happens per-month in
/// `build_cycle_context_impl`.
#[derive(Debug, Clone)]
pub struct TaxQualificationSpec {
    /// Which test this product uses.
    pub test: TaxQualificationTest,
    /// Statutory interest rate for NSP/GSP/GLP computation (typically 0.04).
    pub statutory_interest_rate: f64,
    /// Mortality basis label (e.g., "2001_CSO"). Informational — the actual
    /// rates are baked into the pre-computed rate tables.
    pub mortality_basis: String,
}

// ============================================================================
// Per-Policy State
// ============================================================================

/// Per-policy tax qualification state tracked during projection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaxQualificationState {
    /// Whether the policy currently passes its 7702 test.
    #[serde(default = "default_true")]
    pub qualifies: bool,
    /// Amount by which the policy exceeds the test limit (0 if passing).
    #[serde(default)]
    pub excess_amount: f64,

    // --- GPT fields ---
    /// Guideline Single Premium for current death benefit.
    #[serde(default)]
    pub gsp: f64,
    /// Accumulated Guideline Level Premium limit (grows each policy anniversary).
    #[serde(default)]
    pub cumulative_glp_limit: f64,
    /// Current year's annual GLP.
    #[serde(default)]
    pub annual_glp: f64,

    // --- CVAT fields ---
    /// Current CVAT net single premium limit.
    #[serde(default)]
    pub cvat_nsp_limit: f64,
}

fn default_true() -> bool {
    true
}

impl TaxQualificationState {
    /// Create initial state for a new policy.
    pub fn new() -> Self {
        Self {
            qualifies: true,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_state_qualifies() {
        let state = TaxQualificationState::new();
        assert!(state.qualifies);
        assert_eq!(state.excess_amount, 0.0);
        assert_eq!(state.cvat_nsp_limit, 0.0);
        assert_eq!(state.gsp, 0.0);
        assert_eq!(state.cumulative_glp_limit, 0.0);
    }

    #[test]
    fn test_type_serialization() {
        let gpt = TaxQualificationTest::GPT;
        let json = serde_json::to_string(&gpt).unwrap();
        assert_eq!(json, "\"GPT\"");

        let cvat: TaxQualificationTest = serde_json::from_str("\"CVAT\"").unwrap();
        assert_eq!(cvat, TaxQualificationTest::CVAT);
    }
}
