//! Universal Life Insurance Product
//!
//! Moved here from `product/` by `spec/separate-flexible-crate` Task 6. This
//! adapter drives `FlexibleProductEngine`, so leaving it in `product` kept
//! `product` importing `flexible` — and once the engine is its own crate,
//! `actuarial-math` will not be able to name it at all. The workbook adapter
//! travels with the engine it wraps; `term_life` and `whole_life` stay behind
//! because they drive the monthly policy-month driver, which stays.
//!
//! A self-contained product implementation for universal life (UL) insurance.
//!
//! # Input Variables
//! - `issue_age`: Age at policy issue
//! - `face_amount`: Initial death benefit amount
//! - `premium`: Target annual premium (used as initial premium if no account_value)
//! - `account_value`: Initial account value (optional, from `product_params`, defaults to premium)
//! - `db_option`: Death benefit option - "A", "B", or "C" (optional, from `product_params`)
//! - `guaranteed_rate`: Guaranteed minimum interest rate (optional, from `product_params`)
//! - `minimum_premium`: Minimum premium to keep in force (optional, from `product_params`)
//!
//! # Output Variables (Cash Flow Categories)
//! - `PremiumReceived`: Monthly premium income
//! - `DeathClaim`: Monthly death claims paid
//! - `SurrenderBenefit`: Monthly surrender payments
//! - `Custom("coi_charge")`: Monthly cost of insurance charges
//! - `Custom("expense_charge")`: Monthly expense charges
//!
//! # Assumptions
//! - Mortality table (required)
//! - Lapse table (optional)
//! - Discount rate (required)
//! - Credited rate (required for UL)
//!
//! # Creating a Variant
//!
//! For Indexed UL or Variable UL:
//! 1. Copy this file
//! 2. Modify the crediting strategy and add custom cash flow categories
//! 3. Register with a distinct product code

use chrono::NaiveDate;
use serde_json;

use crate::{DeathBenefitOption, FlexibleAssumptions, FlexibleProductEngine, UniversalLifeProduct};
use actuarial_math::error::{ActuarialError, ActuarialResult};

use std::sync::Arc;

use actuarial_math::product::ProductKinds;
use actuarial_math::product::{
    AssumptionSet, CashFlowCategory, LifecycleEvent, PeriodCashFlows, PolicyInputs,
    ProductDefinition, ProductProjection, ProductProjectionSummary, TerminationReason,
    add_months_to_date,
};

// ============================================================================
// Product Definition
// ============================================================================

/// Universal Life product definition.
pub struct UniversalLifeDefinition {
    product_code: String,
    product_name: String,
    description: String,
    engine: FlexibleProductEngine,
}

impl UniversalLifeDefinition {
    /// Create a new Universal Life product definition.
    pub fn new(product_code: &str) -> Self {
        Self {
            product_code: product_code.to_string(),
            product_name: "Universal Life".to_string(),
            description:
                "Flexible premium universal life insurance with account value accumulation"
                    .to_string(),
            engine: FlexibleProductEngine::new(),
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

impl ProductDefinition for UniversalLifeDefinition {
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
        // Build the underlying UL product
        let mut product = UniversalLifeProduct::new(
            policy.policy_id.to_string(),
            policy.issue_age,
            policy.face_amount,
            policy.premium,
        );

        // Apply optional product-specific fields from product_params
        if let Some(db_option_str) = policy.get_product_param::<String>("db_option") {
            let db_option = match db_option_str.as_str() {
                "A" | "LevelA" => DeathBenefitOption::LevelA,
                "B" | "IncreasingB" => DeathBenefitOption::IncreasingB,
                "C" | "ReturnOfPremiumC" => DeathBenefitOption::ReturnOfPremiumC,
                other => {
                    return Err(ActuarialError::Validation(format!(
                        "Invalid UL db_option '{other}': expected A/LevelA, B/IncreasingB, \
                         or C/ReturnOfPremiumC"
                    )));
                }
            };
            product = product.with_db_option(db_option);
        }

        if let Some(guaranteed_rate) = policy.get_product_param::<f64>("guaranteed_rate") {
            if !guaranteed_rate.is_finite() || guaranteed_rate < 0.0 {
                return Err(ActuarialError::Validation(format!(
                    "Invalid UL guaranteed_rate {guaranteed_rate}: must be finite and >= 0.0"
                )));
            }
            product = product.with_guaranteed_rate(guaranteed_rate);
        }

        if let Some(minimum_premium) = policy.get_product_param::<f64>("minimum_premium") {
            if !minimum_premium.is_finite() || minimum_premium < 0.0 {
                return Err(ActuarialError::Validation(format!(
                    "Invalid UL minimum_premium {minimum_premium}: must be finite and >= 0.0"
                )));
            }
            product = product.with_minimum_premium(minimum_premium);
        }

        if let Some(corridor_factors) = policy.get_product_param::<Vec<f64>>("corridor_factors") {
            if corridor_factors.iter().any(|f| !f.is_finite() || *f < 1.0) {
                return Err(ActuarialError::Validation(
                    "Invalid UL corridor_factors: all entries must be finite and >= 1.0"
                        .to_string(),
                ));
            }
            product = product.with_corridor_factors(corridor_factors);
        } else if let Some(corridor_factor) = policy.get_product_param::<f64>("corridor_factor") {
            if !corridor_factor.is_finite() || corridor_factor < 1.0 {
                return Err(ActuarialError::Validation(format!(
                    "Invalid UL corridor_factor {corridor_factor}: must be finite and >= 1.0"
                )));
            }
            product = product.with_corridor_factor(corridor_factor);
        }

        // Get initial premium (account value or premium)
        let initial_premium: f64 = policy
            .get_product_param("account_value")
            .unwrap_or(policy.premium);
        if !initial_premium.is_finite() || initial_premium < 0.0 {
            return Err(ActuarialError::Validation(format!(
                "Invalid UL initial_premium/account_value {initial_premium}: must be finite and >= 0.0"
            )));
        }

        // Get assumptions
        let mortality = assumptions.mortality().ok_or_else(|| {
            ActuarialError::MissingData("Mortality table required for universal life".to_string())
        })?;

        let credited_rate = assumptions.credited_rate().ok_or_else(|| {
            ActuarialError::MissingData("Credited rate required for universal life".to_string())
        })?;

        let mut flex_assumptions = FlexibleAssumptions::new(mortality, credited_rate);
        flex_assumptions = flex_assumptions.with_discount_rate(assumptions.discount_rate());

        if let Some(lapse) = assumptions.lapse() {
            flex_assumptions = flex_assumptions.with_lapse(lapse);
        }
        if let Some(max) = assumptions.max_periods() {
            flex_assumptions = flex_assumptions.with_max_months(max);
        }

        // Run the full projection eagerly
        let projection = self
            .engine
            .project_ul(&product, &flex_assumptions, initial_premium)?;
        if let Some(ref reason) = projection.termination_reason
            && let Some(err_msg) = reason.strip_prefix("Error: ")
        {
            return Err(ActuarialError::FlexibleProduct(err_msg.to_string()));
        }

        Ok(Box::new(UniversalLifeProjection {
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
            CashFlowCategory::Custom("coi_charge".to_string()),
            CashFlowCategory::Custom("expense_charge".to_string()),
        ]
    }
}

// ============================================================================
// Projection Instance
// ============================================================================

struct UniversalLifeProjection {
    projection: crate::FlexibleProjection,
    current_period: usize,
    start_date: NaiveDate,
}

impl ProductProjection for UniversalLifeProjection {
    fn advance(&mut self) -> Option<PeriodCashFlows> {
        if self.current_period >= self.projection.periods.len() {
            return None;
        }

        let period = &self.projection.periods[self.current_period];
        self.current_period += 1;

        let projection_date = add_months_to_date(self.start_date, period.month);

        let mut cash_flows = PeriodCashFlows::new(period.month, projection_date);
        cash_flows.add(CashFlowCategory::PremiumReceived, period.premium);
        cash_flows.add(CashFlowCategory::DeathClaim, period.death_claims);
        cash_flows.add(
            CashFlowCategory::SurrenderBenefit,
            period.surrender_benefits,
        );
        cash_flows.add(CashFlowCategory::MaturityBenefit, period.maturity_benefit);
        cash_flows.add(
            CashFlowCategory::Custom("coi_charge".to_string()),
            period.coi_charge,
        );
        cash_flows.add(
            CashFlowCategory::Custom("expense_charge".to_string()),
            period.expense_charges,
        );

        // Lifecycle events
        if period.premium.abs() > 1e-10 {
            cash_flows.add_event(LifecycleEvent::PremiumDue);
        }
        // Policy anniversary at every 12-month boundary
        if period.month > 0 && period.month.is_multiple_of(12) {
            cash_flows.add_event(LifecycleEvent::PolicyAnniversary {
                policy_year: period.month / 12,
            });
        }
        // Last period: determine termination reason
        if self.current_period == self.projection.periods.len() {
            let reason = if let Some(ref term_reason) = self.projection.termination_reason {
                let lower = term_reason.to_ascii_lowercase();
                if lower.contains("lapse") {
                    TerminationReason::Lapsed
                } else if lower.contains("surrender") {
                    TerminationReason::Surrendered
                } else if lower.contains("decrement") {
                    TerminationReason::FullyDecremented
                } else if lower.contains("matur") {
                    TerminationReason::Matured
                } else {
                    tracing::warn!(
                        termination_reason = %term_reason,
                        "Unrecognized UL termination_reason; inferring from remaining inforce"
                    );
                    if period.eom_inforce < 1e-10 {
                        TerminationReason::FullyDecremented
                    } else {
                        TerminationReason::Matured
                    }
                }
            } else if period.eom_inforce < 1e-10 {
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
            pv_benefits: self.projection.pv_death_claims
                + self.projection.pv_surrender_benefits
                + self.projection.pv_maturity_benefits,
            termination_reason: self.projection.termination_reason.clone(),
            product_params: Some(serde_json::json!({
                "pv_death_claims": self.projection.pv_death_claims,
                "pv_surrender_benefits": self.projection.pv_surrender_benefits,
                "pv_maturity_benefits": self.projection.pv_maturity_benefits,
                "final_account_value": self.projection.final_account_value,
            })),
        }
    }

    fn period_detail(&self) -> Option<serde_json::Value> {
        if self.current_period == 0 || self.current_period > self.projection.periods.len() {
            return None;
        }
        let period = &self.projection.periods[self.current_period - 1];
        Some(serde_json::json!({
            "bom_account_value": period.bom_account_value,
            "eom_account_value": period.eom_account_value,
            "bom_inforce": period.bom_inforce,
            "eom_inforce": period.eom_inforce,
            "death_benefit": period.death_benefit,
            "surrender_value": period.surrender_value,
            "interest_credited": period.interest_credited,
        }))
    }
}

// ============================================================================
// Tests
// ============================================================================

/// The `kind` name this product answers to in `config/product_mappings.toml`.
pub const KIND: &str = "universal_life";

/// Register this product's kind.
///
/// Takes no parameters today. Unlike its siblings this product drives
/// `FlexibleProductEngine`, so when that engine moves to its own crate this
/// registration travels with it — which is the reason registration lives
/// beside the definition rather than in one central list.
pub fn register_kind(kinds: &mut ProductKinds) {
    kinds.register(KIND, |code, _section| {
        Ok(Arc::new(UniversalLifeDefinition::new(code)) as Arc<dyn ProductDefinition>)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use actuarial_math::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };
    use actuarial_math::product::SimpleAssumptionSet;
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
    fn test_ul_definition_metadata() {
        let def = UniversalLifeDefinition::new("UL_BASIC");
        assert_eq!(def.product_code(), "UL_BASIC");
        assert!(def.product_name().contains("Universal Life"));
    }

    #[test]
    fn test_ul_cash_flow_categories() {
        let def = UniversalLifeDefinition::new("UL_BASIC");
        let categories = def.cash_flow_categories();
        assert_eq!(categories.len(), 5);
        assert!(categories.contains(&CashFlowCategory::PremiumReceived));
        assert!(categories.contains(&CashFlowCategory::DeathClaim));
        assert!(categories.contains(&CashFlowCategory::Custom("coi_charge".to_string())));
    }

    #[test]
    fn test_ul_projection() {
        let def = UniversalLifeDefinition::new("UL_BASIC");
        let mortality = test_mortality();
        let assumptions = SimpleAssumptionSet::new(mortality, 0.05)
            .with_credited_rate(0.04)
            .with_max_periods(120); // 10 years in months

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

        // Should have monthly periods
        assert!(!periods.is_empty());

        // First period should have premium
        let first = &periods[0];
        assert!(first.amount_for(&CashFlowCategory::PremiumReceived) > 0.0);

        let summary = projection.summary();
        assert!(summary.pv_premiums > 0.0);
    }

    #[test]
    fn test_ul_equivalence_with_engine() {
        let mortality = test_mortality();
        let credited_rate = 0.04;
        let discount_rate = 0.05;

        // Direct engine path
        let engine = FlexibleProductEngine::new();
        let product = UniversalLifeProduct::new("test".to_string(), 35, 500_000.0, 5_000.0);
        let direct_assumptions = FlexibleAssumptions::new(&mortality, credited_rate)
            .with_discount_rate(discount_rate)
            .with_max_months(120);
        let direct_result = engine
            .project_ul(&product, &direct_assumptions, 5_000.0)
            .unwrap();

        // Product library path
        let def = UniversalLifeDefinition::new("UL_BASIC");
        let assumptions = SimpleAssumptionSet::new(mortality, discount_rate)
            .with_credited_rate(credited_rate)
            .with_max_periods(120);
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
            (summary.npv - direct_result.npv).abs() < 1e-6,
            "NPV mismatch: library={}, direct={}",
            summary.npv,
            direct_result.npv
        );
    }

    #[test]
    fn test_ul_lifecycle_events() {
        let def = UniversalLifeDefinition::new("UL_BASIC");
        let mortality = test_mortality();
        let assumptions = SimpleAssumptionSet::new(mortality, 0.05)
            .with_credited_rate(0.04)
            .with_max_periods(36); // 3 years in months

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

        assert!(!periods.is_empty());

        // Check for PolicyAnniversary at month 12 and 24
        let anniversary_months: Vec<u32> = periods
            .iter()
            .flat_map(|p| {
                p.events.iter().filter_map(|e| match e {
                    LifecycleEvent::PolicyAnniversary { policy_year } => Some(*policy_year),
                    _ => None,
                })
            })
            .collect();

        // Should have anniversaries at year 1 (month 12) and year 2 (month 24)
        // (month 36 is the last period, so year 3 anniversary depends on whether it's emitted)
        assert!(
            anniversary_months.contains(&1),
            "Should have year 1 anniversary, got {:?}",
            anniversary_months
        );
        assert!(
            anniversary_months.contains(&2),
            "Should have year 2 anniversary, got {:?}",
            anniversary_months
        );

        // Last period should have PolicyTerminated
        let last = periods.last().unwrap();
        assert!(
            last.events
                .iter()
                .any(|e| matches!(e, LifecycleEvent::PolicyTerminated { .. })),
            "Last period should have PolicyTerminated event"
        );
    }

    #[test]
    fn create_projection_rejects_unknown_db_option_and_invalid_params() {
        let def = UniversalLifeDefinition::new("UL_BASIC");
        let mortality = test_mortality();
        let assumptions = SimpleAssumptionSet::new(mortality, 0.05)
            .with_credited_rate(0.04)
            .with_max_periods(12);
        let start_date = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();

        let bad_db = PolicyInputs::new(Uuid::new_v4(), start_date, 35, 500_000.0, 5_000.0)
            .with_product_param("db_option", serde_json::json!("D"));
        let err = def
            .create_projection(&bad_db, &assumptions, start_date)
            .err()
            .expect("unknown db_option must fail loudly");
        assert_matches!(err, ActuarialError::Validation(_));

        let bad_guar = PolicyInputs::new(Uuid::new_v4(), start_date, 35, 500_000.0, 5_000.0)
            .with_product_param("guaranteed_rate", serde_json::json!(-0.02));
        let err2 = def
            .create_projection(&bad_guar, &assumptions, start_date)
            .err()
            .expect("negative guaranteed_rate must fail loudly");
        assert_matches!(err2, ActuarialError::Validation(_));
    }

    #[test]
    fn advance_maps_decrements_reason_to_fully_decremented() {
        let period = crate::output::MonthlyPeriod::new(1, 0.0, 0.0);
        let projection = crate::FlexibleProjection {
            product_id: "UL_TEST".to_string(),
            periods: vec![period],
            npv: 0.0,
            pv_premiums: 0.0,
            pv_death_claims: 0.0,
            pv_surrender_benefits: 0.0,
            pv_maturity_benefits: 0.0,
            final_account_value: 0.0,
            termination_reason: Some("Decrements".to_string()),
            solved_premium: None,
            endowment_not_achievable: false,
        };
        let mut proj = UniversalLifeProjection {
            projection,
            current_period: 0,
            start_date: NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
        };
        let cf = proj.advance().expect("single period");
        assert!(
            cf.events.iter().any(|e| matches!(
                e,
                LifecycleEvent::PolicyTerminated {
                    reason: TerminationReason::FullyDecremented
                }
            )),
            "Decrements reason must map to TerminationReason::FullyDecremented, got {:?}",
            cf.events
        );
    }
}
