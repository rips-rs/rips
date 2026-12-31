//! Fixed Product Types and Projections
//!
//! Product specifications, assumptions, discount caches, reserve calculators,
//! and annual roll-up projections backed by the monthly policy-month driver
//! (`crate::policy_month::schedule`).

pub mod monthly;
pub mod reserves;

pub use monthly::{
    FixedProductRef, FixedProductSpec, FixedProductTemplate, project_fixed_annual,
    project_term_life, project_whole_life,
};
pub use reserves::{
    CrvmReserves, NetLevelReserves, WholeLifeValues, crvm_whole_life_reserves,
    net_level_premium_reserves, verify_net_level_cross_forms, whole_life_values,
};

use crate::decrement::lapse::LapseTable;
use crate::error::{ActuarialError, ActuarialResult};
use crate::interest::present_value_factor;
use crate::mortality::{MortalityAssumptionSet, UnderwritingAdjustments};
use crate::validation::{validate_interest_rate, validate_projection_years};
use serde::{Deserialize, Serialize};

// ============================================================================
// Product Definition Types
// ============================================================================

/// Term life product specification
///
/// Represents a term life insurance product with level or decreasing benefits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TermLifeProduct {
    /// Product identifier
    pub product_id: String,
    /// Issue age of the insured
    pub issue_age: u32,
    /// Term length in years
    pub term: u32,
    /// Face amount of insurance
    pub face_amount: f64,
    /// Annual premium
    pub annual_premium: f64,
    /// Premium payment term (if different from coverage term)
    pub premium_term: Option<u32>,
    /// Whether this is a decreasing term policy
    pub is_decreasing: bool,
    /// The policy's issue year, for a generational mortality table
    /// (`spec/generational-mortality-improvement`); `None` when unknown.
    pub issue_year: Option<u32>,
}

impl TermLifeProduct {
    /// Create a new level term life product
    pub fn new(
        product_id: impl Into<String>,
        issue_age: u32,
        term: u32,
        face_amount: f64,
        annual_premium: f64,
    ) -> Self {
        Self {
            product_id: product_id.into(),
            issue_age,
            term,
            face_amount,
            annual_premium,
            premium_term: None,
            is_decreasing: false,
            issue_year: None,
        }
    }

    /// Set the premium payment term
    pub fn with_premium_term(mut self, premium_term: u32) -> Self {
        self.premium_term = Some(premium_term);
        self
    }

    /// Make this a decreasing term product
    pub fn with_decreasing(mut self) -> Self {
        self.is_decreasing = true;
        self
    }
}

/// Whole life product specification
///
/// Represents a whole life insurance product with level face amount
/// and optional cash values.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WholeLifeProduct {
    /// Product identifier
    pub product_id: String,
    /// Issue age of the insured
    pub issue_age: u32,
    /// Face amount of insurance
    pub face_amount: f64,
    /// Annual premium
    pub annual_premium: f64,
    /// Premium payment years (e.g., 20 for 20-pay whole life)
    pub premium_years: u32,
    /// Cash value factors by policy year (optional, for surrender calculations)
    pub cash_value_factors: Option<Vec<f64>>,
    /// The policy's issue year, for a generational mortality table.
    pub issue_year: Option<u32>,
}

impl WholeLifeProduct {
    /// Create a new whole life product
    pub fn new(
        product_id: impl Into<String>,
        issue_age: u32,
        face_amount: f64,
        annual_premium: f64,
        premium_years: u32,
    ) -> Self {
        Self {
            product_id: product_id.into(),
            issue_age,
            face_amount,
            annual_premium,
            premium_years,
            cash_value_factors: None,
            issue_year: None,
        }
    }

    /// Add cash value factors for surrender benefit calculations
    pub fn with_cash_values(mut self, factors: Vec<f64>) -> Self {
        self.cash_value_factors = Some(factors);
        self
    }
}

// ============================================================================
// Projection Assumptions Context
// ============================================================================

/// Projection assumptions context containing all rate tables
///
/// This struct bundles all the assumptions needed for a projection,
/// including mortality, lapse, and interest rate assumptions.
#[derive(Debug, Clone)]
pub struct ProjectionAssumptions<'a> {
    /// Mortality assumption set (pre-computed with company adjustments)
    pub mortality: &'a MortalityAssumptionSet,
    /// Optional underwriting adjustments for this policy
    pub underwriting: Option<&'a UnderwritingAdjustments>,
    /// Lapse table (optional - not all projections need lapse)
    pub lapse: Option<&'a LapseTable>,
    /// Annual effective interest rate for discounting
    pub discount_rate: f64,
    /// Maximum projection years (overrides engine config if provided)
    pub max_years: Option<u32>,
}

impl<'a> ProjectionAssumptions<'a> {
    /// Create new assumptions with required fields
    pub fn new(mortality: &'a MortalityAssumptionSet, discount_rate: f64) -> Self {
        Self {
            mortality,
            underwriting: None,
            lapse: None,
            discount_rate,
            max_years: None,
        }
    }

    /// Add underwriting adjustments
    pub fn with_underwriting(mut self, underwriting: &'a UnderwritingAdjustments) -> Self {
        self.underwriting = Some(underwriting);
        self
    }

    /// Add lapse assumptions
    pub fn with_lapse(mut self, lapse: &'a LapseTable) -> Self {
        self.lapse = Some(lapse);
        self
    }

    /// Set maximum projection years
    pub fn with_max_years(mut self, years: u32) -> Self {
        self.max_years = Some(years);
        self
    }
}

// ============================================================================
// Discount Factor Cache
// ============================================================================

/// Pre-computed discount factors for efficient batch calculations
///
/// Pre-computing discount factors outside the projection loop enables
/// more efficient processing, especially for large batches.
#[derive(Debug, Clone)]
pub struct DiscountFactorCache {
    /// Annual discount factors v^t for t = 0, 1, 2, ..., max_years
    annual_factors: Vec<f64>,
    /// The discount rate used to compute these factors
    rate: f64,
}

impl DiscountFactorCache {
    /// Create a new cache for annual discounting
    ///
    /// Pre-computes v^t for t = 0, 1, 2, ..., max_years
    pub fn new_annual(rate: f64, max_years: u32) -> ActuarialResult<Self> {
        validate_interest_rate(rate)?;
        validate_projection_years(max_years)?;

        let mut factors = Vec::with_capacity((max_years + 1) as usize);
        for t in 0..=max_years {
            factors.push(present_value_factor(rate, t as f64).map_err(|e| {
                ActuarialError::FixedProduct(format!("Failed to compute discount factor: {}", e))
            })?);
        }

        Ok(Self {
            annual_factors: factors,
            rate,
        })
    }

    /// Get discount factor for year t
    #[inline]
    pub fn get_annual(&self, year: u32) -> Option<f64> {
        self.annual_factors.get(year as usize).copied()
    }

    /// Get the discount rate
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Get the maximum years this cache covers
    pub fn max_years(&self) -> u32 {
        (self.annual_factors.len() - 1) as u32
    }
}

// ============================================================================
/// Statistics from batch processing
#[derive(Debug, Clone, Default)]
pub struct BatchStats {
    /// Total products processed
    pub total: usize,
    /// Successful projections
    pub success_count: usize,
    /// Failed projections
    pub error_count: usize,
    /// Processing time in milliseconds
    pub elapsed_ms: u64,
}

// ============================================================================
// Cash Flow Period and Projection
// ============================================================================

/// Projected cash flow for a single period
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CashFlowPeriod {
    /// Period number (1-indexed policy year)
    pub period: u32,
    /// Beginning of period in-force probability
    pub bop_inforce: f64,
    /// Expected premium income
    pub premium: f64,
    /// Expected death benefit paid
    pub death_benefit: f64,
    /// Expected surrender benefit paid
    pub surrender_benefit: f64,
    /// Expected maturity benefit paid to survivors at the limiting age
    /// (zero on every earlier period and for products without one).
    #[serde(default)]
    pub maturity_benefit: f64,
    /// End of period in-force probability
    pub eop_inforce: f64,
    /// Present value of net cash flows for this period
    pub present_value: f64,
}

impl CashFlowPeriod {
    /// Create a new period with initial values
    pub fn new(period: u32, bop_inforce: f64) -> Self {
        Self {
            period,
            bop_inforce,
            ..Default::default()
        }
    }

    /// Calculate net cash flow (premiums - benefits, the maturity included)
    pub fn net_cash_flow(&self) -> f64 {
        self.premium - self.death_benefit - self.surrender_benefit - self.maturity_benefit
    }

    /// Check if this period has any in-force lives
    pub fn has_inforce(&self) -> bool {
        self.bop_inforce > 1e-10
    }
}

/// Complete projection results
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Projection {
    /// Product identifier
    pub product_id: String,
    /// Projection periods
    pub periods: Vec<CashFlowPeriod>,
    /// Total present value of benefits
    pub pv_benefits: f64,
    /// Total present value of premiums
    pub pv_premiums: f64,
    /// Net present value (PV premiums - PV benefits)
    pub npv: f64,
}

impl Projection {
    /// Create a new empty projection
    pub fn new(product_id: impl Into<String>) -> Self {
        Self {
            product_id: product_id.into(),
            ..Default::default()
        }
    }

    /// Add a period to the projection
    pub fn add_period(&mut self, period: CashFlowPeriod) {
        self.periods.push(period);
    }

    /// Get the number of periods in the projection
    pub fn num_periods(&self) -> usize {
        self.periods.len()
    }

    /// Get the final in-force probability
    pub fn final_inforce(&self) -> f64 {
        self.periods.last().map(|p| p.eop_inforce).unwrap_or(1.0)
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mortality::{MortalityTable, PrecomputedMortalityTable};

    /// Create a simple mortality table for testing
    fn create_test_mortality() -> MortalityAssumptionSet {
        // Create a simple table with 0.1% base mortality increasing by age
        let mut rates = Vec::new();
        for issue_age in 20..=85 {
            for policy_year in 1..=50 {
                let attained_age = issue_age + policy_year;
                // Gompertz-like: rate increases exponentially with age
                let base_rate = 0.001 * (1.05_f64).powi(attained_age - 30);
                rates.push(base_rate.min(1.0));
            }
        }
        let table = MortalityTable::new(rates, 20, 85, 50, 0);
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
        MortalityAssumptionSet::new(precomputed)
    }

    #[test]
    fn test_term_life_product_creation() {
        let product = TermLifeProduct::new("TERM_001", 35, 20, 1_000_000.0, 1500.0);
        assert_eq!(product.product_id, "TERM_001");
        assert_eq!(product.issue_age, 35);
        assert_eq!(product.term, 20);
        assert_eq!(product.face_amount, 1_000_000.0);
        assert!(!product.is_decreasing);
    }

    #[test]
    fn test_term_life_with_modifiers() {
        let product = TermLifeProduct::new("TERM_002", 40, 30, 500_000.0, 1000.0)
            .with_premium_term(20)
            .with_decreasing();

        assert_eq!(product.premium_term, Some(20));
        assert!(product.is_decreasing);
    }

    #[test]
    fn test_whole_life_product_creation() {
        let product = WholeLifeProduct::new("WL_001", 35, 250_000.0, 3000.0, 20);
        assert_eq!(product.product_id, "WL_001");
        assert_eq!(product.issue_age, 35);
        assert_eq!(product.premium_years, 20);
    }

    #[test]
    fn test_discount_factor_cache() {
        let cache = DiscountFactorCache::new_annual(0.05, 30).unwrap();

        // v^0 = 1.0
        assert!((cache.get_annual(0).unwrap() - 1.0).abs() < 1e-10);

        // v^1 = 1/1.05 ≈ 0.952381
        assert!((cache.get_annual(1).unwrap() - 0.952381).abs() < 1e-5);

        // v^10 ≈ 0.613913
        assert!((cache.get_annual(10).unwrap() - 0.613913).abs() < 1e-5);

        // Out of range returns None
        assert!(cache.get_annual(31).is_none());
    }

    #[test]
    fn test_projection_assumptions_builder() {
        let mortality = create_test_mortality();
        let assumptions = ProjectionAssumptions::new(&mortality, 0.05).with_max_years(30);

        assert_eq!(assumptions.discount_rate, 0.05);
        assert_eq!(assumptions.max_years, Some(30));
        assert!(assumptions.underwriting.is_none());
        assert!(assumptions.lapse.is_none());
    }

    #[test]
    fn test_term_life_projection_basic() {
        let product = TermLifeProduct::new("TEST", 35, 20, 100_000.0, 500.0);
        let mortality = create_test_mortality();
        let assumptions = ProjectionAssumptions::new(&mortality, 0.05);

        let projection = project_term_life(&product, &assumptions).unwrap();

        assert_eq!(projection.product_id, "TEST");
        assert_eq!(projection.num_periods(), 20);
        assert!(projection.pv_premiums > 0.0);
        assert!(projection.pv_benefits > 0.0);
    }

    #[test]
    fn test_projection_inforce_decreases() {
        let product = TermLifeProduct::new("TEST", 35, 10, 100_000.0, 500.0);
        let mortality = create_test_mortality();
        let assumptions = ProjectionAssumptions::new(&mortality, 0.05);

        let projection = project_term_life(&product, &assumptions).unwrap();

        // Verify in-force decreases each period
        for i in 1..projection.periods.len() {
            assert!(
                projection.periods[i].bop_inforce <= projection.periods[i - 1].bop_inforce,
                "In-force should decrease over time"
            );
        }

        // Verify continuity: eop[t] = bop[t+1]
        for i in 0..projection.periods.len() - 1 {
            assert!(
                (projection.periods[i].eop_inforce - projection.periods[i + 1].bop_inforce).abs()
                    < 1e-10,
                "eop_inforce[{}] should equal bop_inforce[{}]",
                i,
                i + 1
            );
        }
    }

    #[test]
    fn test_npv_calculation() {
        let product = TermLifeProduct::new("TEST", 35, 10, 100_000.0, 500.0);
        let mortality = create_test_mortality();
        let assumptions = ProjectionAssumptions::new(&mortality, 0.05);

        let projection = project_term_life(&product, &assumptions).unwrap();

        // NPV should equal PV(premiums) - PV(benefits)
        let npv_check = projection.pv_premiums - projection.pv_benefits;
        assert!(
            (projection.npv - npv_check).abs() < 1e-10,
            "NPV should equal PV(premiums) - PV(benefits)"
        );
    }

    #[test]
    fn test_whole_life_projection_basic() {
        let product = WholeLifeProduct::new("WL_TEST", 35, 100_000.0, 2000.0, 20);
        let mortality = create_test_mortality();
        let assumptions = ProjectionAssumptions::new(&mortality, 0.05).with_max_years(50);

        let projection = project_whole_life(&product, &assumptions).unwrap();

        assert_eq!(projection.product_id, "WL_TEST");
        assert_eq!(projection.num_periods(), 50);
        assert!(projection.pv_premiums > 0.0);
        assert!(projection.pv_benefits > 0.0);
    }

    #[test]
    fn test_whole_life_premium_stops() {
        let product = WholeLifeProduct::new("WL_20PAY", 35, 100_000.0, 2000.0, 20);
        let mortality = create_test_mortality();
        let assumptions = ProjectionAssumptions::new(&mortality, 0.05).with_max_years(30);

        let projection = project_whole_life(&product, &assumptions).unwrap();

        // Premium should be zero after year 20
        for period in &projection.periods[20..] {
            assert!(
                period.premium < 1e-10,
                "Premium should be zero after premium payment period"
            );
        }
    }

    #[test]
    fn test_decreasing_term_face_amount() {
        let product = TermLifeProduct::new("DEC_TERM", 35, 20, 100_000.0, 400.0).with_decreasing();
        let mortality = create_test_mortality();
        let assumptions = ProjectionAssumptions::new(&mortality, 0.05);

        let projection = project_term_life(&product, &assumptions).unwrap();

        // Death benefits should decrease (approximately) over time
        // accounting for mortality effects
        let early_db = projection.periods[0].death_benefit;
        let late_db = projection.periods[15].death_benefit;

        // The expected death benefit in later years should be lower
        // due to both decreasing face amount and reduced in-force
        assert!(early_db > late_db, "Death benefits should decrease");
    }

    #[test]
    fn test_projection_creation_and_methods() {
        let mut projection = Projection::new("TERM_001");
        assert_eq!(projection.product_id, "TERM_001");
        assert_eq!(projection.num_periods(), 0);
        assert_eq!(projection.final_inforce(), 1.0);

        projection.add_period(CashFlowPeriod {
            period: 1,
            bop_inforce: 1.0,
            premium: 1000.0,
            death_benefit: 50.0,
            surrender_benefit: 0.0,
            maturity_benefit: 0.0,
            eop_inforce: 0.99,
            present_value: 950.0,
        });

        assert_eq!(projection.num_periods(), 1);
        assert!((projection.final_inforce() - 0.99).abs() < 1e-10);
    }

    #[test]
    fn test_cash_flow_period_methods() {
        let period = CashFlowPeriod {
            period: 1,
            bop_inforce: 1.0,
            premium: 1000.0,
            death_benefit: 100.0,
            surrender_benefit: 50.0,
            maturity_benefit: 0.0,
            eop_inforce: 0.95,
            present_value: 850.0,
        };

        assert!((period.net_cash_flow() - 850.0).abs() < 1e-10);
        assert!(period.has_inforce());

        let empty_period = CashFlowPeriod {
            bop_inforce: 0.0,
            ..Default::default()
        };
        assert!(!empty_period.has_inforce());
    }
}
