//! Asset portfolio scaling to match liability starting points.
//!
//! In actuarial projections, the starting asset level is determined by
//! the purpose of the analysis:
//!
//! - **Asset adequacy testing (AAT)**: assets = statutory reserves at time zero.
//!   Proves existing assets cover the reserve obligation.
//! - **Cash flow testing**: assets = PV of best-estimate liability cash flows.
//!   Tests whether projected asset cash flows meet projected liability needs.
//! - **Entity model**: assets = reserves + required surplus + free surplus.
//!   Full balance sheet representation.
//! - **Explicit amount**: assets = specific dollar amount from the investment
//!   department's asset segmentation for this block.
//!
//! The portfolio is scaled proportionally — all holdings maintain their
//! relative weights, only the total market value changes.

use serde::{Deserialize, Serialize};

use super::types::AssetPortfolio;

/// How to determine the starting asset level for a projection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub enum AssetScalingMethod {
    /// Assets = statutory reserves at time zero.
    /// The reserve amount must be provided (from a prior reserve calculation
    /// or the first inner-loop pass).
    StatutoryReserve,

    /// Assets = PV of best-estimate liability cash flows.
    /// The PV must be provided (from a prior deterministic run).
    PvBestEstimate,

    /// Assets = reserves + required surplus + free surplus.
    /// Full entity model balance sheet.
    EntityModel {
        /// Required surplus as a fraction of reserves (e.g., 0.05 = 5%).
        required_surplus_pct: f64,
        /// Free surplus as a dollar amount.
        free_surplus: f64,
    },

    /// Assets = explicit dollar amount (from asset segmentation).
    ExplicitAmount(f64),

    /// Assets = factor × account value (simple, for testing only).
    FactorOfAccountValue(f64),

    /// No scaling — use the portfolio as-is.
    #[default]
    NoScaling,
}

/// Input for computing the target asset level.
#[derive(Debug, Clone)]
pub struct ScalingInput {
    /// Total statutory reserve (if available from inner-loop or prior run).
    pub statutory_reserve: Option<f64>,
    /// PV of best-estimate liability cash flows (if available).
    pub pv_best_estimate: Option<f64>,
    /// Total account value across all in-force policies.
    pub total_account_value: f64,
}

/// Result of the scaling computation.
#[derive(Debug, Clone)]
pub struct ScalingResult {
    /// Target asset market value.
    pub target_assets: f64,
    /// Scale factor applied to the portfolio (target / original MV).
    pub scale_factor: f64,
    /// Description of how the target was determined.
    pub description: String,
}

/// Compute the target asset level and scale factor.
pub fn compute_scaling(
    method: &AssetScalingMethod,
    input: &ScalingInput,
    portfolio_mv: f64,
) -> Result<ScalingResult, String> {
    let target = match method {
        AssetScalingMethod::StatutoryReserve => {
            let reserve = input
                .statutory_reserve
                .ok_or("StatutoryReserve scaling requires statutory_reserve in ScalingInput")?;
            if reserve <= 0.0 {
                return Err("Statutory reserve must be positive for scaling".into());
            }
            ScalingResult {
                target_assets: reserve,
                scale_factor: reserve / portfolio_mv.max(1.0),
                description: format!("Statutory reserve: ${:.0}", reserve),
            }
        }

        AssetScalingMethod::PvBestEstimate => {
            let pv = input
                .pv_best_estimate
                .ok_or("PvBestEstimate scaling requires pv_best_estimate in ScalingInput")?;
            if pv <= 0.0 {
                return Err("PV best estimate must be positive for scaling".into());
            }
            ScalingResult {
                target_assets: pv,
                scale_factor: pv / portfolio_mv.max(1.0),
                description: format!("PV best-estimate liabilities: ${:.0}", pv),
            }
        }

        AssetScalingMethod::EntityModel {
            required_surplus_pct,
            free_surplus,
        } => {
            let reserve = input
                .statutory_reserve
                .ok_or("EntityModel scaling requires statutory_reserve in ScalingInput")?;
            let required_surplus = reserve * required_surplus_pct;
            let total = reserve + required_surplus + free_surplus;
            ScalingResult {
                target_assets: total,
                scale_factor: total / portfolio_mv.max(1.0),
                description: format!(
                    "Entity model: ${:.0} reserve + ${:.0} req surplus ({:.1}%) + ${:.0} free surplus = ${:.0}",
                    reserve,
                    required_surplus,
                    required_surplus_pct * 100.0,
                    free_surplus,
                    total
                ),
            }
        }

        AssetScalingMethod::ExplicitAmount(amount) => ScalingResult {
            target_assets: *amount,
            scale_factor: amount / portfolio_mv.max(1.0),
            description: format!("Explicit amount: ${:.0}", amount),
        },

        AssetScalingMethod::FactorOfAccountValue(factor) => {
            let target = input.total_account_value * factor;
            ScalingResult {
                target_assets: target,
                scale_factor: target / portfolio_mv.max(1.0),
                description: format!(
                    "{:.0}% of AV (${:.0} × {:.2})",
                    factor * 100.0,
                    input.total_account_value,
                    factor
                ),
            }
        }

        AssetScalingMethod::NoScaling => ScalingResult {
            target_assets: portfolio_mv,
            scale_factor: 1.0,
            description: "No scaling (portfolio as-is)".into(),
        },
    };

    Ok(target)
}

/// Apply a scale factor to a portfolio, returning a new scaled portfolio.
/// All holdings maintain their relative weights.
pub fn scale_portfolio(portfolio: &AssetPortfolio, scale_factor: f64) -> AssetPortfolio {
    if (scale_factor - 1.0).abs() < 1e-10 {
        return portfolio.clone();
    }

    let mut scaled = AssetPortfolio::new(portfolio.cash * scale_factor);

    scaled.bonds = portfolio
        .bonds
        .iter()
        .map(|b| {
            let mut s = b.clone();
            s.par_value *= scale_factor;
            s
        })
        .collect();

    scaled.mbs = portfolio
        .mbs
        .iter()
        .map(|m| {
            let mut s = m.clone();
            s.original_balance *= scale_factor;
            s.current_balance *= scale_factor;
            s
        })
        .collect();

    // Swaps: scale notional
    scaled.swaps = portfolio
        .swaps
        .iter()
        .map(|s| {
            let mut sw = s.clone();
            sw.notional *= scale_factor;
            sw
        })
        .collect();

    scaled.book_value = portfolio.book_value * scale_factor;
    scaled.market_value = portfolio.market_value * scale_factor;
    scaled.policy_loans = portfolio.policy_loans * scale_factor;
    scaled.liability_account_value = portfolio.liability_account_value * scale_factor;

    scaled
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_input() -> ScalingInput {
        ScalingInput {
            statutory_reserve: Some(50_000_000.0),
            pv_best_estimate: Some(48_000_000.0),
            total_account_value: 45_000_000.0,
        }
    }

    #[test]
    fn test_statutory_reserve_scaling() {
        let result = compute_scaling(
            &AssetScalingMethod::StatutoryReserve,
            &sample_input(),
            100_000_000.0,
        )
        .unwrap();

        assert!((result.target_assets - 50_000_000.0).abs() < 1.0);
        assert!((result.scale_factor - 0.5).abs() < 1e-6);
    }

    #[test]
    fn test_pv_best_estimate_scaling() {
        let result = compute_scaling(
            &AssetScalingMethod::PvBestEstimate,
            &sample_input(),
            100_000_000.0,
        )
        .unwrap();

        assert!((result.target_assets - 48_000_000.0).abs() < 1.0);
    }

    #[test]
    fn test_entity_model_scaling() {
        let result = compute_scaling(
            &AssetScalingMethod::EntityModel {
                required_surplus_pct: 0.05,
                free_surplus: 2_000_000.0,
            },
            &sample_input(),
            100_000_000.0,
        )
        .unwrap();

        // 50M reserve + 2.5M required surplus (5%) + 2M free = 54.5M
        assert!((result.target_assets - 54_500_000.0).abs() < 1.0);
    }

    #[test]
    fn test_explicit_amount() {
        let result = compute_scaling(
            &AssetScalingMethod::ExplicitAmount(75_000_000.0),
            &sample_input(),
            100_000_000.0,
        )
        .unwrap();

        assert!((result.target_assets - 75_000_000.0).abs() < 1.0);
        assert!((result.scale_factor - 0.75).abs() < 1e-6);
    }

    #[test]
    fn test_factor_of_av() {
        let result = compute_scaling(
            &AssetScalingMethod::FactorOfAccountValue(1.05),
            &sample_input(),
            100_000_000.0,
        )
        .unwrap();

        // 45M × 1.05 = 47.25M
        assert!((result.target_assets - 47_250_000.0).abs() < 1.0);
    }

    #[test]
    fn test_no_scaling() {
        let result = compute_scaling(
            &AssetScalingMethod::NoScaling,
            &sample_input(),
            100_000_000.0,
        )
        .unwrap();

        assert!((result.scale_factor - 1.0).abs() < 1e-10);
    }

    #[test]
    fn test_scale_portfolio() {
        let mut portfolio = AssetPortfolio::new(10_000.0);
        portfolio.book_value = 100_000.0;
        portfolio.market_value = 105_000.0;

        let scaled = scale_portfolio(&portfolio, 2.0);
        assert!((scaled.cash - 20_000.0).abs() < 1e-6);
        assert!((scaled.book_value - 200_000.0).abs() < 1e-6);
        assert!((scaled.market_value - 210_000.0).abs() < 1e-6);
    }

    #[test]
    fn test_missing_reserve_errors() {
        let input = ScalingInput {
            statutory_reserve: None,
            pv_best_estimate: None,
            total_account_value: 100.0,
        };
        assert!(compute_scaling(&AssetScalingMethod::StatutoryReserve, &input, 100.0).is_err());
        assert!(compute_scaling(&AssetScalingMethod::PvBestEstimate, &input, 100.0).is_err());
    }
}
