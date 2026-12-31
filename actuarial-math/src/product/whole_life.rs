//! Whole Life Insurance Product
//!
//! A self-contained product implementation for whole life insurance.
//!
//! # Input Variables
//! - `issue_age`: Age at policy issue
//! - `face_amount`: Death benefit amount
//! - `premium`: Annual premium
//! - `premium_years`: Premium payment period in years (from `product_params`, defaults to whole life)
//! - `cash_value_factors`: Cash value schedule by policy year (optional, from `product_params`)
//!
//! # Output Variables (Cash Flow Categories)
//! - `PremiumReceived`: Expected annual premium income
//! - `DeathClaim`: Expected annual death benefit payments
//! - `SurrenderBenefit`: Expected annual surrender payments (cash value * lapse rate)
//!
//! # Assumptions
//! - Mortality table (required)
//! - Lapse table (optional)
//! - Discount rate (required)
//!
//! # Creating a Variant
//!
//! To create a participating whole life or limited-pay whole life:
//! 1. Copy this file
//! 2. Modify the calculation logic or add dividend cash flow categories
//! 3. Register the new product with a distinct product code

use chrono::NaiveDate;
use serde_json;

use crate::error::{ActuarialError, ActuarialResult};
use crate::fixed::{ProjectionAssumptions, WholeLifeProduct, project_whole_life};

use std::sync::Arc;

use super::ProductKinds;
use super::{
    AssumptionSet, CashFlowCategory, LifecycleEvent, PeriodCashFlows, PolicyInputs,
    ProductDefinition, ProductProjection, ProductProjectionSummary, TerminationReason,
    add_years_to_date,
};

// ============================================================================
// Product Definition
// ============================================================================

/// Whole Life product definition.
pub struct WholeLifeDefinition {
    product_code: String,
    product_name: String,
    description: String,
    /// Default premium payment years (e.g., 20 for 20-pay whole life)
    default_premium_years: u32,
}

impl WholeLifeDefinition {
    /// Create a new whole life product definition.
    ///
    /// # Arguments
    /// * `product_code` - Unique code (e.g., "WL_20PAY", "WL_LIFE")
    /// * `premium_years` - Default premium payment years (use a large number for life-pay)
    pub fn new(product_code: &str, premium_years: u32) -> Self {
        let pay_description = if premium_years >= 100 {
            "Life-Pay".to_string()
        } else {
            format!("{}-Pay", premium_years)
        };

        Self {
            product_code: product_code.to_string(),
            product_name: format!("{} Whole Life", pay_description),
            description: format!(
                "Whole life insurance with {}-year premium payment period",
                premium_years
            ),
            default_premium_years: premium_years,
        }
    }

    /// Set a custom product name.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.product_name = name.into();
        self
    }

    /// Set a custom description.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }
}

impl ProductDefinition for WholeLifeDefinition {
    fn product_code(&self) -> &str {
        &self.product_code
    }

    fn product_name(&self) -> &str {
        &self.product_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn create_projection(
        &self,
        policy: &PolicyInputs,
        assumptions: &dyn AssumptionSet,
        start_date: NaiveDate,
    ) -> ActuarialResult<Box<dyn ProductProjection>> {
        let premium_years: u32 = policy
            .get_product_param("premium_years")
            .unwrap_or(self.default_premium_years);

        let cash_value_factors: Option<Vec<f64>> = policy.get_product_param("cash_value_factors");

        // Build the underlying product struct
        let mut product = WholeLifeProduct::new(
            policy.policy_id.to_string(),
            policy.issue_age,
            policy.face_amount,
            policy.premium,
            premium_years,
        );

        if let Some(factors) = cash_value_factors {
            product = product.with_cash_values(factors);
        }

        // Get assumptions
        let mortality = assumptions.mortality().ok_or_else(|| {
            ActuarialError::MissingData("Mortality table required for whole life".to_string())
        })?;

        let mut fixed_assumptions =
            ProjectionAssumptions::new(mortality, assumptions.discount_rate());
        if let Some(lapse) = assumptions.lapse() {
            fixed_assumptions = fixed_assumptions.with_lapse(lapse);
        }
        if let Some(max) = assumptions.max_periods() {
            fixed_assumptions = fixed_assumptions.with_max_years(max);
        }

        // Run projection eagerly on the monthly driver
        let projection = project_whole_life(&product, &fixed_assumptions)?;

        Ok(Box::new(WholeLifeProjection {
            projection,
            current_period: 0,
            start_date,
        }))
    }

    fn cash_flow_categories(&self) -> Vec<CashFlowCategory> {
        vec![
            CashFlowCategory::PremiumReceived,
            CashFlowCategory::DeathClaim,
            CashFlowCategory::SurrenderBenefit,
            CashFlowCategory::ReserveChange,
        ]
    }
}

// ============================================================================
// Projection Instance
// ============================================================================

struct WholeLifeProjection {
    projection: crate::fixed::Projection,
    current_period: usize,
    start_date: NaiveDate,
}

impl ProductProjection for WholeLifeProjection {
    fn advance(&mut self) -> Option<PeriodCashFlows> {
        if self.current_period >= self.projection.periods.len() {
            return None;
        }

        let period = &self.projection.periods[self.current_period];
        self.current_period += 1;

        let projection_date = add_years_to_date(self.start_date, period.period);

        let mut cash_flows = PeriodCashFlows::new(period.period, projection_date);
        cash_flows.add(CashFlowCategory::PremiumReceived, period.premium);
        cash_flows.add(CashFlowCategory::DeathClaim, period.death_benefit);
        cash_flows.add(CashFlowCategory::SurrenderBenefit, period.surrender_benefit);
        // Whole life endows for its face at the limiting age (`fixed::mod.rs`
        // books it on the final period); term has no such payout and its bridge
        // emits nothing here.
        cash_flows.add(CashFlowCategory::MaturityBenefit, period.maturity_benefit);

        // Lifecycle events
        if period.premium.abs() > 1e-10 {
            cash_flows.add_event(LifecycleEvent::PremiumDue);
        }
        if self.current_period == self.projection.periods.len() {
            let reason = if period.eop_inforce < 1e-10 {
                TerminationReason::FullyDecremented
            } else {
                TerminationReason::Matured
            };
            cash_flows.add_event(LifecycleEvent::PolicyTerminated { reason });
        }

        Some(cash_flows)
    }

    fn summary(&self) -> ProductProjectionSummary {
        ProductProjectionSummary {
            total_periods: self.projection.periods.len() as u32,
            npv: self.projection.npv,
            pv_premiums: self.projection.pv_premiums,
            pv_benefits: self.projection.pv_benefits,
            ..Default::default()
        }
    }

    fn period_detail(&self) -> Option<serde_json::Value> {
        if self.current_period == 0 || self.current_period > self.projection.periods.len() {
            return None;
        }
        let period = &self.projection.periods[self.current_period - 1];
        Some(serde_json::json!({
            "bop_inforce": period.bop_inforce,
            "eop_inforce": period.eop_inforce,
            "present_value": period.present_value,
        }))
    }
}

// ============================================================================
// Tests
// ============================================================================

/// The `kind` name this product answers to in `config/product_mappings.toml`.
pub const KIND: &str = "whole_life";

/// Register this product's kind.
///
/// Parameterised by `premium_years`; 100 is the "Life-Pay" encoding.
pub fn register_kind(kinds: &mut ProductKinds) {
    kinds.register(KIND, |code, section| {
        let years = section.u32_param(code, "premium_years")?;
        Ok(Arc::new(WholeLifeDefinition::new(code, years)) as Arc<dyn ProductDefinition>)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mortality::{MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable};
    use crate::product::SimpleAssumptionSet;
    use uuid::Uuid;

    fn test_mortality() -> MortalityAssumptionSet {
        let min_age = 0u32;
        let max_age = 120u32;
        let max_policy_year = 100u32;

        let num_ages = (max_age - min_age + 1) as usize;
        let mut rates = vec![0.0; num_ages * max_policy_year as usize];

        for age in min_age..=max_age {
            for py in 1..=max_policy_year {
                let offset =
                    (age - min_age) as usize * max_policy_year as usize + (py - 1) as usize;
                let attained_age = age + py - 1;
                rates[offset] = 0.001 * (1.0 + attained_age as f64 / 100.0);
            }
        }

        let base = MortalityTable::new(rates, min_age, max_age, max_policy_year, 0);
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&base, &[]);
        MortalityAssumptionSet::new(precomputed)
    }

    #[test]
    fn test_whole_life_definition_metadata() {
        let def = WholeLifeDefinition::new("WL_20PAY", 20);
        assert_eq!(def.product_code(), "WL_20PAY");
        assert!(def.product_name().contains("20-Pay"));
    }

    #[test]
    fn test_whole_life_projection() {
        let def = WholeLifeDefinition::new("WL_20PAY", 20);
        let mortality = test_mortality();
        let assumptions = SimpleAssumptionSet::new(mortality, 0.05).with_max_periods(30);

        let policy = PolicyInputs::new(
            Uuid::new_v4(),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            35,
            500_000.0,
            5_000.0,
        );

        let start_date = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let mut projection = def
            .create_projection(&policy, &assumptions, start_date)
            .unwrap();

        let mut periods = Vec::new();
        while let Some(period) = projection.advance() {
            periods.push(period);
        }

        // Should have some periods (depends on mortality/max_years)
        assert!(!periods.is_empty());

        let summary = projection.summary();
        assert!(summary.pv_premiums > 0.0);
    }

    #[test]
    fn test_whole_life_equivalence_with_engine() {
        let mortality = test_mortality();
        let discount_rate = 0.05;

        // Direct monthly-driver path
        let product = WholeLifeProduct::new("test".to_string(), 35, 500_000.0, 5_000.0, 20);
        let direct_assumptions =
            ProjectionAssumptions::new(&mortality, discount_rate).with_max_years(30);
        let direct_result = project_whole_life(&product, &direct_assumptions).unwrap();

        // Product library path
        let def = WholeLifeDefinition::new("WL_20PAY", 20);
        let assumptions = SimpleAssumptionSet::new(mortality, discount_rate).with_max_periods(30);
        let policy = PolicyInputs::new(
            Uuid::new_v4(),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            35,
            500_000.0,
            5_000.0,
        );
        let start_date = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let mut projection = def
            .create_projection(&policy, &assumptions, start_date)
            .unwrap();

        while projection.advance().is_some() {}
        let summary = projection.summary();

        assert!(
            (summary.npv - direct_result.npv).abs() < 1e-10,
            "NPV mismatch: library={}, direct={}",
            summary.npv,
            direct_result.npv
        );
    }
}
