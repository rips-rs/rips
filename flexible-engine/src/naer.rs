//! **Phase 10** — Net Asset Earned Rate (NAER) primitive.
//!
//! VM-20 §7 prescribes the discount rate used in `PV(future cash flows)`
//! as the carrier's portfolio's *Net Asset Earned Rate*: gross portfolio
//! yield minus default charges minus expenses, with a reinvestment
//! strategy that ties the path forward to economic scenarios. Every
//! VM-20 deterministic and stochastic reserve uses NAER.
//!
//! ## Phase 10 scope
//!
//! Ships a configurable but well-bounded NAER shape:
//!
//! - `NaerConfig { gross_yield, default_charge, expense_charge,
//!   reinvestment_strategy }` — the recipe-side config a `CashFlowMethod`
//!   recipe carries (eventually; Phase 10 ships the primitive, the
//!   recipe-level wiring lands in Phase 11+ when DR ships).
//! - `ReinvestmentStrategy::{Constant { rate }, PortfolioRollover {
//!   spread_over_treasury }}` — two production-grade strategies. Constant
//!   is the simplest stress-test shape; PortfolioRollover ties NAER to
//!   the bound scenario's treasury path plus a spread.
//! - `compute_naer(config, scenario, month)` — returns the per-month
//!   NAER accounting for the bound scenario's interest path.
//!
//! Production-grade VM-20 NAER (full reinvestment modeling per VM-20
//! Appendix 1, defaults from the Moody's table per VM-20 §9, asset-class
//! breakdown for portfolio-method companies) is its own multi-week
//! project. Phase 10 ships the *shape* + production-grade math for the
//! two most common strategies; future phases extend without changing the
//! recipe-side schema.

use actuarial_math::error::{ActuarialError, ActuarialResult};
use actuarial_math::scenario::GeneratedScenario;
use serde::{Deserialize, Serialize};

/// One weighted point on the reinvestment ladder for
/// [`ReinvestmentStrategy::MultiTenorRollover`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenorWeight {
    /// Tenor (months) on the scenario yield curve, e.g. `84` (7Y) or `240` (20Y).
    pub tenor_months: u32,
    /// Portfolio reinvestment share allocated to this tenor (`>= 0`, sums to `1.0`).
    pub weight: f64,
    /// Additive credit spread over the interpolated tenor yield, in basis points.
    pub spread_bps: f64,
}

/// NAER configuration carried by recipes that use `CashFlowMethod`
/// valuation premium with `discount_at_naer = true`. The primitive's
/// shape is a recipe-side config struct; the recipe-level slot or
/// inline field that carries it is Phase 11+ work (when DR ships).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaerConfig {
    /// Gross portfolio yield (annual, decimal). Typical range 0.04–0.06
    /// for life-insurance asset portfolios. Used as the floor / starting
    /// point before deductions.
    pub gross_yield: f64,
    /// Default charge (annual decimal subtracted from gross_yield) per
    /// VM-20 §9. Typical 0.0010–0.0050 for investment-grade
    /// portfolios. Phase 10 takes a flat number; future phases will
    /// derive this from the Moody's default table by asset class +
    /// rating.
    pub default_charge: f64,
    /// Expense charge (annual decimal subtracted from gross_yield) per
    /// VM-20 §7. Typically 0.0010–0.0050 covering investment management
    /// and operational expenses tied to the asset portfolio.
    pub expense_charge: f64,
    /// Reinvestment strategy. Drives how NAER evolves through the
    /// projection horizon as old assets mature and new ones are bought.
    pub reinvestment_strategy: ReinvestmentStrategy,
}

/// How the portfolio's earned rate evolves as assets mature and new
/// money is invested.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReinvestmentStrategy {
    /// Hold the gross_yield constant for the entire horizon. The
    /// simplest shape — appropriate for stress testing and short-horizon
    /// reserves where the assumption "the portfolio doesn't change"
    /// is reasonable. NAER = gross_yield − default_charge − expense_charge
    /// is constant for all months.
    Constant,
    /// New money is invested at the bound scenario's treasury rate plus
    /// a spread. NAER blends the gross_yield (existing portfolio) with
    /// the new-money rate (scenario-driven) over the projection horizon.
    /// Phase 10 ships a simple linear-blend implementation: weight the
    /// gross_yield by `existing_share(month)` and the new-money rate by
    /// `1 - existing_share(month)`, where `existing_share(month) =
    /// max(0, 1 − month/360)` (linear runoff over 30 years). VM-20
    /// production reinvestment is more nuanced (asset-class-specific
    /// runoff schedules, callable bond convexity, etc.); the linear
    /// runoff is a defensible Phase 10 shape that gets the directional
    /// behavior right.
    PortfolioRollover {
        /// Spread over the bound scenario's treasury rate, in decimal.
        /// 0.015 means new money earns treasury + 150bp.
        spread_over_treasury: f64,
    },
    /// Tenor-matched rollover (earned-rate feature enhancement). New money
    /// earns the bound scenario's **yield-curve point at `tenor_months`**
    /// (interpolated, flat-extrapolated) plus a flat `spread_bps`, blended
    /// with `gross_yield` over a **configurable** `horizon_months` linear
    /// runoff (vs `PortfolioRollover`'s short-rate + hardcoded 360-month
    /// runoff). The `rating` that motivated `spread_bps` is recorded on the
    /// bundle-side `EarnedRateSpec` for audit; per-tenor graded credit
    /// spreads and an exponential runoff shape are deliberately deferred.
    TenorMatchedRollover {
        /// Tenor (months) of the new-money proxy point on the yield curve,
        /// e.g. 120 for the 10-year rate.
        tenor_months: u32,
        /// Flat additive spread over the tenor yield, in basis points.
        spread_bps: f64,
        /// Linear runoff horizon (months) over which the portfolio grades
        /// from `gross_yield` to the new-money rate. Must be > 0.
        horizon_months: u32,
    },
    /// Curve-wide multi-tenor rollover (VM-20 §7.E.1.a). New money is invested
    /// across a weighted ladder of tenors (`sum_k w_k * (yield(tenor_k) + spread_bps_k / 1e4)`),
    /// blended linearly with `gross_yield` over `horizon_months`. Captures
    /// belly and long-end curve movements (e.g. 50% 7Y + 50% 20Y) that a
    /// short-rate `PortfolioRollover` misses.
    MultiTenorRollover {
        /// Non-empty tenor weights (`>= 0`, summing to `1.0` within `1e-6`).
        weights: Vec<TenorWeight>,
        /// Linear runoff horizon (months) over which the portfolio grades
        /// from `gross_yield` to the weighted new-money rate. Must be > 0.
        horizon_months: u32,
    },
}

impl NaerConfig {
    /// Validate numerical and structural invariants on [`NaerConfig`] (REQ-040).
    pub fn validate(&self) -> ActuarialResult<()> {
        if !self.gross_yield.is_finite() {
            return Err(ActuarialError::Validation(
                "NaerConfig: gross_yield must be finite".into(),
            ));
        }
        if !self.default_charge.is_finite() {
            return Err(ActuarialError::Validation(
                "NaerConfig: default_charge must be finite".into(),
            ));
        }
        if !self.expense_charge.is_finite() {
            return Err(ActuarialError::Validation(
                "NaerConfig: expense_charge must be finite".into(),
            ));
        }
        match &self.reinvestment_strategy {
            ReinvestmentStrategy::Constant => Ok(()),
            ReinvestmentStrategy::PortfolioRollover {
                spread_over_treasury,
            } => {
                if !spread_over_treasury.is_finite() {
                    return Err(ActuarialError::Validation(
                        "NaerConfig: PortfolioRollover.spread_over_treasury must be finite".into(),
                    ));
                }
                Ok(())
            }
            ReinvestmentStrategy::TenorMatchedRollover {
                tenor_months,
                spread_bps,
                horizon_months,
            } => {
                if *horizon_months == 0 {
                    return Err(ActuarialError::Validation(
                        "NaerConfig: TenorMatchedRollover.horizon_months must be > 0".into(),
                    ));
                }
                if *tenor_months == 0 {
                    return Err(ActuarialError::Validation(
                        "NaerConfig: TenorMatchedRollover.tenor_months must be > 0".into(),
                    ));
                }
                if !spread_bps.is_finite() {
                    return Err(ActuarialError::Validation(
                        "NaerConfig: TenorMatchedRollover.spread_bps must be finite".into(),
                    ));
                }
                Ok(())
            }
            ReinvestmentStrategy::MultiTenorRollover {
                weights,
                horizon_months,
            } => {
                if *horizon_months == 0 {
                    return Err(ActuarialError::Validation(
                        "NaerConfig: MultiTenorRollover.horizon_months must be > 0".into(),
                    ));
                }
                if weights.is_empty() {
                    return Err(ActuarialError::Validation(
                        "NaerConfig: MultiTenorRollover.weights must be non-empty".into(),
                    ));
                }
                let mut sum = 0.0_f64;
                for (i, tw) in weights.iter().enumerate() {
                    if tw.tenor_months == 0 {
                        return Err(ActuarialError::Validation(format!(
                            "NaerConfig: MultiTenorRollover.weights[{i}].tenor_months must be > 0"
                        )));
                    }
                    if !tw.weight.is_finite() || tw.weight < 0.0 {
                        return Err(ActuarialError::Validation(format!(
                            "NaerConfig: MultiTenorRollover.weights[{i}].weight must be finite and >= 0.0"
                        )));
                    }
                    if !tw.spread_bps.is_finite() {
                        return Err(ActuarialError::Validation(format!(
                            "NaerConfig: MultiTenorRollover.weights[{i}].spread_bps must be finite"
                        )));
                    }
                    sum += tw.weight;
                }
                if (sum - 1.0).abs() > 1e-6 {
                    return Err(ActuarialError::Validation(format!(
                        "NaerConfig: MultiTenorRollover.weights must sum to 1.0 within 1e-6 (got {sum})"
                    )));
                }
                Ok(())
            }
        }
    }
}

/// Linear-runoff NAER blend for projected month `t` (annual decimal):
/// `(1 − w)·gross + w·new_money − default − expense`, where the existing
/// share `(1 − w) = max(0, 1 − t/horizon)`. Shared by `compute_naer`'s
/// `TenorMatchedRollover` branch and the inner-loop reserve series builder
/// (which sources `new_money_annual` from the run's forward economic
/// scenario). Charges default to 0 in practice → gross crediting; positive
/// charges give a conservative net-of-charges rate.
pub fn naer_blend_annual(
    gross_yield: f64,
    new_money_annual: f64,
    t: u32,
    horizon_months: u32,
    default_charge: f64,
    expense_charge: f64,
) -> f64 {
    let denom = horizon_months.max(1) as f64;
    let existing_share = (1.0_f64 - (t as f64) / denom).max(0.0);
    existing_share * gross_yield + (1.0 - existing_share) * new_money_annual
        - default_charge
        - expense_charge
}

/// Linearly interpolate a `(tenor_months, rate)` yield curve at `tenor`,
/// with flat extrapolation beyond the endpoints (mirrors `SpotCurve`'s
/// flat-extrapolation convention). Returns `None` for an empty curve.
#[inline]
pub fn interpolate_yield(curve: &[(u32, f64)], tenor: u32) -> Option<f64> {
    actuarial_math::interest::interpolate_linear_months(curve, tenor as f64)
}

/// Compute the NAER at the given projection month under the supplied
/// config and bound scenario.
///
/// `month` is 0-indexed within the projection horizon. The function
/// reads the scenario's `risk_free_rate` at that month for the
/// `PortfolioRollover` strategy (which needs the new-money rate); the
/// `Constant` strategy ignores the scenario.
///
/// Returns the NAER as an annual decimal (e.g. 0.0445 = 4.45%).
///
/// ## Edge cases
///
/// - `month >= scenario.months.len()` for `PortfolioRollover` clamps to
///   the last month's risk_free_rate (defensive — production VM-20
///   would never project past the scenario horizon, but the primitive
///   handles it gracefully).
/// - Negative NAER is allowed (some stress scenarios with high defaults
///   + low yields produce it); the primitive does not floor.
pub fn compute_naer(config: &NaerConfig, scenario: &GeneratedScenario, month: u32) -> f64 {
    match config.reinvestment_strategy {
        ReinvestmentStrategy::Constant => {
            config.gross_yield - config.default_charge - config.expense_charge
        }
        ReinvestmentStrategy::PortfolioRollover {
            spread_over_treasury,
        } => {
            // Lookup the scenario's risk_free_rate at the requested month.
            let new_money_rate = scenario
                .months
                .get(month as usize)
                .or_else(|| scenario.months.last())
                .map(|m| m.risk_free_rate + spread_over_treasury)
                .unwrap_or(config.gross_yield);

            // Linear runoff: existing_share = max(0, 1 - month/360).
            // NAER = existing_share × gross_yield + (1 - existing_share) × new_money_rate
            //        − default_charge − expense_charge
            let existing_share = (1.0_f64 - (month as f64) / 360.0).max(0.0);
            let blended_yield =
                existing_share * config.gross_yield + (1.0 - existing_share) * new_money_rate;
            blended_yield - config.default_charge - config.expense_charge
        }
        ReinvestmentStrategy::TenorMatchedRollover {
            tenor_months,
            spread_bps,
            horizon_months,
        } => {
            // New money earns the scenario yield-curve point at `tenor_months`
            // (+ spread). Fall back to the short rate if the curve is empty,
            // then to gross_yield if there is no scenario month at all.
            let new_money_rate = scenario
                .months
                .get(month as usize)
                .or_else(|| scenario.months.last())
                .map(|m| {
                    let base =
                        interpolate_yield(&m.yield_curve, tenor_months).unwrap_or(m.risk_free_rate);
                    base + spread_bps / 10_000.0
                })
                .unwrap_or(config.gross_yield);

            // Shared linear-runoff blend (also used by the inner-loop series).
            naer_blend_annual(
                config.gross_yield,
                new_money_rate,
                month,
                horizon_months,
                config.default_charge,
                config.expense_charge,
            )
        }
        ReinvestmentStrategy::MultiTenorRollover {
            ref weights,
            horizon_months,
        } => {
            let new_money_rate = scenario
                .months
                .get(month as usize)
                .or_else(|| scenario.months.last())
                .map(|m| {
                    weights
                        .iter()
                        .map(|tw| {
                            let base = interpolate_yield(&m.yield_curve, tw.tenor_months)
                                .unwrap_or(m.risk_free_rate);
                            tw.weight * (base + tw.spread_bps / 10_000.0)
                        })
                        .sum::<f64>()
                })
                .unwrap_or(config.gross_yield);

            naer_blend_annual(
                config.gross_yield,
                new_money_rate,
                month,
                horizon_months,
                config.default_charge,
                config.expense_charge,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};

    fn flat_scenario(rate: f64, n: u32) -> GeneratedScenario {
        GeneratedScenario {
            scenario_index: 0,
            months: (0..n)
                .map(|m| GeneratedMonth {
                    month: m,
                    risk_free_rate: rate,
                    credit_spread: 0.0,
                    yield_curve: vec![],
                    equity_return: None,
                    asset_class_returns: None,
                    factor_values: [0.0; 3],
                    derived: Vec::new(),
                })
                .collect(),
        }
    }

    fn varying_scenario(rates: Vec<f64>) -> GeneratedScenario {
        GeneratedScenario {
            scenario_index: 0,
            months: rates
                .into_iter()
                .enumerate()
                .map(|(m, r)| GeneratedMonth {
                    month: m as u32,
                    risk_free_rate: r,
                    credit_spread: 0.0,
                    yield_curve: vec![],
                    equity_return: None,
                    asset_class_returns: None,
                    factor_values: [0.0; 3],
                    derived: Vec::new(),
                })
                .collect(),
        }
    }

    // ── Constant strategy ─────────────────────────────────────────────

    #[test]
    fn naer_constant_strategy_returns_gross_minus_charges() {
        let cfg = NaerConfig {
            gross_yield: 0.05,
            default_charge: 0.001,
            expense_charge: 0.002,
            reinvestment_strategy: ReinvestmentStrategy::Constant,
        };
        let s = flat_scenario(0.04, 100);
        // gross 5% − default 10bp − expense 20bp = 4.7%
        assert!((compute_naer(&cfg, &s, 0) - 0.047).abs() < 1e-12);
        assert!((compute_naer(&cfg, &s, 50) - 0.047).abs() < 1e-12);
    }

    #[test]
    fn naer_constant_zero_charges_returns_gross() {
        let cfg = NaerConfig {
            gross_yield: 0.05,
            default_charge: 0.0,
            expense_charge: 0.0,
            reinvestment_strategy: ReinvestmentStrategy::Constant,
        };
        let s = flat_scenario(0.04, 12);
        assert_eq!(compute_naer(&cfg, &s, 0), 0.05);
    }

    #[test]
    fn naer_constant_ignores_scenario_rate() {
        let cfg = NaerConfig {
            gross_yield: 0.05,
            default_charge: 0.0,
            expense_charge: 0.0,
            reinvestment_strategy: ReinvestmentStrategy::Constant,
        };
        let s = flat_scenario(0.10, 12); // 10% scenario rate, ignored
        assert_eq!(compute_naer(&cfg, &s, 0), 0.05);
    }

    // ── PortfolioRollover strategy ────────────────────────────────────

    #[test]
    fn naer_rollover_at_month_0_is_pure_existing_yield() {
        // existing_share = 1.0 at month 0 → blended yield = gross_yield.
        let cfg = NaerConfig {
            gross_yield: 0.05,
            default_charge: 0.001,
            expense_charge: 0.001,
            reinvestment_strategy: ReinvestmentStrategy::PortfolioRollover {
                spread_over_treasury: 0.015,
            },
        };
        let s = flat_scenario(0.03, 12);
        // blended = 1.0 × 0.05 + 0.0 × (0.03 + 0.015) = 0.05
        // NAER = 0.05 − 0.001 − 0.001 = 0.048
        assert!((compute_naer(&cfg, &s, 0) - 0.048).abs() < 1e-12);
    }

    #[test]
    fn naer_rollover_at_month_360_is_pure_new_money() {
        // existing_share = 0 at month 360 → blended yield = new_money_rate.
        let cfg = NaerConfig {
            gross_yield: 0.05,
            default_charge: 0.0,
            expense_charge: 0.0,
            reinvestment_strategy: ReinvestmentStrategy::PortfolioRollover {
                spread_over_treasury: 0.015,
            },
        };
        let s = flat_scenario(0.03, 400);
        // blended = 0.0 × 0.05 + 1.0 × (0.03 + 0.015) = 0.045
        assert!((compute_naer(&cfg, &s, 360) - 0.045).abs() < 1e-12);
    }

    #[test]
    fn naer_rollover_blends_linearly_at_mid_horizon() {
        // existing_share = 1 - 180/360 = 0.5 at month 180.
        let cfg = NaerConfig {
            gross_yield: 0.05,
            default_charge: 0.0,
            expense_charge: 0.0,
            reinvestment_strategy: ReinvestmentStrategy::PortfolioRollover {
                spread_over_treasury: 0.015,
            },
        };
        let s = flat_scenario(0.03, 200);
        // blended = 0.5 × 0.05 + 0.5 × 0.045 = 0.0475
        assert!((compute_naer(&cfg, &s, 180) - 0.0475).abs() < 1e-12);
    }

    #[test]
    fn naer_rollover_tracks_scenario_treasury_path() {
        // Different treasury rates per month → NAER changes accordingly
        // through the new-money component.
        let cfg = NaerConfig {
            gross_yield: 0.05,
            default_charge: 0.0,
            expense_charge: 0.0,
            reinvestment_strategy: ReinvestmentStrategy::PortfolioRollover {
                spread_over_treasury: 0.015,
            },
        };
        // Treasury rates: month 0 = 3%, month 100 = 5%, month 200 = 7%.
        let mut rates = vec![0.03; 360];
        rates[100] = 0.05;
        rates[200] = 0.07;
        let s = varying_scenario(rates);

        // Month 100: existing_share = 1 - 100/360 ≈ 0.7222.
        // new_money = 0.05 + 0.015 = 0.065.
        // blended = 0.7222 × 0.05 + 0.2778 × 0.065 = 0.03611 + 0.01806 = 0.05417
        let m100 = compute_naer(&cfg, &s, 100);
        assert!((m100 - 0.054166666666).abs() < 1e-9);

        // Month 200: existing_share = 1 - 200/360 ≈ 0.4444.
        // new_money = 0.07 + 0.015 = 0.085.
        // blended = 0.4444 × 0.05 + 0.5556 × 0.085 = 0.0222 + 0.0472 = 0.0694
        let m200 = compute_naer(&cfg, &s, 200);
        assert!((m200 - 0.0694444444).abs() < 1e-9);
    }

    #[test]
    fn naer_rollover_clamps_to_last_scenario_month_past_horizon() {
        // Scenario only has 100 months but we ask for month 200 →
        // primitives use the last scenario month's rate (defensive).
        let cfg = NaerConfig {
            gross_yield: 0.05,
            default_charge: 0.0,
            expense_charge: 0.0,
            reinvestment_strategy: ReinvestmentStrategy::PortfolioRollover {
                spread_over_treasury: 0.015,
            },
        };
        let mut rates = vec![0.03; 100];
        rates[99] = 0.06; // last month is 6%
        let s = varying_scenario(rates);

        // At month 200, scenario lookup falls back to last (0.06).
        // existing_share = max(0, 1 - 200/360) = 0.4444.
        // new_money = 0.06 + 0.015 = 0.075.
        // blended = 0.4444 × 0.05 + 0.5556 × 0.075 = 0.0222 + 0.0417 = 0.0639
        let m200 = compute_naer(&cfg, &s, 200);
        assert!((m200 - 0.063888888).abs() < 1e-7);
    }

    #[test]
    fn naer_rollover_existing_share_clamps_at_horizon() {
        // existing_share never goes negative even past month 360.
        let cfg = NaerConfig {
            gross_yield: 0.05,
            default_charge: 0.0,
            expense_charge: 0.0,
            reinvestment_strategy: ReinvestmentStrategy::PortfolioRollover {
                spread_over_treasury: 0.0,
            },
        };
        let s = flat_scenario(0.04, 500);
        // Past month 360, blended = 100% new money.
        // existing_share at month 480 = max(0, 1 - 480/360) = 0 (clamped).
        // blended = 0 × 0.05 + 1 × 0.04 = 0.04.
        assert!((compute_naer(&cfg, &s, 480) - 0.04).abs() < 1e-12);
    }

    // ── Negative NAER is permitted (stress scenarios) ─────────────────

    #[test]
    fn naer_can_be_negative_under_stress() {
        let cfg = NaerConfig {
            gross_yield: 0.02,
            default_charge: 0.030, // catastrophic default
            expense_charge: 0.005,
            reinvestment_strategy: ReinvestmentStrategy::Constant,
        };
        let s = flat_scenario(0.01, 12);
        // 0.02 - 0.030 - 0.005 = -0.015
        assert!((compute_naer(&cfg, &s, 0) - (-0.015)).abs() < 1e-12);
    }

    // ── Serde round-trip ──────────────────────────────────────────────

    #[test]
    fn naer_config_round_trips_through_serde() {
        let cfg = NaerConfig {
            gross_yield: 0.045,
            default_charge: 0.0015,
            expense_charge: 0.0020,
            reinvestment_strategy: ReinvestmentStrategy::PortfolioRollover {
                spread_over_treasury: 0.0125,
            },
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let parsed: NaerConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, parsed);
    }

    #[test]
    fn naer_config_constant_round_trips_through_toml() {
        let toml_src = r#"
gross_yield = 0.05
default_charge = 0.001
expense_charge = 0.002
[reinvestment_strategy]
kind = "constant"
"#;
        let cfg: NaerConfig = toml::from_str(toml_src).unwrap();
        assert_eq!(cfg.gross_yield, 0.05);
        assert_eq!(cfg.reinvestment_strategy, ReinvestmentStrategy::Constant);
    }

    // ── TenorMatchedRollover (earned-rate enhancement) ────────────────

    fn curve_scenario(curve: Vec<(u32, f64)>, n: u32) -> GeneratedScenario {
        GeneratedScenario {
            scenario_index: 0,
            months: (0..n)
                .map(|m| GeneratedMonth {
                    month: m,
                    risk_free_rate: 0.03,
                    credit_spread: 0.0,
                    yield_curve: curve.clone(),
                    equity_return: None,
                    asset_class_returns: None,
                    factor_values: [0.0; 3],
                    derived: Vec::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn tenor_matched_month_0_is_gross_minus_charges() {
        // existing_share = 1.0 at month 0 → blended = gross_yield.
        let cfg = NaerConfig {
            gross_yield: 0.05,
            default_charge: 0.001,
            expense_charge: 0.001,
            reinvestment_strategy: ReinvestmentStrategy::TenorMatchedRollover {
                tenor_months: 120,
                spread_bps: 90.0,
                horizon_months: 84,
            },
        };
        let s = curve_scenario(vec![(12, 0.03), (120, 0.04), (360, 0.045)], 200);
        // blended = 0.05; NAER = 0.05 − 0.001 − 0.001 = 0.048.
        assert!((compute_naer(&cfg, &s, 0) - 0.048).abs() < 1e-12);
    }

    #[test]
    fn tenor_matched_past_horizon_is_pure_new_money() {
        // At/after horizon, existing_share = 0 → blended = new_money.
        let cfg = NaerConfig {
            gross_yield: 0.05,
            default_charge: 0.0,
            expense_charge: 0.0,
            reinvestment_strategy: ReinvestmentStrategy::TenorMatchedRollover {
                tenor_months: 120,
                spread_bps: 90.0,
                horizon_months: 84,
            },
        };
        let s = curve_scenario(vec![(12, 0.03), (120, 0.04), (360, 0.045)], 200);
        // new_money = yield(120) + 90bp = 0.04 + 0.009 = 0.049.
        assert!((compute_naer(&cfg, &s, 84) - 0.049).abs() < 1e-12);
        assert!((compute_naer(&cfg, &s, 120) - 0.049).abs() < 1e-12);
    }

    #[test]
    fn tenor_matched_blends_linearly_at_mid_horizon() {
        let cfg = NaerConfig {
            gross_yield: 0.05,
            default_charge: 0.0,
            expense_charge: 0.0,
            reinvestment_strategy: ReinvestmentStrategy::TenorMatchedRollover {
                tenor_months: 120,
                spread_bps: 90.0,
                horizon_months: 84,
            },
        };
        let s = curve_scenario(vec![(12, 0.03), (120, 0.04), (360, 0.045)], 200);
        // month 42 = half the 84-month horizon → existing_share = 0.5.
        // new_money = 0.049; blended = 0.5·0.05 + 0.5·0.049 = 0.0495.
        assert!((compute_naer(&cfg, &s, 42) - 0.0495).abs() < 1e-12);
    }

    #[test]
    fn tenor_matched_interpolates_off_node_tenor() {
        // tenor 60 is between nodes 12 (0.03) and 120 (0.04):
        // frac = (60−12)/(120−12) = 48/108 = 0.4444…; rate = 0.03 + 0.4444·0.01 = 0.034444…
        let cfg = NaerConfig {
            gross_yield: 0.05,
            default_charge: 0.0,
            expense_charge: 0.0,
            reinvestment_strategy: ReinvestmentStrategy::TenorMatchedRollover {
                tenor_months: 60,
                spread_bps: 0.0,
                horizon_months: 84,
            },
        };
        let s = curve_scenario(vec![(12, 0.03), (120, 0.04)], 200);
        // At/after horizon → pure new money = interpolated yield (no spread).
        assert!((compute_naer(&cfg, &s, 84) - 0.0344444444).abs() < 1e-7);
    }

    #[test]
    fn tenor_matched_empty_curve_falls_back_to_short_rate() {
        let cfg = NaerConfig {
            gross_yield: 0.05,
            default_charge: 0.0,
            expense_charge: 0.0,
            reinvestment_strategy: ReinvestmentStrategy::TenorMatchedRollover {
                tenor_months: 120,
                spread_bps: 50.0,
                horizon_months: 84,
            },
        };
        // Empty yield_curve → falls back to risk_free_rate (0.03) + 50bp.
        let s = flat_scenario(0.03, 200);
        assert!((compute_naer(&cfg, &s, 84) - 0.035).abs() < 1e-12);
    }

    #[test]
    fn tenor_matched_config_round_trips_through_toml() {
        let toml_src = r#"
gross_yield = 0.05
default_charge = 0.001
expense_charge = 0.001
[reinvestment_strategy]
kind = "tenor_matched_rollover"
tenor_months = 120
spread_bps = 90.0
horizon_months = 84
"#;
        let cfg: NaerConfig = toml::from_str(toml_src).unwrap();
        assert_eq!(
            cfg.reinvestment_strategy,
            ReinvestmentStrategy::TenorMatchedRollover {
                tenor_months: 120,
                spread_bps: 90.0,
                horizon_months: 84,
            }
        );
    }

    #[test]
    fn interpolate_yield_edges_and_empty() {
        let curve = vec![(12, 0.03), (120, 0.04)];
        assert_eq!(interpolate_yield(&curve, 6), Some(0.03)); // below first → flat
        assert_eq!(interpolate_yield(&curve, 240), Some(0.04)); // above last → flat
        assert_eq!(interpolate_yield(&curve, 12), Some(0.03)); // exact node
        assert_eq!(interpolate_yield(&[], 120), None); // empty
        assert_eq!(interpolate_yield(&[(60, 0.035)], 120), Some(0.035)); // single node
    }

    // ── MultiTenorRollover & NaerConfig::validate (#300 / WS-7) ───────

    #[test]
    fn multi_tenor_rollover_validation_enforces_invariants() {
        let valid = NaerConfig {
            gross_yield: 0.045,
            default_charge: 0.001,
            expense_charge: 0.0015,
            reinvestment_strategy: ReinvestmentStrategy::MultiTenorRollover {
                weights: vec![
                    TenorWeight {
                        tenor_months: 84,
                        weight: 0.5,
                        spread_bps: 150.0,
                    },
                    TenorWeight {
                        tenor_months: 240,
                        weight: 0.5,
                        spread_bps: 150.0,
                    },
                ],
                horizon_months: 180,
            },
        };
        assert!(valid.validate().is_ok());

        // horizon_months == 0 rejected
        let mut zero_horizon = valid.clone();
        zero_horizon.reinvestment_strategy = ReinvestmentStrategy::MultiTenorRollover {
            weights: vec![TenorWeight {
                tenor_months: 84,
                weight: 1.0,
                spread_bps: 100.0,
            }],
            horizon_months: 0,
        };
        assert!(zero_horizon.validate().is_err());

        // empty weights rejected
        let mut empty_weights = valid.clone();
        empty_weights.reinvestment_strategy = ReinvestmentStrategy::MultiTenorRollover {
            weights: vec![],
            horizon_months: 180,
        };
        assert!(empty_weights.validate().is_err());

        // negative weight rejected
        let mut neg_weight = valid.clone();
        neg_weight.reinvestment_strategy = ReinvestmentStrategy::MultiTenorRollover {
            weights: vec![
                TenorWeight {
                    tenor_months: 84,
                    weight: -0.2,
                    spread_bps: 100.0,
                },
                TenorWeight {
                    tenor_months: 240,
                    weight: 1.2,
                    spread_bps: 100.0,
                },
            ],
            horizon_months: 180,
        };
        assert!(neg_weight.validate().is_err());

        // weights not summing to 1.0 rejected
        let mut bad_sum = valid.clone();
        bad_sum.reinvestment_strategy = ReinvestmentStrategy::MultiTenorRollover {
            weights: vec![
                TenorWeight {
                    tenor_months: 84,
                    weight: 0.4,
                    spread_bps: 100.0,
                },
                TenorWeight {
                    tenor_months: 240,
                    weight: 0.4,
                    spread_bps: 100.0,
                },
            ],
            horizon_months: 180,
        };
        assert!(bad_sum.validate().is_err());

        // NaN spread/charge rejected
        let mut nan_charge = valid;
        nan_charge.default_charge = f64::NAN;
        assert!(nan_charge.validate().is_err());
    }

    #[test]
    fn multi_tenor_rollover_responds_to_belly_and_long_shocks_while_portfolio_rollover_stays_flat()
    {
        let multi_cfg = NaerConfig {
            gross_yield: 0.045,
            default_charge: 0.001,
            expense_charge: 0.0015,
            reinvestment_strategy: ReinvestmentStrategy::MultiTenorRollover {
                weights: vec![
                    TenorWeight {
                        tenor_months: 84,
                        weight: 0.5,
                        spread_bps: 150.0,
                    },
                    TenorWeight {
                        tenor_months: 240,
                        weight: 0.5,
                        spread_bps: 150.0,
                    },
                ],
                horizon_months: 180,
            },
        };
        let short_cfg = NaerConfig {
            gross_yield: 0.045,
            default_charge: 0.001,
            expense_charge: 0.0015,
            reinvestment_strategy: ReinvestmentStrategy::PortfolioRollover {
                spread_over_treasury: 0.015,
            },
        };

        let base_scen = curve_scenario(vec![(12, 0.03), (84, 0.035), (240, 0.04)], 240);
        let belly_shock_scen = curve_scenario(vec![(12, 0.03), (84, 0.045), (240, 0.04)], 240);
        let long_shock_scen = curve_scenario(vec![(12, 0.03), (84, 0.035), (240, 0.055)], 240);

        // Short-rate PortfolioRollover reads risk_free_rate (0.03 in all three) → unchanged!
        assert_eq!(
            compute_naer(&short_cfg, &base_scen, 180),
            compute_naer(&short_cfg, &belly_shock_scen, 180)
        );
        assert_eq!(
            compute_naer(&short_cfg, &base_scen, 180),
            compute_naer(&short_cfg, &long_shock_scen, 180)
        );

        // MultiTenorRollover responds linearly to both 7Y (84m) and 20Y (240m) shocks:
        // At month 180 (full runoff):
        // base new_money = 0.5*(0.035+0.015) + 0.5*(0.04+0.015) = 0.0525; net = 0.0500.
        // belly +100bp → +50bp on NAER = 0.0550.
        // long +150bp → +75bp on NAER = 0.0575.
        let base_naer = compute_naer(&multi_cfg, &base_scen, 180);
        let belly_naer = compute_naer(&multi_cfg, &belly_shock_scen, 180);
        let long_naer = compute_naer(&multi_cfg, &long_shock_scen, 180);
        assert!((base_naer - 0.0500).abs() < 1e-12);
        assert!((belly_naer - 0.0550).abs() < 1e-12);
        assert!((long_naer - 0.0575).abs() < 1e-12);
    }

    #[test]
    fn multi_tenor_rollover_preserves_negative_naer_unfloored() {
        let cfg = NaerConfig {
            gross_yield: 0.01,
            default_charge: 0.015,
            expense_charge: 0.005,
            reinvestment_strategy: ReinvestmentStrategy::MultiTenorRollover {
                weights: vec![TenorWeight {
                    tenor_months: 84,
                    weight: 1.0,
                    spread_bps: 20.0,
                }],
                horizon_months: 60,
            },
        };
        let scen = curve_scenario(vec![(12, 0.001), (84, 0.002)], 120);
        // At month 60: new_money = 0.002 + 0.002 = 0.004; net = 0.004 - 0.020 = -0.016 < 0.
        let naer = compute_naer(&cfg, &scen, 60);
        assert!((naer - (-0.016)).abs() < 1e-12);
    }

    #[test]
    fn multi_tenor_rollover_round_trips_through_toml() {
        let toml_src = r#"
gross_yield = 0.045
default_charge = 0.0010
expense_charge = 0.0015
[reinvestment_strategy]
kind = "multi_tenor_rollover"
horizon_months = 180
weights = [
    { tenor_months = 84, weight = 0.5, spread_bps = 150.0 },
    { tenor_months = 240, weight = 0.5, spread_bps = 150.0 },
]
"#;
        let cfg: NaerConfig = toml::from_str(toml_src).unwrap();
        cfg.validate().unwrap();
        let encoded = toml::to_string(&cfg).unwrap();
        let decoded: NaerConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(cfg, decoded);
    }
}
