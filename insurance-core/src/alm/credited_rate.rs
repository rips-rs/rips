//! Credited rate determination strategies.
//!
//! The credited rate for month N comes from month N-1's ending asset state.
//! Different products/blocks can use different strategies via the
//! [`CreditedRateStrategy`] trait.

use serde::{Deserialize, Serialize};

use crate::alm::types::{AssetPortfolio, MonthlyEconomicData};

/// Information available at the start of a month for determining the credited rate.
pub struct CreditedRateContext<'a> {
    /// Current month index (0-based).
    pub month: u32,
    /// Asset portfolio at end of prior month.
    pub prior_month_portfolio: &'a AssetPortfolio,
    /// Actual earned rate from prior month (annualized).
    pub prior_month_earned_rate: f64,
    /// Economic data for the current month.
    pub economic_data: &'a MonthlyEconomicData,
    /// All prior months' earned rates (for rolling-average strategies).
    pub earned_rate_history: &'a [f64],
    /// All prior months' credited rates (for hold-between-resets strategies).
    pub credited_rate_history: &'a [f64],
}

/// Trait for pluggable credited rate determination.
pub trait CreditedRateStrategy: Send + Sync {
    /// Compute the credited rate (annualized) for the current month.
    fn credited_rate(&self, ctx: &CreditedRateContext) -> f64;

    /// Annualized spread deducted from the earned rate (e.g. `0.015` = 150 bps
    /// for [`EarnedMinusSpread`]), unwrapped through floor/cap decorators so
    /// the GPU inner-loop kernel applies the same spread before its guaranteed
    /// floor. Returns `0.0` for strategies with no explicit spread.
    fn crediting_spread_annual(&self) -> f64 {
        0.0
    }
}

// ============================================================================
// Built-in Strategies
// ============================================================================

/// Use last month's actual portfolio earned rate as the credited rate.
pub struct PriorMonthEarned;

impl CreditedRateStrategy for PriorMonthEarned {
    fn credited_rate(&self, ctx: &CreditedRateContext) -> f64 {
        ctx.prior_month_earned_rate
    }
}

/// Rolling average of the last N months' earned rates.
pub struct RollingAverage {
    pub window: u32,
}

impl CreditedRateStrategy for RollingAverage {
    fn credited_rate(&self, ctx: &CreditedRateContext) -> f64 {
        let history = ctx.earned_rate_history;
        let n = (self.window as usize).min(history.len());
        if n == 0 {
            return ctx.prior_month_earned_rate;
        }
        let tail = &history[history.len() - n..];
        tail.iter().sum::<f64>() / n as f64
    }
}

/// Credited rate = risk-free rate + a fixed spread (not derived from assets).
pub struct IndexLinked {
    pub index_spread: f64,
}

impl CreditedRateStrategy for IndexLinked {
    fn credited_rate(&self, ctx: &CreditedRateContext) -> f64 {
        ctx.economic_data.risk_free_rate + self.index_spread
    }
}

/// Exogenous rate schedule (e.g., board-declared rates).
pub struct DeclaredSchedule {
    pub rates: Vec<f64>,
}

impl CreditedRateStrategy for DeclaredSchedule {
    fn credited_rate(&self, ctx: &CreditedRateContext) -> f64 {
        self.rates
            .get(ctx.month as usize)
            .copied()
            .unwrap_or_else(|| *self.rates.last().unwrap_or(&0.0))
    }
}

/// Rolling average that only resets at a fixed interval (e.g., quarterly).
/// Between reset months, the previously determined rate is held constant.
pub struct PeriodicReset {
    /// Number of months in the lookback window for the average.
    pub lookback_months: u32,
    /// Reset interval in months (e.g., 3 = quarterly, 12 = annual).
    pub reset_interval: u32,
}

impl CreditedRateStrategy for PeriodicReset {
    fn credited_rate(&self, ctx: &CreditedRateContext) -> f64 {
        // Between reset months: hold the last credited rate constant
        if ctx.month > 0 && !ctx.month.is_multiple_of(self.reset_interval) {
            if let Some(&last_credited) = ctx.credited_rate_history.last() {
                return last_credited;
            }
            return ctx.prior_month_earned_rate;
        }

        // Reset month: compute trailing 12-month (or N-month) average of earned rates
        let history = ctx.earned_rate_history;
        let n = (self.lookback_months as usize).min(history.len());
        if n == 0 {
            return ctx.prior_month_earned_rate;
        }
        let tail = &history[history.len() - n..];
        tail.iter().sum::<f64>() / n as f64
    }
}

/// Credited rate = the prior month's portfolio earned rate **less a fixed
/// spread** (the insurer's margin). The canonical general-account fixed-UL
/// crediting method: the carrier passes through the portfolio yield net of the
/// margin it retains. Compose with [`FloorWrapped`] for a guaranteed minimum and
/// [`Capped`] for a ceiling — `FloorWrapped { Capped { EarnedMinusSpread } }`
/// gives `clamp(earned − spread, floor, cap)`.
pub struct EarnedMinusSpread {
    /// Spread deducted from the earned rate (annualized; e.g. 0.015 = 150 bps).
    pub spread: f64,
}

impl CreditedRateStrategy for EarnedMinusSpread {
    fn credited_rate(&self, ctx: &CreditedRateContext) -> f64 {
        ctx.prior_month_earned_rate - self.spread
    }

    fn crediting_spread_annual(&self) -> f64 {
        self.spread
    }
}

/// Decorator that applies a guaranteed minimum floor on top of any inner strategy.
pub struct FloorWrapped {
    pub inner: Box<dyn CreditedRateStrategy>,
    pub floor: f64,
}

impl CreditedRateStrategy for FloorWrapped {
    fn credited_rate(&self, ctx: &CreditedRateContext) -> f64 {
        self.inner.credited_rate(ctx).max(self.floor)
    }

    fn crediting_spread_annual(&self) -> f64 {
        self.inner.crediting_spread_annual()
    }
}

/// Decorator that caps the inner strategy's rate at a maximum — the mirror of
/// [`FloorWrapped`]. Compose both for `clamp(rate, floor, cap)` (apply the floor
/// outermost so it wins if a misconfigured `cap < floor`).
pub struct Capped {
    pub inner: Box<dyn CreditedRateStrategy>,
    pub cap: f64,
}

impl CreditedRateStrategy for Capped {
    fn credited_rate(&self, ctx: &CreditedRateContext) -> f64 {
        self.inner.credited_rate(ctx).min(self.cap)
    }

    fn crediting_spread_annual(&self) -> f64 {
        self.inner.crediting_spread_annual()
    }
}

// ============================================================================
// Config (serde) — selects a strategy per product on a real run
// ============================================================================

/// Serde-able specification of a credited-rate strategy, so any strategy
/// (including the `floored` / `capped` decorators) is selectable per product
/// from run configuration. `build()` materializes the boxed strategy.
///
/// The decorator variants nest an `inner` spec, so a clamped earned-minus-spread
/// is one config block:
/// ```toml
/// [credited_rate_strategies.ul_fixed]
/// kind = "floored"
/// floor = 0.02
/// inner = { kind = "capped", cap = 0.06, inner = { kind = "earned_minus_spread", spread = 0.015 } }
/// ```
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CreditedRateStrategySpec {
    /// [`PriorMonthEarned`].
    PriorMonthEarned,
    /// [`EarnedMinusSpread`].
    EarnedMinusSpread {
        /// Spread (margin) deducted from the earned rate.
        spread: f64,
    },
    /// [`RollingAverage`].
    RollingAverage {
        /// Lookback window in months.
        window: u32,
    },
    /// [`IndexLinked`].
    IndexLinked {
        /// Spread over the scenario risk-free rate.
        index_spread: f64,
    },
    /// [`DeclaredSchedule`].
    DeclaredSchedule {
        /// Per-month declared rates (last value holds past the end).
        rates: Vec<f64>,
    },
    /// [`PeriodicReset`].
    PeriodicReset {
        /// Lookback window in months for the reset-month average.
        lookback_months: u32,
        /// Reset interval in months (3 = quarterly, 12 = annual).
        reset_interval: u32,
    },
    /// [`FloorWrapped`] over an inner spec.
    Floored {
        /// The wrapped strategy.
        inner: Box<CreditedRateStrategySpec>,
        /// Guaranteed minimum credited rate.
        floor: f64,
    },
    /// [`Capped`] over an inner spec.
    Capped {
        /// The wrapped strategy.
        inner: Box<CreditedRateStrategySpec>,
        /// Maximum credited rate.
        cap: f64,
    },
}

impl<'de> Deserialize<'de> for CreditedRateStrategySpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum Raw {
            PriorMonthEarned,
            EarnedMinusSpread {
                spread: f64,
            },
            RollingAverage {
                window: u32,
            },
            IndexLinked {
                index_spread: f64,
            },
            DeclaredSchedule {
                rates: Vec<f64>,
            },
            PeriodicReset {
                lookback_months: u32,
                reset_interval: u32,
            },
            Floored {
                inner: Box<CreditedRateStrategySpec>,
                floor: f64,
            },
            Capped {
                inner: Box<CreditedRateStrategySpec>,
                cap: f64,
            },
        }

        let raw: Raw = actuarial_math::common::deserialize_strict_tagged(
            deserializer,
            "kind",
            &[
                "prior_month_earned",
                "earned_minus_spread",
                "rolling_average",
                "index_linked",
                "declared_schedule",
                "periodic_reset",
                "floored",
                "capped",
            ],
            |v| match v {
                "prior_month_earned" => Some(&[]),
                "earned_minus_spread" => Some(&["spread"]),
                "rolling_average" => Some(&["window"]),
                "index_linked" => Some(&["index_spread"]),
                "declared_schedule" => Some(&["rates"]),
                "periodic_reset" => Some(&["lookback_months", "reset_interval"]),
                "floored" => Some(&["inner", "floor"]),
                "capped" => Some(&["inner", "cap"]),
                _ => None,
            },
        )?;
        Ok(match raw {
            Raw::PriorMonthEarned => Self::PriorMonthEarned,
            Raw::EarnedMinusSpread { spread } => Self::EarnedMinusSpread { spread },
            Raw::RollingAverage { window } => Self::RollingAverage { window },
            Raw::IndexLinked { index_spread } => Self::IndexLinked { index_spread },
            Raw::DeclaredSchedule { rates } => Self::DeclaredSchedule { rates },
            Raw::PeriodicReset {
                lookback_months,
                reset_interval,
            } => Self::PeriodicReset {
                lookback_months,
                reset_interval,
            },
            Raw::Floored { inner, floor } => Self::Floored { inner, floor },
            Raw::Capped { inner, cap } => Self::Capped { inner, cap },
        })
    }
}

impl CreditedRateStrategySpec {
    /// Materialize the boxed strategy this spec describes.
    pub fn build(&self) -> Box<dyn CreditedRateStrategy> {
        match self {
            Self::PriorMonthEarned => Box::new(PriorMonthEarned),
            Self::EarnedMinusSpread { spread } => Box::new(EarnedMinusSpread { spread: *spread }),
            Self::RollingAverage { window } => Box::new(RollingAverage { window: *window }),
            Self::IndexLinked { index_spread } => Box::new(IndexLinked {
                index_spread: *index_spread,
            }),
            Self::DeclaredSchedule { rates } => Box::new(DeclaredSchedule {
                rates: rates.clone(),
            }),
            Self::PeriodicReset {
                lookback_months,
                reset_interval,
            } => Box::new(PeriodicReset {
                lookback_months: *lookback_months,
                reset_interval: *reset_interval,
            }),
            Self::Floored { inner, floor } => Box::new(FloorWrapped {
                inner: inner.build(),
                floor: *floor,
            }),
            Self::Capped { inner, cap } => Box::new(Capped {
                inner: inner.build(),
                cap: *cap,
            }),
        }
    }
}

/// Per-product **new-money crediting** configuration (new-money-crediting Slice 3).
///
/// A product that enables this credits fresh deposits at a *new-money* rate —
/// the rate this `strategy` produces each month — locked for `guarantee_months`,
/// then rolling to the portfolio rate. This is distinct from the product's
/// portfolio `CreditedRateStrategy` (used for the rolled book).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewMoneyProductConfig {
    /// Strategy producing the new-money rate each month (e.g. `index_linked`).
    pub strategy: CreditedRateStrategySpec,
    /// Months the new-money rate is guaranteed before a cohort rolls to portfolio.
    pub guarantee_months: u32,
}

/// Runtime form of [`NewMoneyProductConfig`]: a materialized strategy plus the
/// guarantee period, held on the ALM orchestrator and evaluated per block-month.
pub struct NewMoneyStrategy {
    /// The materialized new-money rate strategy.
    pub strategy: Box<dyn CreditedRateStrategy>,
    /// Guarantee period (months) for cohorts created this product.
    pub guarantee_months: u32,
}

impl NewMoneyProductConfig {
    /// Materialize the runtime strategy + guarantee.
    pub fn build(&self) -> NewMoneyStrategy {
        NewMoneyStrategy {
            strategy: self.strategy.build(),
            guarantee_months: self.guarantee_months,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_portfolio() -> AssetPortfolio {
        AssetPortfolio::new(1_000_000.0)
    }

    fn make_econ(month: u32) -> MonthlyEconomicData {
        MonthlyEconomicData {
            month,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        }
    }

    #[test]
    fn prior_month_earned_returns_earned_rate() {
        let portfolio = make_portfolio();
        let econ = make_econ(5);
        let ctx = CreditedRateContext {
            month: 5,
            prior_month_portfolio: &portfolio,
            prior_month_earned_rate: 0.045,
            economic_data: &econ,
            earned_rate_history: &[0.04, 0.042, 0.045],
            credited_rate_history: &[0.04, 0.042, 0.045],
        };
        let strategy = PriorMonthEarned;
        assert!((strategy.credited_rate(&ctx) - 0.045).abs() < 1e-12);
    }

    #[test]
    fn rolling_average_computes_mean() {
        let portfolio = make_portfolio();
        let econ = make_econ(3);
        let history = vec![0.03, 0.04, 0.05];
        let ctx = CreditedRateContext {
            month: 3,
            prior_month_portfolio: &portfolio,
            prior_month_earned_rate: 0.05,
            economic_data: &econ,
            earned_rate_history: &history,
            credited_rate_history: &[],
        };
        let strategy = RollingAverage { window: 3 };
        let expected = (0.03 + 0.04 + 0.05) / 3.0;
        assert!((strategy.credited_rate(&ctx) - expected).abs() < 1e-12);
    }

    #[test]
    fn rolling_average_window_larger_than_history() {
        let portfolio = make_portfolio();
        let econ = make_econ(1);
        let history = vec![0.04];
        let ctx = CreditedRateContext {
            month: 1,
            prior_month_portfolio: &portfolio,
            prior_month_earned_rate: 0.04,
            economic_data: &econ,
            earned_rate_history: &history,
            credited_rate_history: &[],
        };
        let strategy = RollingAverage { window: 12 };
        assert!((strategy.credited_rate(&ctx) - 0.04).abs() < 1e-12);
    }

    #[test]
    fn rolling_average_empty_history_falls_back() {
        let portfolio = make_portfolio();
        let econ = make_econ(0);
        let ctx = CreditedRateContext {
            month: 0,
            prior_month_portfolio: &portfolio,
            prior_month_earned_rate: 0.035,
            economic_data: &econ,
            earned_rate_history: &[],
            credited_rate_history: &[],
        };
        let strategy = RollingAverage { window: 6 };
        assert!((strategy.credited_rate(&ctx) - 0.035).abs() < 1e-12);
    }

    #[test]
    fn index_linked_adds_spread() {
        let portfolio = make_portfolio();
        let econ = make_econ(0);
        let ctx = CreditedRateContext {
            month: 0,
            prior_month_portfolio: &portfolio,
            prior_month_earned_rate: 0.0,
            economic_data: &econ,
            earned_rate_history: &[],
            credited_rate_history: &[],
        };
        let strategy = IndexLinked {
            index_spread: 0.015,
        };
        assert!((strategy.credited_rate(&ctx) - 0.055).abs() < 1e-12);
    }

    #[test]
    fn declared_schedule_reads_from_vector() {
        let portfolio = make_portfolio();
        let econ = make_econ(1);
        let ctx = CreditedRateContext {
            month: 1,
            prior_month_portfolio: &portfolio,
            prior_month_earned_rate: 0.0,
            economic_data: &econ,
            earned_rate_history: &[],
            credited_rate_history: &[],
        };
        let strategy = DeclaredSchedule {
            rates: vec![0.04, 0.042, 0.038],
        };
        assert!((strategy.credited_rate(&ctx) - 0.042).abs() < 1e-12);
    }

    #[test]
    fn declared_schedule_clamps_past_end() {
        let portfolio = make_portfolio();
        let econ = make_econ(10);
        let ctx = CreditedRateContext {
            month: 10,
            prior_month_portfolio: &portfolio,
            prior_month_earned_rate: 0.0,
            economic_data: &econ,
            earned_rate_history: &[],
            credited_rate_history: &[],
        };
        let strategy = DeclaredSchedule {
            rates: vec![0.04, 0.042],
        };
        assert!((strategy.credited_rate(&ctx) - 0.042).abs() < 1e-12);
    }

    #[test]
    fn floor_wrapped_enforces_minimum() {
        let portfolio = make_portfolio();
        let econ = make_econ(0);
        let ctx = CreditedRateContext {
            month: 0,
            prior_month_portfolio: &portfolio,
            prior_month_earned_rate: 0.01, // low earned rate
            economic_data: &econ,
            earned_rate_history: &[],
            credited_rate_history: &[],
        };
        let strategy = FloorWrapped {
            inner: Box::new(PriorMonthEarned),
            floor: 0.02,
        };
        assert!((strategy.credited_rate(&ctx) - 0.02).abs() < 1e-12);
    }

    #[test]
    fn floor_wrapped_passes_through_above_floor() {
        let portfolio = make_portfolio();
        let econ = make_econ(0);
        let ctx = CreditedRateContext {
            month: 0,
            prior_month_portfolio: &portfolio,
            prior_month_earned_rate: 0.05,
            economic_data: &econ,
            earned_rate_history: &[],
            credited_rate_history: &[],
        };
        let strategy = FloorWrapped {
            inner: Box::new(PriorMonthEarned),
            floor: 0.02,
        };
        assert!((strategy.credited_rate(&ctx) - 0.05).abs() < 1e-12);
    }

    fn ctx_with_earned<'a>(
        earned: f64,
        portfolio: &'a AssetPortfolio,
        econ: &'a MonthlyEconomicData,
    ) -> CreditedRateContext<'a> {
        CreditedRateContext {
            month: 6,
            prior_month_portfolio: portfolio,
            prior_month_earned_rate: earned,
            economic_data: econ,
            earned_rate_history: &[],
            credited_rate_history: &[],
        }
    }

    #[test]
    fn earned_minus_spread_deducts_the_margin() {
        let portfolio = make_portfolio();
        let econ = make_econ(6);
        let ctx = ctx_with_earned(0.05, &portfolio, &econ);
        let strategy = EarnedMinusSpread { spread: 0.015 };
        assert!((strategy.credited_rate(&ctx) - 0.035).abs() < 1e-12);
    }

    #[test]
    fn earned_minus_spread_can_go_below_floor_until_wrapped() {
        let portfolio = make_portfolio();
        let econ = make_econ(6);
        // earned 1% − 150bps spread = −0.5% (unfloored); FloorWrapped lifts to 2%.
        let ctx = ctx_with_earned(0.01, &portfolio, &econ);
        let bare = EarnedMinusSpread { spread: 0.015 };
        assert!((bare.credited_rate(&ctx) - (-0.005)).abs() < 1e-12);
        let floored = FloorWrapped {
            inner: Box::new(EarnedMinusSpread { spread: 0.015 }),
            floor: 0.02,
        };
        assert!((floored.credited_rate(&ctx) - 0.02).abs() < 1e-12);
    }

    #[test]
    fn capped_limits_the_rate() {
        let portfolio = make_portfolio();
        let econ = make_econ(6);
        let ctx = ctx_with_earned(0.08, &portfolio, &econ);
        let capped = Capped {
            inner: Box::new(PriorMonthEarned),
            cap: 0.05,
        };
        assert!((capped.credited_rate(&ctx) - 0.05).abs() < 1e-12);
        // Below the cap ⇒ pass-through.
        let ctx2 = ctx_with_earned(0.03, &portfolio, &econ);
        assert!((capped.credited_rate(&ctx2) - 0.03).abs() < 1e-12);
    }

    #[test]
    fn floor_cap_compose_to_clamp() {
        let portfolio = make_portfolio();
        let econ = make_econ(6);
        // clamp(earned − spread, floor=0.02, cap=0.05), floor outermost.
        let strat = |earned: f64| {
            let ctx = ctx_with_earned(earned, &portfolio, &econ);
            FloorWrapped {
                inner: Box::new(Capped {
                    inner: Box::new(EarnedMinusSpread { spread: 0.015 }),
                    cap: 0.05,
                }),
                floor: 0.02,
            }
            .credited_rate(&ctx)
        };
        assert!((strat(0.08) - 0.05).abs() < 1e-12); // 0.065 capped to 0.05
        assert!((strat(0.05) - 0.035).abs() < 1e-12); // 0.035 in range
        assert!((strat(0.01) - 0.02).abs() < 1e-12); // −0.005 floored to 0.02
    }

    #[test]
    fn spec_builds_and_round_trips_through_serde() {
        // A clamped earned-minus-spread, expressed as one nested spec.
        let spec = CreditedRateStrategySpec::Floored {
            inner: Box::new(CreditedRateStrategySpec::Capped {
                inner: Box::new(CreditedRateStrategySpec::EarnedMinusSpread { spread: 0.015 }),
                cap: 0.05,
            }),
            floor: 0.02,
        };
        // serde round-trip.
        let json = serde_json::to_string(&spec).unwrap();
        let back: CreditedRateStrategySpec = serde_json::from_str(&json).unwrap();
        assert_eq!(spec, back);

        // build() materializes the composed strategy = clamp(earned − 0.015, 0.02, 0.05).
        let portfolio = make_portfolio();
        let econ = make_econ(6);
        let strat = spec.build();
        assert!(
            (strat.credited_rate(&ctx_with_earned(0.08, &portfolio, &econ)) - 0.05).abs() < 1e-12
        );
        assert!(
            (strat.credited_rate(&ctx_with_earned(0.05, &portfolio, &econ)) - 0.035).abs() < 1e-12
        );
        assert!(
            (strat.credited_rate(&ctx_with_earned(0.01, &portfolio, &econ)) - 0.02).abs() < 1e-12
        );
    }

    #[test]
    fn spec_tag_is_snake_case() {
        // The serde tag drives the TOML `kind = "..."` surface.
        let spec = CreditedRateStrategySpec::EarnedMinusSpread { spread: 0.0125 };
        let json = serde_json::to_string(&spec).unwrap();
        assert!(json.contains("\"earned_minus_spread\""), "json = {json}");
    }

    #[test]
    fn new_money_product_config_round_trips_and_builds() {
        // The user-facing config shape (per-product `new_money_crediting` entry).
        let cfg = NewMoneyProductConfig {
            strategy: CreditedRateStrategySpec::IndexLinked { index_spread: 0.02 },
            guarantee_months: 12,
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let back: NewMoneyProductConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, cfg);

        // build() materializes the strategy (6% = 4% risk-free + 2% spread) and
        // carries the guarantee through.
        let runtime = cfg.build();
        assert_eq!(runtime.guarantee_months, 12);
        let portfolio = make_portfolio();
        let econ = make_econ(0);
        let ctx = CreditedRateContext {
            month: 0,
            prior_month_portfolio: &portfolio,
            prior_month_earned_rate: 0.04,
            economic_data: &econ,
            earned_rate_history: &[],
            credited_rate_history: &[],
        };
        assert!((runtime.strategy.credited_rate(&ctx) - 0.06).abs() < 1e-12);
    }
}
