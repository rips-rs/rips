//! Term Life Insurance Product
//!
//! A self-contained product implementation for level and decreasing term life insurance.
//!
//! # Input Variables
//! - `issue_age`: Age at policy issue
//! - `face_amount`: Death benefit amount
//! - `premium`: Annual premium
//! - `term_years`: Coverage period in years (from product definition or policy `product_params`)
//! - `premium_term`: Premium payment period, defaults to `term_years` (optional, from `product_params`)
//! - `is_decreasing`: Whether face amount decreases over time (optional, from `product_params`)
//!
//! # Output Variables (Cash Flow Categories)
//! - `PremiumReceived`: Expected annual premium income
//! - `DeathClaim`: Expected annual death benefit payments
//! - `SurrenderBenefit`: Expected annual surrender payments (always zero for term)
//!
//! # Assumptions
//! - Mortality table (required)
//! - Lapse table (optional)
//! - Discount rate (required)
//!
//! # Creating a Variant
//!
//! To create a new term product (e.g., a 10-year term with different defaults):
//! 1. Copy this file
//! 2. Change the `product_code` and `product_name`
//! 3. Modify the calculation logic in `TermLifeProjection` as needed
//! 4. Register the new product in the `ProductLibrary`

use chrono::NaiveDate;
use serde_json;

use crate::error::{ActuarialError, ActuarialResult};
use crate::fixed::{ProjectionAssumptions, TermLifeProduct, project_term_life};

use std::sync::Arc;

use super::ProductKinds;
use super::{
    AssumptionSet, CashFlowCategory, LifecycleEvent, PeriodCashFlows, PolicyInputs,
    ProductDefinition, ProductProjection, ProductProjectionSummary, TerminationReason,
    add_years_to_date,
};

// ============================================================================
// Product Definition (the "workbook template")
// ============================================================================

/// Term Life product definition.
///
/// Parameterized by `term_years` at construction time. Register multiple
/// instances for different term lengths (e.g., "TERM_10", "TERM_20", "TERM_30").
pub struct TermLifeDefinition {
    product_code: String,
    product_name: String,
    description: String,
    /// Default term length in years (can be overridden per policy via `product_params`)
    default_term_years: u32,
}

impl TermLifeDefinition {
    /// Create a new term life product definition.
    ///
    /// # Arguments
    /// * `product_code` - Unique code (e.g., "TERM_20")
    /// * `term_years` - Default coverage period in years
    pub fn new(product_code: &str, term_years: u32) -> Self {
        Self {
            product_code: product_code.to_string(),
            product_name: format!("{}-Year Term Life", term_years),
            description: format!(
                "Level term life insurance with {}-year coverage period",
                term_years
            ),
            default_term_years: term_years,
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

impl ProductDefinition for TermLifeDefinition {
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
        // Extract term years: policy-specific override or product default
        let term_years: u32 = policy
            .get_product_param("term_years")
            .unwrap_or(self.default_term_years);

        let premium_term: Option<u32> = policy.get_product_param("premium_term");
        let is_decreasing: bool = policy.get_product_param("is_decreasing").unwrap_or(false);

        // Build the underlying product struct
        let mut product = TermLifeProduct::new(
            policy.policy_id.to_string(),
            policy.issue_age,
            term_years,
            policy.face_amount,
            policy.premium,
        );

        if let Some(pt) = premium_term {
            product = product.with_premium_term(pt);
        }
        if is_decreasing {
            product = product.with_decreasing();
        }

        // Get assumptions
        let mortality = assumptions.mortality().ok_or_else(|| {
            ActuarialError::MissingData("Mortality table required for term life".to_string())
        })?;

        let mut fixed_assumptions =
            ProjectionAssumptions::new(mortality, assumptions.discount_rate());
        if let Some(lapse) = assumptions.lapse() {
            fixed_assumptions = fixed_assumptions.with_lapse(lapse);
        }
        if let Some(max) = assumptions.max_periods() {
            fixed_assumptions = fixed_assumptions.with_max_years(max);
        }

        // Run the full projection eagerly on the monthly driver
        let projection = project_term_life(&product, &fixed_assumptions)?;

        Ok(Box::new(TermLifeProjection {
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
// Projection Instance (the "live workbook")
// ============================================================================

/// A live term life projection that yields periods from a pre-computed projection.
struct TermLifeProjection {
    /// The completed projection (computed eagerly)
    projection: crate::fixed::Projection,
    /// Index into the periods vector
    current_period: usize,
    /// Projection start date for calendar date calculation
    start_date: NaiveDate,
}

impl ProductProjection for TermLifeProjection {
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

        // Lifecycle events
        if period.premium.abs() > 1e-10 {
            cash_flows.add_event(LifecycleEvent::PremiumDue);
        }
        // Last period: determine termination reason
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
pub const KIND: &str = "term_life";

/// Register this product's kind.
///
/// Parameterised by `term_years`, so one kind serves TERM_10, TERM_20
/// and TERM_30 — the code and the term come from configuration.
pub fn register_kind(kinds: &mut ProductKinds) {
    kinds.register(KIND, |code, section| {
        let years = section.u32_param(code, "term_years")?;
        Ok(Arc::new(TermLifeDefinition::new(code, years)) as Arc<dyn ProductDefinition>)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mortality::{MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable};
    use crate::product::SimpleAssumptionSet;
    use uuid::Uuid;

    /// Create a simple mortality table for testing.
    fn test_mortality() -> MortalityAssumptionSet {
        // Create a simple table: qx = 0.001 * (1 + age/100) for all ages
        let min_age = 0u32;
        let max_age = 120u32;
        let max_policy_year = 50u32;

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
    fn test_term_life_definition_metadata() {
        let def = TermLifeDefinition::new("TERM_20", 20);
        assert_eq!(def.product_code(), "TERM_20");
        assert_eq!(def.product_name(), "20-Year Term Life");
        assert!(!def.description().is_empty());
    }

    #[test]
    fn test_term_life_cash_flow_categories() {
        let def = TermLifeDefinition::new("TERM_20", 20);
        let categories = def.cash_flow_categories();
        assert_eq!(categories.len(), 4);
        assert!(categories.contains(&CashFlowCategory::PremiumReceived));
        assert!(categories.contains(&CashFlowCategory::DeathClaim));
        assert!(categories.contains(&CashFlowCategory::SurrenderBenefit));
        assert!(categories.contains(&CashFlowCategory::ReserveChange));
    }

    #[test]
    fn test_term_life_projection() {
        let def = TermLifeDefinition::new("TERM_20", 20);
        let mortality = test_mortality();
        let assumptions = SimpleAssumptionSet::new(mortality, 0.05);

        let policy = PolicyInputs::new(
            Uuid::new_v4(),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            35,
            500_000.0,
            1_000.0,
        );

        let start_date = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let mut projection = def
            .create_projection(&policy, &assumptions, start_date)
            .unwrap();

        // Collect all periods
        let mut periods = Vec::new();
        while let Some(period) = projection.advance() {
            periods.push(period);
        }

        // Should have 20 periods for a 20-year term
        assert_eq!(periods.len(), 20);

        // First period should have premium
        let first = &periods[0];
        assert_eq!(first.period_number, 1);
        assert!(first.amount_for(&CashFlowCategory::PremiumReceived) > 0.0);

        // Summary should have reasonable values
        let summary = projection.summary();
        assert_eq!(summary.total_periods, 20);
        assert!(summary.pv_premiums > 0.0);
    }

    #[test]
    fn test_term_life_equivalence_with_engine() {
        // Verify that the product library path produces the same NPV as direct engine call
        let mortality = test_mortality();
        let discount_rate = 0.05;

        // Direct monthly-driver path
        let product = TermLifeProduct::new("test".to_string(), 35, 20, 500_000.0, 1_000.0);
        let direct_assumptions = ProjectionAssumptions::new(&mortality, discount_rate);
        let direct_result = project_term_life(&product, &direct_assumptions).unwrap();

        // Product library path
        let def = TermLifeDefinition::new("TERM_20", 20);
        let assumptions = SimpleAssumptionSet::new(mortality, discount_rate);
        let policy = PolicyInputs::new(
            Uuid::new_v4(),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            35,
            500_000.0,
            1_000.0,
        );
        let start_date = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let mut projection = def
            .create_projection(&policy, &assumptions, start_date)
            .unwrap();

        // Drain all periods
        while projection.advance().is_some() {}
        let summary = projection.summary();

        // NPV should be identical
        assert!(
            (summary.npv - direct_result.npv).abs() < 1e-10,
            "NPV mismatch: library={}, direct={}",
            summary.npv,
            direct_result.npv
        );
        assert!(
            (summary.pv_premiums - direct_result.pv_premiums).abs() < 1e-10,
            "PV premiums mismatch"
        );
        assert!(
            (summary.pv_benefits - direct_result.pv_benefits).abs() < 1e-10,
            "PV benefits mismatch"
        );
    }

    #[test]
    fn test_term_life_with_product_param_fields() {
        let def = TermLifeDefinition::new("TERM_DEFAULT", 30);
        let mortality = test_mortality();
        let assumptions = SimpleAssumptionSet::new(mortality, 0.05);

        // Override term_years via product_params field
        let policy = PolicyInputs::new(
            Uuid::new_v4(),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            35,
            500_000.0,
            1_000.0,
        )
        .with_product_param("term_years", serde_json::json!(10));

        let start_date = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let mut projection = def
            .create_projection(&policy, &assumptions, start_date)
            .unwrap();

        let mut count = 0;
        while projection.advance().is_some() {
            count += 1;
        }

        // Should use the overridden 10-year term, not the default 30
        assert_eq!(count, 10);
    }

    #[test]
    fn test_term_life_no_reserves_without_assumptions() {
        let def = TermLifeDefinition::new("TERM_20", 20);
        let mortality = test_mortality();
        // No reserve assumptions
        let assumptions = SimpleAssumptionSet::new(mortality, 0.05);

        let policy = PolicyInputs::new(
            Uuid::new_v4(),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            35,
            500_000.0,
            1_000.0,
        );

        let start_date = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let mut projection = def
            .create_projection(&policy, &assumptions, start_date)
            .unwrap();

        let period = projection.advance().unwrap();
        // Without reserve assumptions, there should be no ReserveChange item
        let reserve_items: Vec<_> = period
            .items
            .iter()
            .filter(|i| i.category == CashFlowCategory::ReserveChange)
            .collect();
        assert!(
            reserve_items.is_empty(),
            "Should not emit ReserveChange without reserve assumptions"
        );
    }

    #[test]
    fn test_term_life_lifecycle_events() {
        let def = TermLifeDefinition::new("TERM_20", 20);
        let mortality = test_mortality();
        let assumptions = SimpleAssumptionSet::new(mortality, 0.05);

        let policy = PolicyInputs::new(
            Uuid::new_v4(),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            35,
            500_000.0,
            1_000.0,
        );

        let start_date = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let mut projection = def
            .create_projection(&policy, &assumptions, start_date)
            .unwrap();

        let mut periods = Vec::new();
        while let Some(period) = projection.advance() {
            periods.push(period);
        }

        assert_eq!(periods.len(), 20);

        // Periods with premium should have PremiumDue
        for period in &periods {
            let has_premium = period.amount_for(&CashFlowCategory::PremiumReceived).abs() > 1e-10;
            let has_premium_event = period.events.contains(&LifecycleEvent::PremiumDue);
            assert_eq!(
                has_premium, has_premium_event,
                "PremiumDue event should match premium presence at period {}",
                period.period_number
            );
        }

        // Last period should have PolicyTerminated
        let last = periods.last().unwrap();
        let terminated = last
            .events
            .iter()
            .any(|e| matches!(e, LifecycleEvent::PolicyTerminated { .. }));
        assert!(terminated, "Last period should have PolicyTerminated event");

        // Term life should terminate with Matured reason
        assert!(
            last.events.contains(&LifecycleEvent::PolicyTerminated {
                reason: TerminationReason::Matured
            }),
            "20-year term should terminate with Matured reason"
        );

        // Middle periods should not have PolicyTerminated
        let mid = &periods[10];
        assert!(
            !mid.events
                .iter()
                .any(|e| matches!(e, LifecycleEvent::PolicyTerminated { .. })),
            "Middle period should not have PolicyTerminated"
        );
    }
}
