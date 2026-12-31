//! Inner loop initialization hook for basis-specific economic context.
//!
//! The inner loop's `FlexibleAssumptions` contains a flat `discount_rate` and
//! `credited_rate_monthly`, set once at run start. Different valuation bases
//! need different economic context from the outer loop at each reserve
//! computation point:
//!
//! - **Statutory**: prescribed assumptions — doesn't need outer-loop economics
//! - **Fair value**: needs the current yield curve → term-structure discount factors
//! - **AG-43 (future)**: needs yield curve for scenario generation
//! - **Asset adequacy testing (future)**: needs current portfolio for reinvestment
//!
//! This module provides the hook infrastructure. The [`InnerLoopInitializer`]
//! trait lets each basis customize the discount rate and credited rate used
//! by the inner loop engine, informed by the full outer-loop context at the
//! point reserves are computed.

use chrono::NaiveDate;

use super::types::{AssetPortfolio, EconomicScenario, MonthlyEconomicData};

/// Rich outer-loop context available to inner loop initializers.
///
/// Everything the outer loop knows at the point where reserves are computed.
/// Each [`InnerLoopInitializer`] implementation picks what it needs.
pub struct InnerLoopInitContext<'ctx> {
    /// Current ALM month (0-based).
    pub alm_month: u32,
    /// Valuation date for this reserve computation.
    pub valuation_date: NaiveDate,
    /// Economic data for the current month.
    pub economic_data: &'ctx MonthlyEconomicData,
    /// Full economic scenario (for forward-looking initializers).
    pub economic_scenario: &'ctx EconomicScenario,
    /// Current asset portfolio state.
    pub asset_portfolio: &'ctx AssetPortfolio,
    /// History of credited rates from prior months.
    pub credited_rate_history: &'ctx [f64],
    /// History of earned rates from prior months.
    pub earned_rate_history: &'ctx [f64],
    /// Credited rate applied in the current month (annualized).
    pub current_credited_rate: f64,
    /// Basis name for this valuation (e.g., "statutory", "fair_value").
    pub basis_name: &'ctx str,
    /// Original discount rate from the valuation's `FlexibleAssumptions`.
    pub original_discount_rate: f64,
    /// Original credited rate (monthly) from the valuation's `FlexibleAssumptions`.
    pub original_credited_rate_monthly: f64,
}

/// Scalar overrides returned by an [`InnerLoopInitializer`].
///
/// `None` means keep the original value from `FlexibleAssumptions`.
/// `ScalarOverrides::NONE` is the zero-cost pass-through return.
///
/// Only scalar rate fields are overridable because `FlexibleAssumptions`'
/// non-scalar fields (mortality tables, lapse tables, COI tables) don't
/// change month-to-month — they're set at run start.
#[derive(Debug, Clone, Copy)]
pub struct ScalarOverrides {
    /// Override for `FlexibleAssumptions::discount_rate`. `None` = keep original.
    pub discount_rate: Option<f64>,
    /// Override for `FlexibleAssumptions::credited_rate_monthly`. `None` = keep original.
    pub credited_rate_monthly: Option<f64>,
}

impl ScalarOverrides {
    /// No overrides — pass through all original values.
    pub const NONE: Self = Self {
        discount_rate: None,
        credited_rate_monthly: None,
    };

    /// Returns `true` if no overrides are set.
    pub fn is_empty(&self) -> bool {
        self.discount_rate.is_none() && self.credited_rate_monthly.is_none()
    }
}

/// Trait for customizing inner loop assumptions based on outer-loop context.
///
/// Implementations receive the full outer-loop context and return scalar
/// overrides for the two rate fields in `FlexibleAssumptions`. This allows
/// different valuation bases (statutory, fair value, AG-43) to source their
/// economic assumptions differently.
///
/// `Send + Sync` is required for Rayon parallel reserve computation.
pub trait InnerLoopInitializer: Send + Sync {
    /// Compute scalar overrides for the inner loop assumptions.
    ///
    /// Called once per policy per valuation basis per reserve computation.
    /// Return `ScalarOverrides::NONE` for pass-through behavior.
    fn initialize(&self, ctx: &InnerLoopInitContext<'_>) -> ScalarOverrides;
}

/// Default pass-through initializer that returns no overrides.
///
/// Used when a basis doesn't need outer-loop economics (e.g., statutory
/// with prescribed assumptions).
#[derive(Debug, Clone, Copy, Default)]
pub struct PassThroughInitializer;

impl InnerLoopInitializer for PassThroughInitializer {
    #[inline]
    fn initialize(&self, _ctx: &InnerLoopInitContext<'_>) -> ScalarOverrides {
        ScalarOverrides::NONE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alm::types::{AssetPortfolio, EconomicScenario, MonthlyEconomicData};

    fn test_context<'a>(
        econ: &'a MonthlyEconomicData,
        scenario: &'a EconomicScenario,
        portfolio: &'a AssetPortfolio,
    ) -> InnerLoopInitContext<'a> {
        InnerLoopInitContext {
            alm_month: 5,
            valuation_date: chrono::NaiveDate::from_ymd_opt(2025, 6, 1).unwrap(),
            economic_data: econ,
            economic_scenario: scenario,
            asset_portfolio: portfolio,
            credited_rate_history: &[0.04, 0.041, 0.039, 0.042, 0.04],
            earned_rate_history: &[0.05, 0.048, 0.051, 0.049, 0.05],
            current_credited_rate: 0.04,
            basis_name: "statutory",
            original_discount_rate: 0.04,
            original_credited_rate_monthly: 0.003274,
        }
    }

    #[test]
    fn scalar_overrides_none_is_empty() {
        assert!(ScalarOverrides::NONE.is_empty());
    }

    #[test]
    fn scalar_overrides_with_discount_rate_is_not_empty() {
        let overrides = ScalarOverrides {
            discount_rate: Some(0.05),
            credited_rate_monthly: None,
        };
        assert!(!overrides.is_empty());
    }

    #[test]
    fn scalar_overrides_with_credited_rate_is_not_empty() {
        let overrides = ScalarOverrides {
            discount_rate: None,
            credited_rate_monthly: Some(0.003),
        };
        assert!(!overrides.is_empty());
    }

    #[test]
    fn scalar_overrides_with_both_is_not_empty() {
        let overrides = ScalarOverrides {
            discount_rate: Some(0.05),
            credited_rate_monthly: Some(0.003),
        };
        assert!(!overrides.is_empty());
    }

    #[test]
    fn pass_through_returns_none() {
        let init = PassThroughInitializer;
        let econ = MonthlyEconomicData {
            month: 5,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        };
        let scenario = EconomicScenario {
            months: vec![econ.clone()],
        };
        let portfolio = AssetPortfolio::new(1_000_000.0);
        let ctx = test_context(&econ, &scenario, &portfolio);
        let result = init.initialize(&ctx);
        assert!(result.is_empty());
        assert!(result.discount_rate.is_none());
        assert!(result.credited_rate_monthly.is_none());
    }

    #[test]
    fn custom_initializer_reads_risk_free_rate() {
        struct RiskFreeInitializer;
        impl InnerLoopInitializer for RiskFreeInitializer {
            fn initialize(&self, ctx: &InnerLoopInitContext<'_>) -> ScalarOverrides {
                ScalarOverrides {
                    discount_rate: Some(ctx.economic_data.risk_free_rate),
                    credited_rate_monthly: None,
                }
            }
        }

        let init = RiskFreeInitializer;
        let econ = MonthlyEconomicData {
            month: 5,
            risk_free_rate: 0.035,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        };
        let scenario = EconomicScenario {
            months: vec![econ.clone()],
        };
        let portfolio = AssetPortfolio::new(1_000_000.0);
        let ctx = test_context(&econ, &scenario, &portfolio);
        let result = init.initialize(&ctx);

        assert!(!result.is_empty());
        assert_eq!(result.discount_rate, Some(0.035));
        assert!(result.credited_rate_monthly.is_none());
    }
}
