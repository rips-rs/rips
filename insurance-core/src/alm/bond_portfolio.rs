//! Bond portfolio asset model.
//!
//! Implements the [`AssetModel`] trait with a real bond portfolio that earns
//! coupon income, matures bonds, reinvests cash into a laddered allocation,
//! and marks to market using the current yield curve.

use std::borrow::Cow;
use std::collections::BTreeMap;

use crate::alm::asset_model::AssetModel;
use crate::alm::asset_reconciliation::{
    BondStepTelemetry, MbsStepTelemetry, Phase3AssetTelemetry, Phase4ValuationTelemetry,
};
use crate::alm::credit_spread::GradedCreditSpreads;
use crate::alm::krd_optimizer::{KrdOptimizeInput, KrdOptimizeOutcome, optimize_krd_reinvestment};
use crate::alm::mbs::{DefaultModel, MbsHolding};
use crate::alm::reinvestment::{
    AllocationBucket, AssetClassSpec, CashFlowStructure, CashTargetContext, DurationStatistic,
    DynamicStrategyConfig, KrdOptimizationEvent, LiquidationConfig, LiquidityTier, PhnyMeasure,
    PhnyPurchaseEvent, PhnyThresholds, ReinvestmentStrategy, SaleEvent, SalePriority,
    TriggerMetric, TriggerOp,
};
use crate::alm::types::{AssetPortfolio, MonthlyEconomicData};
use crate::alm::yield_curve::YieldCurve;

/// A single bond holding in the portfolio.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BondHolding {
    /// Stable identifier for this holding. Matches the source CSV's
    /// `cusip` (or user-assigned id). Required when the holding is
    /// flagged for the calculation trace; otherwise empty is fine —
    /// the orchestrator only looks at it when tracing is opt-in.
    #[serde(default)]
    pub holding_id: String,
    /// Face/notional amount.
    pub par_value: f64,
    /// Annual coupon rate (semiannual payments).
    pub coupon_rate: f64,
    /// Months remaining to maturity.
    pub remaining_months: u32,
    /// Yield at time of purchase (for book value calculations).
    pub purchase_yield: f64,
    /// NAIC credit rating (e.g., "1", "2") or letter grade (e.g., "AA", "BBB").
    /// Used for credit spread lookup. Defaults to "1" when not specified.
    #[serde(default = "default_rating")]
    pub rating: String,
    /// Asset class (e.g., "Corporate", "MBS", "Muni").
    /// Used for credit spread lookup. Defaults to "Corporate".
    #[serde(default = "default_asset_class")]
    pub asset_class: String,
    /// Spread over the base curve at purchase (reinvest-asset-classes R2).
    /// Valuation fallback when no credit-spread-table curve covers this
    /// holding's (rating, asset_class). 0.0 on pre-R2 / CSV-loaded holdings.
    #[serde(default)]
    pub purchase_spread: f64,
    /// Projection month of purchase (0 for initial/loaded holdings).
    #[serde(default)]
    pub purchase_month: u32,
    /// AG 53 annual default charge `p_default × (1 − recovery)` recorded at
    /// purchase for asset-class buckets; 0.0 otherwise. Deducted (with
    /// `expense_charge`) from this holding's earned-rate contribution.
    #[serde(default)]
    pub default_charge: f64,
    /// AG 53 annual investment-expense charge recorded at purchase for
    /// asset-class buckets; 0.0 otherwise.
    #[serde(default)]
    pub expense_charge: f64,
    /// Floating-rate reset interval (reinvest-cash-flow-structures R4).
    /// `None` = fixed coupon (bullet). When `Some(n)`, the coupon re-marks
    /// to `reference rate + purchase_spread` every `n` months.
    #[serde(default)]
    pub reset_interval_months: Option<u32>,
    /// PIK share of the coupon that capitalizes into principal (R4).
    /// 0.0 = cash-pay.
    #[serde(default)]
    pub pik_fraction: f64,
    /// PIK activates only while `risk_free_rate > trigger` (None = always,
    /// given `pik_fraction > 0`).
    #[serde(default)]
    pub pik_rate_trigger: Option<f64>,
}

fn default_rating() -> String {
    "1".to_string()
}

fn default_asset_class() -> String {
    "Corporate".to_string()
}

impl BondHolding {
    /// Semiannual coupon payment (full 6-month coupon).
    fn semiannual_coupon(&self) -> f64 {
        self.par_value * self.coupon_rate / 2.0
    }

    /// Monthly accrued coupon income (1/6 of semiannual coupon).
    fn monthly_coupon_income(&self) -> f64 {
        self.semiannual_coupon() / 6.0
    }

    /// Market value: PV of remaining cash flows at the given yield curve rate (no spread).
    #[cfg(test)]
    fn market_value(&self, curve: &YieldCurve) -> f64 {
        self.market_value_with_spread(curve, 0.0)
    }

    /// Macaulay duration in years at the given discount spread, over the
    /// SAME cash-flow schedule as `market_value_with_spread`
    /// (reinvest-dynamic-strategy R6, REQ-523).
    fn macaulay_duration(&self, curve: &YieldCurve, spread: f64) -> f64 {
        if self.remaining_months == 0 {
            return 0.0;
        }
        let market_rate = curve.rate_at(self.remaining_months) + spread;
        let monthly_rate = actuarial_math::common::det_math::compound_monthly_rate(market_rate);
        let semiannual_coupon = self.semiannual_coupon();

        let mut pv = 0.0;
        let mut tw = 0.0; // Σ t(years) · CF · v^t
        let mut months_to_next_coupon = self.remaining_months % 6;
        if months_to_next_coupon == 0 {
            months_to_next_coupon = 6;
        }
        // Discount factors march by one semiannual step (`× v_step`) instead of
        // a fresh `powf` per coupon — ~60 `powf` → 2 on a 30y bond, with no
        // caching. Not byte-compared anywhere (the tilt is band-gated and
        // tolerance-tested); `market_value_with_spread` is deliberately NOT
        // changed this way, as its output is byte-identity-gated.
        let base = 1.0 + monthly_rate;
        let v_step = actuarial_math::common::det_math::pow(base, -6.0);
        let mut df = actuarial_math::common::det_math::pow(base, -(months_to_next_coupon as f64));
        let mut m = months_to_next_coupon;
        while m <= self.remaining_months {
            pv += semiannual_coupon * df;
            tw += (m as f64 / 12.0) * semiannual_coupon * df;
            m += 6;
            df *= v_step;
        }
        let df_maturity =
            actuarial_math::common::det_math::pow(base, -(self.remaining_months as f64));
        pv += self.par_value * df_maturity;
        tw += (self.remaining_months as f64 / 12.0) * self.par_value * df_maturity;
        if pv > 0.0 { tw / pv } else { 0.0 }
    }

    /// Market value with an explicit credit spread added to the discount rate.
    fn market_value_with_spread(&self, curve: &YieldCurve, spread: f64) -> f64 {
        if self.remaining_months == 0 {
            return self.par_value;
        }

        let market_rate = curve.rate_at(self.remaining_months) + spread;
        // Monthly discount rate from annual
        let monthly_rate = actuarial_math::common::det_math::compound_monthly_rate(market_rate);
        let semiannual_coupon = self.semiannual_coupon();

        let mut pv = 0.0;
        // Coupon payments every 6 months
        let mut months_to_next_coupon = self.remaining_months % 6;
        if months_to_next_coupon == 0 {
            months_to_next_coupon = 6;
        }

        let mut m = months_to_next_coupon;
        while m <= self.remaining_months {
            let df = actuarial_math::common::det_math::pow(1.0 + monthly_rate, -(m as f64));
            pv += semiannual_coupon * df;
            m += 6;
        }

        // Par repayment at maturity
        let df_maturity = actuarial_math::common::det_math::pow(
            1.0 + monthly_rate,
            -(self.remaining_months as f64),
        );
        pv += self.par_value * df_maturity;

        pv
    }
}

/// Target allocation for reinvestment ladder.
#[derive(Debug, Clone)]
pub struct ReinvestmentAllocation {
    /// (tenor_months, weight) pairs. Weights should sum to 1.0.
    pub allocations: Vec<(u32, f64)>,
}

impl Default for ReinvestmentAllocation {
    /// Default insurance company allocation:
    /// 40% 5-year, 30% 10-year, 20% 2-year, 10% 30-year.
    fn default() -> Self {
        Self {
            allocations: vec![
                (60, 0.40),  // 5-year
                (120, 0.30), // 10-year
                (24, 0.20),  // 2-year
                (360, 0.10), // 30-year
            ],
        }
    }
}

/// Bond portfolio asset model implementing the [`AssetModel`] trait.
///
/// Manages a portfolio of bonds with semiannual coupons, handles maturity,
/// reinvestment, and liquidation, and marks to market using the yield curve.
///
/// When `credit_spreads` is set, reinvestment purchases bonds at
/// `risk_free + spread` and market value uses spread-adjusted discount rates.
/// When `None`, behavior is unchanged (Treasury-only pricing).
pub struct BondPortfolioAssetModel {
    /// Target allocation for reinvesting cash.
    pub reinvestment_allocation: ReinvestmentAllocation,
    /// Minimum cash threshold before reinvestment triggers.
    pub reinvestment_threshold: f64,
    /// Credit spreads by rating and asset class, grading from current to ultimate.
    /// When `None`, bonds are priced at Treasury rates only.
    pub credit_spreads: Option<GradedCreditSpreads>,
    /// Default rating for new bonds purchased via reinvestment.
    pub reinvestment_rating: String,
    /// Default asset class for new bonds purchased via reinvestment.
    pub reinvestment_asset_class: String,
    /// Reinvestment strategy (overrides reinvestment_threshold and allocation when set).
    pub strategy: Option<ReinvestmentStrategy>,
    /// Asset-class registry for class-dimensioned allocation buckets
    /// (reinvest-asset-classes R2). Looked up by `AllocationBucket.class`;
    /// empty for legacy / R1-shaped configs.
    pub asset_classes: BTreeMap<String, AssetClassSpec>,
    /// AG 53 PHNY thresholds for purchase-time re-evaluation under spliced
    /// spreads (reinvest-scenario-yields R3). Regulatory defaults unless
    /// overridden via `ReinvestmentConfig.phny`.
    pub phny_thresholds: PhnyThresholds,
    /// Market-value forced-sale configuration (reinvest-liquidation R5).
    /// `None` (default) = the legacy par-sale arm, byte-identical.
    pub liquidation: Option<LiquidationConfig>,
    /// Dynamic allocation layer (reinvest-dynamic-strategy R6). `None`
    /// (default) = the strategy's own ladder, byte-identical.
    pub dynamic: Option<DynamicStrategyConfig>,
}

/// A copy of `curve` with the single node at `tenor_months` moved by `delta`,
/// every other node bit-identical and the source untouched (spec
/// `asset-key-rate-duration` REQ-702).
///
/// Used by `key_rate_durations_from_cache` (`duration_report` / `DurationGapsResolved`);
/// the KRD reinvestment optimizer (`krd_optimizer.rs`) instead uses unified par-to-spot
/// bootstrapping via `SpotCurveJacobian` so asset and liability shocks align.
fn shift_curve_node(curve: &YieldCurve, tenor_months: u32, delta: f64) -> YieldCurve {
    YieldCurve::new(
        curve
            .tenors()
            .iter()
            .map(|&(t, r)| {
                if t == tenor_months {
                    (t, r + delta)
                } else {
                    (t, r)
                }
            })
            .collect(),
    )
}

impl BondPortfolioAssetModel {
    /// Create a new bond portfolio model with default reinvestment allocation.
    pub fn new() -> Self {
        Self {
            reinvestment_allocation: ReinvestmentAllocation::default(),
            reinvestment_threshold: 1_000.0,
            credit_spreads: None,
            reinvestment_rating: "1".to_string(),
            reinvestment_asset_class: "Corporate".to_string(),
            strategy: None,
            asset_classes: BTreeMap::new(),
            phny_thresholds: PhnyThresholds::default(),
            liquidation: None,
            dynamic: None,
        }
    }

    /// Configure the dynamic allocation layer (reinvest-dynamic-strategy R6).
    pub fn with_dynamic(mut self, cfg: DynamicStrategyConfig) -> Self {
        self.dynamic = Some(cfg);
        self
    }

    /// Configure market-value forced sales (reinvest-liquidation R5).
    pub fn with_liquidation(mut self, cfg: LiquidationConfig) -> Self {
        self.liquidation = Some(cfg);
        self
    }

    /// Override the AG 53 PHNY thresholds used for purchase-time
    /// re-evaluation (reinvest-scenario-yields R3).
    pub fn with_phny_thresholds(mut self, thresholds: PhnyThresholds) -> Self {
        self.phny_thresholds = thresholds;
        self
    }

    /// Attach the asset-class registry consumed by class-dimensioned
    /// allocation buckets (reinvest-asset-classes R2).
    pub fn with_asset_classes(mut self, asset_classes: BTreeMap<String, AssetClassSpec>) -> Self {
        self.asset_classes = asset_classes;
        self
    }

    /// Attach graded credit spreads to this asset model.
    pub fn with_credit_spreads(mut self, spreads: GradedCreditSpreads) -> Self {
        self.credit_spreads = Some(spreads);
        self
    }

    /// Set the default rating for reinvestment purchases.
    pub fn with_reinvestment_rating(mut self, rating: &str) -> Self {
        self.reinvestment_rating = rating.to_string();
        self
    }

    /// Set the default asset class for reinvestment purchases.
    pub fn with_reinvestment_asset_class(mut self, asset_class: &str) -> Self {
        self.reinvestment_asset_class = asset_class.to_string();
        self
    }

    /// Set a reinvestment strategy (overrides threshold and allocation).
    pub fn with_strategy(mut self, strategy: ReinvestmentStrategy) -> Self {
        self.reinvestment_rating = strategy.purchase_rating.clone();
        self.reinvestment_asset_class = strategy.purchase_asset_class.clone();
        self.strategy = Some(strategy);
        self
    }

    /// Build an initial laddered bond portfolio from a target allocation and yield curve.
    ///
    /// Purchases bonds at par (coupon = yield curve rate + spread for that tenor)
    /// to fill the target allocation.
    pub fn build_initial_portfolio(
        total_investment: f64,
        allocation: &ReinvestmentAllocation,
        curve: &YieldCurve,
    ) -> Vec<BondHolding> {
        Self::build_initial_portfolio_with_spreads(
            total_investment,
            allocation,
            curve,
            None,
            "1",
            "Corporate",
        )
    }

    /// Build an initial portfolio with credit-spread-adjusted coupons.
    pub fn build_initial_portfolio_with_spreads(
        total_investment: f64,
        allocation: &ReinvestmentAllocation,
        curve: &YieldCurve,
        spreads: Option<&GradedCreditSpreads>,
        rating: &str,
        asset_class: &str,
    ) -> Vec<BondHolding> {
        allocation
            .allocations
            .iter()
            .map(|&(tenor, weight)| {
                let par = total_investment * weight;
                let base_rate = curve.rate_at(tenor);
                let spread = spreads
                    .map(|s| s.spread(rating, asset_class, tenor, 0))
                    .unwrap_or(0.0);
                let coupon_rate = base_rate + spread;
                BondHolding {
                    // Initial laddered allocation — no CUSIP yet, so the
                    // holding stays unaddressed for audit selection.
                    holding_id: String::new(),
                    par_value: par,
                    coupon_rate,
                    remaining_months: tenor,
                    purchase_yield: coupon_rate,
                    rating: rating.to_string(),
                    asset_class: asset_class.to_string(),
                    purchase_spread: spread,
                    purchase_month: 0,
                    default_charge: 0.0,
                    expense_charge: 0.0,
                    reset_interval_months: None,
                    pik_fraction: 0.0,
                    pik_rate_trigger: None,
                }
            })
            .collect()
    }

    /// Buy new bonds with available cash.
    ///
    /// When a [`ReinvestmentStrategy`] is set, purchases follow
    /// `strategy.allocation` (tenor × weight × class) — the reinvest-asset-classes
    /// R2 defect fix (REQ-115): previously the configured allocation was never
    /// consumed and the legacy ladder always applied. Class-dimensioned buckets
    /// price at `curve + AssetClassSpec::entry_spread_at(tenor)` and record the
    /// AG 53 charges; legacy buckets keep credit-spread-table pricing exactly.
    /// Without a strategy, the legacy `reinvestment_allocation` walk is
    /// unchanged (NFR-001).
    fn reinvest(
        &self,
        portfolio: &mut AssetPortfolio,
        available_cash: f64,
        curve: &YieldCurve,
        projection_month: u32,
        economic_data: &MonthlyEconomicData,
    ) {
        if let Some(ref strategy) = self.strategy {
            // Spread-beta splicing delta (reinvest-scenario-yields R3):
            // S_t − S_0 of the public-credit series; 0 on the first month
            // and on static-spread paths, where beta is harmlessly inert.
            let spread_delta = economic_data.credit_spread
                - portfolio
                    .spread_baseline
                    .unwrap_or(economic_data.credit_spread);
            // Effective ladder: `krd_immunization` (mutually exclusive with
            // `duration_targeting`) > rules > default; selection changes are
            // recorded once via the portfolio-event channel (including every
            // `krd_opt ↔ krd_fallback(...)` flip, REQ-602).
            let (allocation, source) = self.resolve_reinvestment_allocation(
                strategy,
                portfolio,
                available_cash,
                curve,
                economic_data,
                spread_delta,
                projection_month,
            );
            if self.dynamic.is_some()
                && portfolio.allocation_source.as_deref() != Some(source.as_ref())
            {
                let new = source.into_owned();
                let old = portfolio
                    .allocation_source
                    .take()
                    .unwrap_or_else(|| "default".to_string());
                portfolio
                    .dynamic_events
                    .push((projection_month, old, new.clone()));
                portfolio.allocation_source = Some(new);
            }
            for bucket in allocation.iter() {
                let par = available_cash * bucket.weight;
                if par < 1.0 {
                    continue;
                }
                let tenor = bucket.tenor_months;
                let base_rate = curve.rate_at(tenor);
                // Class bucket → registry pricing + AG 53 charges; legacy
                // bucket → strategy rating/class via the spread table. A
                // class name missing from the registry cannot occur on the
                // engine path (ReinvestmentConfig::validate rejects it);
                // defensively treated as a legacy bucket.
                let spec = bucket
                    .class
                    .as_deref()
                    .and_then(|name| self.asset_classes.get(name).map(|s| (name, s)));
                let (spread, rating, asset_class, default_charge, expense_charge) = match spec {
                    Some((name, spec)) => {
                        let spliced = spec.spliced_spread_at(tenor, spread_delta);
                        // Purchase-time PHNY under the spliced spread
                        // (reinvest-scenario-yields R3, REQ-220): first
                        // crossing per (class, tenor) per portfolio.
                        let net_spread = spliced - spec.default_charge() - spec.investment_expense;
                        let crossing = if spec.equity_like {
                            let net_yield = base_rate + net_spread;
                            (net_yield > self.phny_thresholds.net_yield_max).then_some((
                                PhnyMeasure::NetYield,
                                net_yield,
                                self.phny_thresholds.net_yield_max,
                            ))
                        } else {
                            (net_spread > self.phny_thresholds.net_spread_max).then_some((
                                PhnyMeasure::NetSpread,
                                net_spread,
                                self.phny_thresholds.net_spread_max,
                            ))
                        };
                        if let Some((measure, value, threshold)) = crossing {
                            let already = portfolio
                                .phny_events
                                .iter()
                                .any(|e| e.class == *name && e.tenor_months == tenor);
                            if !already {
                                portfolio.phny_events.push(PhnyPurchaseEvent {
                                    class: name.to_string(),
                                    tenor_months: tenor,
                                    month: projection_month,
                                    measure,
                                    value,
                                    threshold,
                                });
                            }
                        }
                        // R4 structure routing (REQ-340): amortizing
                        // purchases create a parameterized MbsHolding and
                        // skip the BondHolding push below; floating
                        // purchases re-base the coupon off the reference
                        // (short) rate with the spliced spread as the
                        // locked margin.
                        if let CashFlowStructure::Amortizing {
                            prepayment,
                            ramp_months,
                            recovery_lag_months,
                            max_cdr,
                        } = &spec.structure
                        {
                            // DefaultModel DERIVED from the AG 53 fields —
                            // single source of default cost (REQ-330/331).
                            let default_model = (spec.p_default > 0.0).then(|| {
                                let d = DefaultModel::default();
                                DefaultModel {
                                    base_cdr: spec.p_default,
                                    loss_severity: 1.0 - spec.recovery,
                                    ramp_months: ramp_months.unwrap_or(d.ramp_months),
                                    recovery_lag_months: recovery_lag_months
                                        .unwrap_or(d.recovery_lag_months),
                                    max_cdr: max_cdr.unwrap_or(d.max_cdr),
                                }
                            });
                            let mut m = MbsHolding::new(
                                par,
                                par,
                                base_rate + spliced,
                                tenor,
                                tenor,
                                &spec.rating,
                                name,
                            );
                            m.holding_id = format!("reinvest-{name}-{tenor}m-mo{projection_month}");
                            m.prepayment_model = prepayment.clone();
                            m.default_model = default_model;
                            m.projection_month = projection_month;
                            m.purchase_spread = spliced;
                            m.purchase_month = projection_month;
                            // Double-count guard (REQ-331): default cost is
                            // in the CDR/LGD cash flows, not the earned-rate
                            // netting.
                            m.default_charge = 0.0;
                            m.expense_charge = spec.investment_expense;
                            portfolio.mbs.push(m);
                            continue;
                        }
                        (
                            spliced,
                            spec.rating.clone(),
                            name.to_string(),
                            spec.default_charge(),
                            spec.investment_expense,
                        )
                    }
                    None => (
                        self.lookup_spread(
                            &self.reinvestment_rating,
                            &self.reinvestment_asset_class,
                            tenor,
                            projection_month,
                        ),
                        self.reinvestment_rating.clone(),
                        self.reinvestment_asset_class.clone(),
                        0.0,
                        0.0,
                    ),
                };
                // R4: floating purchases price off the reference (short)
                // rate — the index floats, the margin (spliced spread) is
                // locked at purchase (REQ-311). PIK fields stamp from the
                // class config for Bullet/Floating (REQ-322).
                let class_spec = bucket
                    .class
                    .as_deref()
                    .and_then(|n| self.asset_classes.get(n));
                let float_interval = match class_spec.map(|s| &s.structure) {
                    Some(CashFlowStructure::Floating {
                        reset_interval_months,
                    }) => Some(*reset_interval_months),
                    _ => None,
                };
                let coupon_base = if float_interval.is_some() {
                    economic_data.risk_free_rate
                } else {
                    base_rate
                };
                let (pik_fraction, pik_rate_trigger) = class_spec
                    .and_then(|s| s.pik.as_ref())
                    .map(|p| (p.fraction, p.rate_trigger))
                    .unwrap_or((0.0, None));
                portfolio.bonds.push(BondHolding {
                    holding_id: format!("reinvest-{asset_class}-{tenor}m-mo{projection_month}"),
                    par_value: par,
                    coupon_rate: coupon_base + spread,
                    remaining_months: tenor,
                    purchase_yield: coupon_base + spread,
                    rating,
                    asset_class,
                    purchase_spread: spread,
                    purchase_month: projection_month,
                    default_charge,
                    expense_charge,
                    reset_interval_months: float_interval,
                    pik_fraction,
                    pik_rate_trigger,
                });
            }
        } else {
            for &(tenor, weight) in &self.reinvestment_allocation.allocations {
                let par = available_cash * weight;
                if par < 1.0 {
                    continue;
                }
                let base_rate = curve.rate_at(tenor);
                let spread = self.lookup_spread(
                    &self.reinvestment_rating,
                    &self.reinvestment_asset_class,
                    tenor,
                    projection_month,
                );
                let coupon_rate = base_rate + spread;
                portfolio.bonds.push(BondHolding {
                    // Reinvested bonds from month-end cash don't carry a
                    // CUSIP — they're synthetic ladder buckets, not lot-
                    // tracked. Tag them with a deterministic id so the
                    // audit trace can still select them if the user cares.
                    holding_id: format!(
                        "reinvest-{}-{}m-mo{}",
                        self.reinvestment_asset_class, tenor, projection_month
                    ),
                    par_value: par,
                    coupon_rate,
                    remaining_months: tenor,
                    purchase_yield: coupon_rate,
                    rating: self.reinvestment_rating.clone(),
                    asset_class: self.reinvestment_asset_class.clone(),
                    purchase_spread: spread,
                    purchase_month: projection_month,
                    default_charge: 0.0,
                    expense_charge: 0.0,
                    reset_interval_months: None,
                    pik_fraction: 0.0,
                    pik_rate_trigger: None,
                });
            }
        }
        portfolio.cash -= available_cash;
        // Book value stays the same (cash → bonds at par)
    }

    /// MV-weighted asset duration in years (reinvest-dynamic-strategy R6,
    /// REQ-523): bond-exact Macaulay (same CF walk as valuation) + an MBS
    /// WAL approximation (half the remaining term — level amortization),
    /// weighted by market value. Computed only under `dynamic` config.
    /// Market-value-weighted **par-shift effective duration** of the portfolio
    /// (spec `asset-effective-duration` REQ-601):
    /// `(Σ MV(−Δy) − Σ MV(+Δy)) / (2·Δy·Σ MV(0))`.
    ///
    /// The shifted legs adjust the **spread**, not the curve. Every holding
    /// discounts at `curve.rate_at(remaining) + spread` — one rate — so
    /// `spread ± Δy` is arithmetically the same as raising every tenor by `Δy`
    /// (REQ-602, tested). That identity is why this needs no shifted-curve
    /// clone and no new valuation path: bonds revalue, they do not re-project,
    /// which is what makes the asset side cheap where the liability side was
    /// not.
    ///
    /// Because a holding's cash flows are fixed, this equals its **modified**
    /// duration up to `O(Δy²)`. That asymmetry against the liability side —
    /// whose cash flows do respond — is deliberate (D-2): the comparison is
    /// the liability's total rate sensitivity against the assets' pure
    /// discount sensitivity, which is the gap a hedge closes.
    fn asset_effective_duration(
        &self,
        portfolio: &AssetPortfolio,
        curve: &YieldCurve,
        month: u32,
        dy: f64,
    ) -> f64 {
        let mut mv_base = 0.0;
        let mut mv_down = 0.0;
        let mut mv_up = 0.0;
        for b in &portfolio.bonds {
            let spread = self.valuation_spread(
                &b.rating,
                &b.asset_class,
                b.remaining_months,
                month,
                b.purchase_spread,
            );
            mv_base += b.market_value_with_spread(curve, spread);
            mv_down += b.market_value_with_spread(curve, spread - dy);
            mv_up += b.market_value_with_spread(curve, spread + dy);
        }
        for m in &portfolio.mbs {
            let spread = self.valuation_spread(
                &m.rating,
                &m.asset_class,
                m.remaining_months,
                month,
                m.purchase_spread,
            );
            let rate = curve.rate_at(m.remaining_months) + spread;
            // Base-PSA cash flows are independent of the discount rate: project
            // once per MBS and discount at all 3 rates.
            let cfs = m.project_base_cash_flows();
            mv_base += MbsHolding::discount_cash_flows(&cfs, rate);
            mv_down += MbsHolding::discount_cash_flows(&cfs, rate - dy);
            mv_up += MbsHolding::discount_cash_flows(&cfs, rate + dy);
        }
        if mv_base > 0.0 && dy > 0.0 {
            (mv_down - mv_up) / (2.0 * dy * mv_base)
        } else {
            0.0
        }
    }

    #[cfg(test)]
    fn asset_key_rate_durations(
        &self,
        portfolio: &AssetPortfolio,
        curve: &YieldCurve,
        month: u32,
        dy: f64,
    ) -> Vec<(u32, f64)> {
        let bond_spreads: Vec<f64> = portfolio
            .bonds
            .iter()
            .map(|b| {
                self.valuation_spread(
                    &b.rating,
                    &b.asset_class,
                    b.remaining_months,
                    month,
                    b.purchase_spread,
                )
            })
            .collect();
        let mbs_cache: Vec<(f64, Vec<f64>)> = portfolio
            .mbs
            .iter()
            .map(|m| {
                let spread = self.valuation_spread(
                    &m.rating,
                    &m.asset_class,
                    m.remaining_months,
                    month,
                    m.purchase_spread,
                );
                (spread, m.project_base_cash_flows())
            })
            .collect();

        let base_bonds: f64 = portfolio
            .bonds
            .iter()
            .zip(&bond_spreads)
            .map(|(b, &sp)| b.market_value_with_spread(curve, sp))
            .sum();
        let base_mbs: f64 = portfolio
            .mbs
            .iter()
            .zip(&mbs_cache)
            .map(|(m, (sp, cfs))| {
                MbsHolding::discount_cash_flows(cfs, curve.rate_at(m.remaining_months) + *sp)
            })
            .sum();
        let base = base_bonds + base_mbs;
        if base <= 0.0 || dy <= 0.0 {
            return Vec::new();
        }
        Self::key_rate_durations_from_cache(portfolio, curve, dy, base, &bond_spreads, &mbs_cache)
    }

    /// Compute key-rate durations using precomputed spreads and MBS cash flows,
    /// repricing only holdings whose `remaining_months` lies in the shifted
    /// node's interpolation support (`delta_mv == 0` outside it).
    fn key_rate_durations_from_cache(
        portfolio: &AssetPortfolio,
        curve: &YieldCurve,
        dy: f64,
        base: f64,
        bond_spreads: &[f64],
        mbs_cache: &[(f64, Vec<f64>)],
    ) -> Vec<(u32, f64)> {
        let tenors = curve.tenors();
        let last = tenors.len().saturating_sub(1);
        tenors
            .iter()
            .enumerate()
            .map(|(idx, &(tenor, _))| {
                let low_bound = if idx == 0 { 0 } else { tenors[idx - 1].0 };
                let high_bound = if idx == last {
                    u32::MAX
                } else {
                    tenors[idx + 1].0
                };
                let affected = |rem: u32| -> bool {
                    if tenors.len() <= 1 {
                        true
                    } else if idx == 0 {
                        rem < high_bound
                    } else if idx == last {
                        rem > low_bound
                    } else {
                        rem > low_bound && rem < high_bound
                    }
                };
                let down_curve = shift_curve_node(curve, tenor, -dy);
                let up_curve = shift_curve_node(curve, tenor, dy);
                let mut delta = 0.0;
                for (b, &sp) in portfolio.bonds.iter().zip(bond_spreads) {
                    if affected(b.remaining_months) {
                        delta += b.market_value_with_spread(&down_curve, sp)
                            - b.market_value_with_spread(&up_curve, sp);
                    }
                }
                for (m, (sp, cfs)) in portfolio.mbs.iter().zip(mbs_cache) {
                    if affected(m.remaining_months) {
                        let d_mv = MbsHolding::discount_cash_flows(
                            cfs,
                            down_curve.rate_at(m.remaining_months) + *sp,
                        );
                        let u_mv = MbsHolding::discount_cash_flows(
                            cfs,
                            up_curve.rate_at(m.remaining_months) + *sp,
                        );
                        delta += d_mv - u_mv;
                    }
                }
                (tenor, delta / (2.0 * dy * base))
            })
            .collect()
    }

    fn asset_duration(&self, portfolio: &AssetPortfolio, curve: &YieldCurve, month: u32) -> f64 {
        let mut mv_total = 0.0;
        let mut weighted = 0.0;
        for b in &portfolio.bonds {
            let spread = self.valuation_spread(
                &b.rating,
                &b.asset_class,
                b.remaining_months,
                month,
                b.purchase_spread,
            );
            let mv = b.market_value_with_spread(curve, spread);
            weighted += mv * b.macaulay_duration(curve, spread);
            mv_total += mv;
        }
        for m in &portfolio.mbs {
            let spread = self.valuation_spread(
                &m.rating,
                &m.asset_class,
                m.remaining_months,
                month,
                m.purchase_spread,
            );
            let mv = m.approximate_market_value(curve.rate_at(m.remaining_months) + spread);
            // WAL approximation for level-amortizing pools: half the
            // remaining term (documented v1; refinable).
            weighted += mv * (m.remaining_months as f64 / 24.0);
            mv_total += mv;
        }
        if mv_total > 0.0 {
            weighted / mv_total
        } else {
            0.0
        }
    }

    /// Resolve the effective purchase ladder for this block-month, invoking
    /// `krd_immunization` when configured (recording monthly `krd_opt_events`
    /// and `"krd_opt" ↔ "krd_fallback(<code>)"` labels) or falling through
    /// with zero allocation (`Cow::Borrowed`) to [`Self::effective_allocation`].
    #[allow(clippy::too_many_arguments)]
    fn resolve_reinvestment_allocation<'a>(
        &'a self,
        strategy: &'a ReinvestmentStrategy,
        portfolio: &mut AssetPortfolio,
        available_cash: f64,
        curve: &YieldCurve,
        economic_data: &MonthlyEconomicData,
        spread_delta: f64,
        projection_month: u32,
    ) -> (Cow<'a, [AllocationBucket]>, Cow<'a, str>) {
        if let Some(krd_cfg) = self
            .dynamic
            .as_ref()
            .and_then(|d| d.krd_immunization.as_ref())
        {
            let outcome = optimize_krd_reinvestment(&KrdOptimizeInput {
                config: krd_cfg,
                strategy,
                asset_classes: &self.asset_classes,
                credit_spreads: self.credit_spreads.as_ref(),
                portfolio,
                published_krd: portfolio.liability_key_rate.as_deref(),
                available_cash,
                curve,
                economic_data,
                spread_delta,
                projection_month,
            });
            match outcome {
                KrdOptimizeOutcome::Optimized { buckets, event, .. } => {
                    portfolio.krd_opt_events.push(event);
                    return (Cow::Owned(buckets), Cow::Borrowed("krd_opt"));
                }
                KrdOptimizeOutcome::PreFirstFiring => {
                    let (fallback_alloc, fallback_src) =
                        self.effective_allocation(strategy, portfolio, curve, economic_data);
                    portfolio
                        .krd_opt_events
                        .push(KrdOptimizationEvent::PreFirstFiring {
                            month: projection_month,
                            fallback_source: fallback_src.to_string(),
                        });
                    return (Cow::Borrowed(fallback_alloc), fallback_src);
                }
                KrdOptimizeOutcome::Fallback { reason } => {
                    let (fallback_alloc, fallback_src) =
                        self.effective_allocation(strategy, portfolio, curve, economic_data);
                    let label = format!("krd_fallback({})", reason.code());
                    portfolio
                        .krd_opt_events
                        .push(KrdOptimizationEvent::Fallback {
                            month: projection_month,
                            reason,
                            fallback_source: fallback_src.to_string(),
                        });
                    return (Cow::Borrowed(fallback_alloc), Cow::Owned(label));
                }
            }
        }
        let (alloc, src) = self.effective_allocation(strategy, portfolio, curve, economic_data);
        (Cow::Borrowed(alloc), src)
    }

    /// Resolve the effective purchase ladder for this block-month
    /// (reinvest-dynamic-strategy R6, REQ-530). Precedence: duration
    /// targeting > rules (first match) > the strategy's default ladder.
    fn effective_allocation<'a>(
        &'a self,
        strategy: &'a ReinvestmentStrategy,
        portfolio: &AssetPortfolio,
        curve: &YieldCurve,
        economic_data: &MonthlyEconomicData,
    ) -> (&'a [AllocationBucket], Cow<'a, str>) {
        let Some(dynamic) = &self.dynamic else {
            return (&strategy.allocation, Cow::Borrowed("default"));
        };
        // Duration targeting only with a real liability duration — before
        // the first best-estimate firing the asset duration is the proxy,
        // the gap is structurally zero, and no tilt occurs (REQ-522).
        if let (Some(dt), Some(liability)) =
            (&dynamic.duration_targeting, portfolio.liability_duration)
        {
            // asset-effective-duration REQ-606: both sides move together. The
            // shift comes from the liability block, which REQ-605 guarantees is
            // present under `Effective`, so the two legs are the same size —
            // comparing a 10 bp liability sensitivity against a 25 bp asset one
            // would be a silent scaling error.
            let asset = match dt.statistic {
                DurationStatistic::Macaulay => {
                    self.asset_duration(portfolio, curve, economic_data.month)
                }
                DurationStatistic::Effective => {
                    let dy = dt
                        .stochastic
                        .as_ref()
                        .and_then(|s| s.effective.as_ref())
                        .map_or(0.001, |e| e.dy());
                    self.asset_effective_duration(portfolio, curve, economic_data.month, dy)
                }
            };
            // `liability` is whichever measure the firing wrote back, which the
            // orchestrator selects from the same `statistic` — the two cannot
            // disagree about which pair is being compared.
            let gap = liability - asset;
            if gap > dt.band {
                return (&dt.lengthen, Cow::Borrowed("duration_lengthen"));
            }
            if gap < -dt.band {
                return (&dt.shorten, Cow::Borrowed("duration_shorten"));
            }
        }
        for rule in &dynamic.rules {
            let value = match rule.when.metric {
                TriggerMetric::RateLevel => economic_data.risk_free_rate,
                TriggerMetric::CurveSlope => curve.rate_at(120) - curve.rate_at(12),
                TriggerMetric::SpreadWidth => {
                    economic_data.credit_spread
                        - portfolio
                            .spread_baseline
                            .unwrap_or(economic_data.credit_spread)
                }
            };
            let hit = match rule.when.op {
                TriggerOp::Gt => value > rule.when.threshold,
                TriggerOp::Lt => value < rule.when.threshold,
            };
            if hit {
                return (&rule.allocation, Cow::Owned(format!("rule:{}", rule.name)));
            }
        }
        (&strategy.allocation, Cow::Borrowed("default"))
    }

    /// Valuation spread for a holding — the shared R2/R4/R5 chain
    /// (REQ-135 / REQ-332 / REQ-410): a genuine table curve wins (graded);
    /// a registry-class holding without one values at its recorded purchase
    /// spread; everything else keeps the exact legacy chain (the table's
    /// default_spread fallback, or 0.0 with no table).
    fn valuation_spread(
        &self,
        rating: &str,
        asset_class: &str,
        tenor_months: u32,
        month: u32,
        purchase_spread: f64,
    ) -> f64 {
        let Some(cs) = self.credit_spreads.as_ref() else {
            return if self.asset_classes.contains_key(asset_class) {
                purchase_spread
            } else {
                0.0
            };
        };
        if let Some(spread) = cs.try_spread(rating, asset_class, tenor_months, month) {
            return spread;
        }
        if self.asset_classes.contains_key(asset_class) {
            purchase_spread
        } else {
            cs.spread(rating, asset_class, tenor_months, month)
        }
    }

    /// Credit-spread-table lookup for legacy-priced purchases (0.0 when no
    /// table is loaded — pre-R2 behavior).
    fn lookup_spread(
        &self,
        rating: &str,
        asset_class: &str,
        tenor: u32,
        projection_month: u32,
    ) -> f64 {
        self.credit_spreads
            .as_ref()
            .map(|s| s.spread(rating, asset_class, tenor, projection_month))
            .unwrap_or(0.0)
    }

    /// Forced sales until cash >= 0 (reinvest-liquidation R5).
    ///
    /// Unconfigured (`liquidation: None`) or curve-less months use the
    /// legacy par-sale arm verbatim (byte-identical, NFR-001). Configured
    /// months execute at market value with the chosen priority, partial
    /// marginal sales, the BMA liquidity-tier filter, and SaleEvent /
    /// shortfall recording. Amortizing (MBS) holdings are never candidates
    /// (the R4 boundary — they self-liquidate via amortization).
    #[cfg(test)]
    fn liquidate(&self, portfolio: &mut AssetPortfolio, economic_data: &MonthlyEconomicData) {
        let mut dummy_slots = Vec::new();
        self.liquidate_inner(portfolio, economic_data, None, &mut dummy_slots);
    }

    fn liquidate_inner(
        &self,
        portfolio: &mut AssetPortfolio,
        economic_data: &MonthlyEconomicData,
        mut tel: Option<&mut Phase3AssetTelemetry>,
        bond_slots: &mut Vec<usize>,
    ) {
        let (Some(cfg), Some(curve)) = (
            self.liquidation.as_ref(),
            economic_data.yield_curve.as_ref(),
        ) else {
            // Legacy arm (verbatim): shortest-maturity whole bonds at par.
            // Drain sold prefix once (`O(B)`) instead of `remove(0)` (`O(B²)`).
            if tel.is_some() {
                let n = portfolio.bonds.len();
                let mut perm: Vec<usize> = (0..n).collect();
                perm.sort_by_key(|&i| portfolio.bonds[i].remaining_months);
                let mut old_bonds = std::mem::take(&mut portfolio.bonds)
                    .into_iter()
                    .map(Some)
                    .collect::<Vec<_>>();
                portfolio.bonds = perm.iter().filter_map(|&i| old_bonds[i].take()).collect();
                let reordered_slots: Vec<usize> = perm.iter().map(|&i| bond_slots[i]).collect();
                *bond_slots = reordered_slots;
            } else {
                portfolio.bonds.sort_by_key(|b| b.remaining_months);
            }
            let mut sold = 0usize;
            while portfolio.cash < 0.0 && sold < portfolio.bonds.len() {
                let par = portfolio.bonds[sold].par_value;
                portfolio.cash += par;
                portfolio.book_value -= par;
                if let Some(t) = tel.as_deref_mut() {
                    let slot = bond_slots[sold];
                    t.bonds[slot].sale_par += par;
                    t.bonds[slot].sale_book += par;
                    t.bonds[slot].sale_proceeds += par;
                    t.bonds[slot].closing_par = 0.0;
                    t.bonds[slot].forced_sale = true;
                    t.sale_proceeds += par;
                    t.forced_sales_count += 1;
                }
                sold += 1;
            }
            if sold > 0 {
                portfolio.bonds.drain(..sold);
                if tel.is_some() {
                    bond_slots.drain(..sold);
                }
            }
            return;
        };

        let month = economic_data.month;
        // Candidate filter (REQ-440): stress-unsellable registry classes
        // are excluded from forced sales (BMA SBA).
        let unsellable_class = |asset_class: &str| -> bool {
            cfg.enforce_liquidity_tiers
                && self
                    .asset_classes
                    .get(asset_class)
                    .map(|s| s.liquidity_tier == LiquidityTier::StressUnsellable)
                    .unwrap_or(false)
        };
        // Price every candidate once with the shared valuation chain.
        let mut priced: Vec<(usize, f64)> = portfolio
            .bonds
            .iter()
            .enumerate()
            .filter(|(_, b)| !unsellable_class(&b.asset_class))
            .map(|(i, b)| {
                let spread = self.valuation_spread(
                    &b.rating,
                    &b.asset_class,
                    b.remaining_months,
                    month,
                    b.purchase_spread,
                );
                (i, b.market_value_with_spread(curve, spread))
            })
            .collect();

        // Execute one (possibly fractional) sale at market value.
        fn sell(
            portfolio: &mut AssetPortfolio,
            month: u32,
            idx: usize,
            mv: f64,
            fraction: f64,
            tel: &mut Option<&mut Phase3AssetTelemetry>,
            bond_slots: &[usize],
        ) {
            let b = &mut portfolio.bonds[idx];
            let proceeds = mv * fraction;
            let book_sold = b.par_value * fraction;
            let realized_gl = proceeds - book_sold;
            b.par_value -= book_sold;
            let event = SaleEvent {
                month,
                holding_id: b.holding_id.clone(),
                asset_class: b.asset_class.clone(),
                par_sold: book_sold,
                book_sold,
                proceeds,
                realized_gl,
            };
            portfolio.cash += proceeds;
            portfolio.book_value -= book_sold;
            portfolio.sale_events.push(event);
            if let Some(t) = tel.as_deref_mut() {
                let slot = bond_slots[idx];
                t.bonds[slot].sale_par += book_sold;
                t.bonds[slot].sale_book += book_sold;
                t.bonds[slot].sale_proceeds += proceeds;
                t.bonds[slot].realized_gl += realized_gl;
                t.bonds[slot].forced_sale = true;
                t.sale_proceeds += proceeds;
                t.forced_sales_count += 1;
            }
        }

        match cfg.priority {
            SalePriority::DurationPreserving => {
                // Pro-rata (REQ-422): the same fraction of every sellable
                // holding — composition preserved exactly; clamped to a
                // full sale when the shortfall exceeds total sellable MV.
                let total_mv: f64 = priced.iter().map(|(_, mv)| mv).sum();
                if total_mv > 0.0 && portfolio.cash < 0.0 {
                    let fraction = ((-portfolio.cash) / total_mv).min(1.0);
                    for &(idx, mv) in &priced {
                        sell(portfolio, month, idx, mv, fraction, &mut tel, bond_slots);
                    }
                }
            }
            ordered => {
                // Whole-then-partial walk (REQ-411/420/421): whole holdings
                // in priority order, then the marginal fraction landing
                // cash at exactly zero.
                match ordered {
                    SalePriority::ShortestMaturity => {
                        priced.sort_by_key(|&(idx, _)| portfolio.bonds[idx].remaining_months)
                    }
                    SalePriority::SmallestUnrealizedLoss => priced.sort_by(|a, b| {
                        let gl = |&(idx, mv): &(usize, f64)| mv - portfolio.bonds[idx].par_value;
                        gl(b).total_cmp(&gl(a))
                    }),
                    SalePriority::DurationPreserving => unreachable!(),
                }
                for &(idx, mv) in &priced {
                    if portfolio.cash >= 0.0 {
                        break;
                    }
                    if mv <= 0.0 {
                        continue;
                    }
                    let fraction = ((-portfolio.cash) / mv).min(1.0);
                    sell(portfolio, month, idx, mv, fraction, &mut tel, bond_slots);
                }
            }
        }
        // Fully sold holdings leave the portfolio.
        if let Some(t) = tel {
            let mut kept = Vec::with_capacity(bond_slots.len());
            for (pos, &slot) in bond_slots.iter().enumerate() {
                let rem = portfolio.bonds[pos].par_value;
                if rem > 0.01 {
                    kept.push(slot);
                } else {
                    t.bonds[slot].dust_writeoff += rem;
                    t.bonds[slot].closing_par = 0.0;
                }
            }
            *bond_slots = kept;
        }
        portfolio.bonds.retain(|b| b.par_value > 0.01);

        // Shortfall (REQ-441): the projection shows the stress, never errors.
        if portfolio.cash < 0.0 {
            let unsellable: f64 = portfolio
                .bonds
                .iter()
                .filter(|b| unsellable_class(&b.asset_class))
                .map(|b| b.par_value)
                .sum();
            portfolio
                .liquidation_shortfalls
                .push((month, -portfolio.cash, unsellable));
        }
    }
}

impl Default for BondPortfolioAssetModel {
    fn default() -> Self {
        Self::new()
    }
}

impl AssetModel for BondPortfolioAssetModel {
    fn gross_liability_immunization_mode(&self) -> Option<&'static str> {
        let dyn_cfg = self.dynamic.as_ref()?;
        if dyn_cfg.krd_immunization.is_some() {
            Some("reinvestment.dynamic.krd_immunization")
        } else if dyn_cfg.duration_targeting.is_some() {
            Some("reinvestment.dynamic.duration_targeting")
        } else {
            None
        }
    }

    /// REQ-608a: all three measures at the shift the liability side used, so
    /// the gap diagnostic compares like with like. Precomputes per-holding
    /// spreads, base market values, and MBS base cash flows ONCE and shares
    /// them across Macaulay, effective, and key-rate durations.
    fn duration_report(
        &self,
        portfolio: &AssetPortfolio,
        curve: &YieldCurve,
        month: u32,
        dy: f64,
    ) -> Option<crate::alm::asset_model::AssetDurationReport> {
        let mut bond_spreads = Vec::with_capacity(portfolio.bonds.len());
        let mut mv_base = 0.0;
        let mut mv_down = 0.0;
        let mut mv_up = 0.0;
        let mut mac_weighted = 0.0;

        for b in &portfolio.bonds {
            let spread = self.valuation_spread(
                &b.rating,
                &b.asset_class,
                b.remaining_months,
                month,
                b.purchase_spread,
            );
            bond_spreads.push(spread);
            let mv = b.market_value_with_spread(curve, spread);
            mv_base += mv;
            mac_weighted += mv * b.macaulay_duration(curve, spread);
            mv_down += b.market_value_with_spread(curve, spread - dy);
            mv_up += b.market_value_with_spread(curve, spread + dy);
        }

        let mut mbs_cache = Vec::with_capacity(portfolio.mbs.len());
        for m in &portfolio.mbs {
            let spread = self.valuation_spread(
                &m.rating,
                &m.asset_class,
                m.remaining_months,
                month,
                m.purchase_spread,
            );
            let cfs = m.project_base_cash_flows();
            let rate = curve.rate_at(m.remaining_months) + spread;
            let mv = MbsHolding::discount_cash_flows(&cfs, rate);
            mv_base += mv;
            mac_weighted += mv * (m.remaining_months as f64 / 24.0);
            mv_down += MbsHolding::discount_cash_flows(&cfs, rate - dy);
            mv_up += MbsHolding::discount_cash_flows(&cfs, rate + dy);
            mbs_cache.push((spread, cfs));
        }

        let macaulay = if mv_base > 0.0 {
            mac_weighted / mv_base
        } else {
            0.0
        };
        let effective = if mv_base > 0.0 && dy > 0.0 {
            (mv_down - mv_up) / (2.0 * dy * mv_base)
        } else {
            0.0
        };
        let key_rate = if mv_base > 0.0 && dy > 0.0 {
            Self::key_rate_durations_from_cache(
                portfolio,
                curve,
                dy,
                mv_base,
                &bond_spreads,
                &mbs_cache,
            )
        } else {
            Vec::new()
        };

        Some(crate::alm::asset_model::AssetDurationReport {
            macaulay,
            effective,
            key_rate,
        })
    }

    fn earned_rate(&self, portfolio: &AssetPortfolio, _economic_data: &MonthlyEconomicData) -> f64 {
        // Weighted-average coupon yield across bonds, MBS, and swap net income.
        // Policy loan income is deliberately EXCLUDED: loan interest is handled
        // by the two-pool crediting mechanism on the liability side. Including it
        // here would double-count and distort the credited rate.
        let bond_par: f64 = portfolio.bonds.iter().map(|b| b.par_value).sum();
        let mbs_bal: f64 = portfolio.mbs.iter().map(|m| m.current_balance).sum();
        let total = bond_par + mbs_bal;
        if total < 1e-10 {
            return 0.0;
        }
        // AG 53 (reinvest-asset-classes R2): each holding contributes its
        // NET yield — coupon less the default + expense charges recorded at
        // purchase. Legacy holdings carry zero charges, so their arithmetic
        // is unchanged (NFR-001).
        let bond_income: f64 = portfolio
            .bonds
            .iter()
            .map(|b| b.par_value * (b.coupon_rate - b.default_charge - b.expense_charge))
            .sum();
        // R4 (REQ-331): amortizing purchases net their expense charge here;
        // default cost is already in the CDR cash flows. Loaded/legacy MBS
        // carry zero charges — unchanged arithmetic.
        let mbs_income: f64 = portfolio
            .mbs
            .iter()
            .map(|m| m.current_balance * (m.coupon_rate - m.expense_charge))
            .sum();
        // Swap net income: annualized net settlement relative to the asset base
        let swap_income: f64 = portfolio
            .swaps
            .iter()
            .map(|s| s.monthly_net_income() * 12.0)
            .sum();
        (bond_income + mbs_income + swap_income) / total
    }

    fn process_cash_flows(
        &self,
        portfolio: &mut AssetPortfolio,
        net_cash_flow: f64,
        economic_data: &MonthlyEconomicData,
    ) {
        let _ = self.process_cash_flows_with_telemetry(portfolio, net_cash_flow, economic_data);
    }

    fn process_cash_flows_with_telemetry(
        &self,
        portfolio: &mut AssetPortfolio,
        net_cash_flow: f64,
        economic_data: &MonthlyEconomicData,
    ) -> Option<Phase3AssetTelemetry> {
        let mut tel = Phase3AssetTelemetry {
            bonds: portfolio
                .bonds
                .iter()
                .map(|b| BondStepTelemetry {
                    raw_id: b.holding_id.clone(),
                    asset_class: b.asset_class.clone(),
                    opening_par: b.par_value,
                    ..BondStepTelemetry::default()
                })
                .collect(),
            mbs: portfolio
                .mbs
                .iter()
                .map(|m| MbsStepTelemetry {
                    raw_id: m.holding_id.clone(),
                    asset_class: m.asset_class.clone(),
                    opening_balance: m.current_balance,
                    ..MbsStepTelemetry::default()
                })
                .collect(),
            ..Phase3AssetTelemetry::default()
        };
        let mut bond_slots: Vec<usize> = (0..portfolio.bonds.len()).collect();
        let mut mbs_slots: Vec<usize> = (0..portfolio.mbs.len()).collect();

        if portfolio.spread_baseline.is_none() {
            portfolio.spread_baseline = Some(economic_data.credit_spread);
        }
        let mut coupon_income = 0.0;
        let mut pik_capitalized_total = 0.0;
        for (pos, b) in portfolio.bonds.iter_mut().enumerate() {
            if let Some(n) = b.reset_interval_months {
                let age = economic_data.month.saturating_sub(b.purchase_month);
                if age > 0 && age % n == 0 {
                    b.coupon_rate = economic_data.risk_free_rate + b.purchase_spread;
                }
            }
            let cash = b.monthly_coupon_income();
            let (paid, capitalized) = if b.pik_fraction > 0.0
                && b.pik_rate_trigger
                    .is_none_or(|t| economic_data.risk_free_rate > t)
            {
                let cap = cash * b.pik_fraction;
                b.par_value += cap;
                pik_capitalized_total += cap;
                (cash - cap, cap)
            } else {
                (cash, 0.0)
            };
            coupon_income += paid;
            let slot = bond_slots[pos];
            tel.bonds[slot].coupon_paid += paid;
            tel.bonds[slot].pik_capitalized += capitalized;
        }
        portfolio.cash += coupon_income;
        portfolio.book_value += coupon_income + pik_capitalized_total;
        tel.coupons_paid = coupon_income;

        for swap in &mut portfolio.swaps {
            let settlement =
                swap.step_month(economic_data.month, economic_data.yield_curve.as_ref());
            portfolio.cash += settlement.net_settlement;
            portfolio.book_value += settlement.net_settlement;
            tel.swap_net_settlement += settlement.net_settlement;
        }
        portfolio.swaps.retain(|s| s.remaining_months > 0);

        let yield_curve_ref = economic_data.yield_curve.as_ref();
        for (pos, mbs) in portfolio.mbs.iter_mut().enumerate() {
            let cf = mbs.step_month(yield_curve_ref);
            portfolio.cash += cf.interest + cf.total_principal + cf.recovery;
            portfolio.book_value += cf.interest - cf.loss + cf.recovery;
            let slot = mbs_slots[pos];
            tel.mbs[slot].interest += cf.interest;
            tel.mbs[slot].scheduled_principal += cf.scheduled_principal;
            tel.mbs[slot].prepayment += cf.prepayment;
            tel.mbs[slot].defaults += cf.defaults;
            tel.mbs[slot].recovery += cf.recovery;
            tel.mbs_interest += cf.interest;
            tel.mbs_principal += cf.total_principal;
            tel.mbs_recoveries += cf.recovery;
        }
        let mut kept_mbs = Vec::with_capacity(mbs_slots.len());
        for (pos, &slot) in mbs_slots.iter().enumerate() {
            let rem = portfolio.mbs[pos].current_balance;
            if rem > 0.01 {
                tel.mbs[slot].closing_balance = rem;
                kept_mbs.push(slot);
            } else {
                tel.mbs[slot].dust_writeoff += rem;
                tel.mbs[slot].closing_balance = 0.0;
            }
        }
        mbs_slots = kept_mbs;
        portfolio.mbs.retain(|m| m.current_balance > 0.01);

        let mut matured_par = 0.0;
        for bond in &mut portfolio.bonds {
            bond.remaining_months = bond.remaining_months.saturating_sub(1);
        }
        let mut kept_bonds = Vec::with_capacity(bond_slots.len());
        for (pos, &slot) in bond_slots.iter().enumerate() {
            let bond = &portfolio.bonds[pos];
            if bond.remaining_months == 0 {
                tel.bonds[slot].matured_par += bond.par_value;
                tel.bonds[slot].closing_par = 0.0;
            } else {
                kept_bonds.push(slot);
            }
        }
        bond_slots = kept_bonds;
        portfolio.bonds.retain(|bond| {
            if bond.remaining_months == 0 {
                matured_par += bond.par_value;
                false
            } else {
                true
            }
        });
        portfolio.cash += matured_par;
        tel.bond_maturities = matured_par;

        portfolio.cash += net_cash_flow;
        portfolio.book_value += net_cash_flow;

        let investable = if let Some(ref strategy) = self.strategy {
            let ctx = CashTargetContext {
                prior_net_cash_flow: net_cash_flow,
                total_account_value: portfolio.liability_account_value,
                total_book_value: portfolio.book_value,
            };
            strategy.investable_cash(portfolio.cash, &ctx)
        } else if portfolio.cash > self.reinvestment_threshold {
            portfolio.cash - self.reinvestment_threshold
        } else {
            0.0
        };

        if investable > 0.0 {
            if let Some(curve) = &economic_data.yield_curve {
                let bonds_before = portfolio.bonds.len();
                let mbs_before = portfolio.mbs.len();
                let cash_before = portfolio.cash;
                self.reinvest(
                    portfolio,
                    investable,
                    curve,
                    economic_data.month,
                    economic_data,
                );
                tel.purchase_cost += cash_before - portfolio.cash;
                for b in &portfolio.bonds[bonds_before..] {
                    let slot = tel.bonds.len();
                    tel.bonds.push(BondStepTelemetry {
                        raw_id: b.holding_id.clone(),
                        asset_class: b.asset_class.clone(),
                        purchase_cost: b.par_value,
                        closing_par: b.par_value,
                        is_new_purchase: true,
                        ..BondStepTelemetry::default()
                    });
                    bond_slots.push(slot);
                    tel.reinvestment_purchases_count += 1;
                }
                for m in &portfolio.mbs[mbs_before..] {
                    let slot = tel.mbs.len();
                    tel.mbs.push(MbsStepTelemetry {
                        raw_id: m.holding_id.clone(),
                        asset_class: m.asset_class.clone(),
                        purchase_cost: m.current_balance,
                        closing_balance: m.current_balance,
                        is_new_purchase: true,
                        ..MbsStepTelemetry::default()
                    });
                    mbs_slots.push(slot);
                    tel.reinvestment_purchases_count += 1;
                }
            }
        } else if portfolio.cash < 0.0 {
            self.liquidate_inner(portfolio, economic_data, Some(&mut tel), &mut bond_slots);
        }

        for (pos, &slot) in bond_slots.iter().enumerate() {
            tel.bonds[slot].closing_par = portfolio.bonds[pos].par_value;
        }
        tel.surviving_bond_slots = bond_slots;
        tel.surviving_mbs_slots = mbs_slots;
        Some(tel)
    }

    fn month_end_valuation(
        &self,
        portfolio: &mut AssetPortfolio,
        economic_data: &MonthlyEconomicData,
    ) {
        let _ = self.month_end_valuation_with_telemetry(portfolio, economic_data);
    }

    fn month_end_valuation_with_telemetry(
        &self,
        portfolio: &mut AssetPortfolio,
        economic_data: &MonthlyEconomicData,
    ) -> Option<Phase4ValuationTelemetry> {
        let bond_par: f64 = portfolio.bonds.iter().map(|b| b.par_value).sum();
        let mbs_balance: f64 = portfolio.mbs.iter().map(|m| m.current_balance).sum();
        portfolio.book_value = portfolio.cash + bond_par + mbs_balance + portfolio.policy_loans;
        let mut tel = Phase4ValuationTelemetry::default();

        if let Some(curve) = &economic_data.yield_curve {
            let mut bond_mv = 0.0;
            tel.bond_closing_mv.reserve(portfolio.bonds.len());
            for b in &portfolio.bonds {
                let spread = self.valuation_spread(
                    &b.rating,
                    &b.asset_class,
                    b.remaining_months,
                    economic_data.month,
                    b.purchase_spread,
                );
                let mv = b.market_value_with_spread(curve, spread);
                tel.bond_closing_mv.push(mv);
                bond_mv += mv;
            }
            let mut mbs_mv = 0.0;
            tel.mbs_closing_mv.reserve(portfolio.mbs.len());
            for m in &portfolio.mbs {
                let spread = self.valuation_spread(
                    &m.rating,
                    &m.asset_class,
                    m.remaining_months,
                    economic_data.month,
                    m.purchase_spread,
                );
                let mv = m.approximate_market_value(curve.rate_at(m.remaining_months) + spread);
                tel.mbs_closing_mv.push(mv);
                mbs_mv += mv;
            }
            let swap_mtm: f64 = portfolio
                .swaps
                .iter()
                .map(|s| s.mark_to_market(curve))
                .sum();
            tel.swap_mtm = swap_mtm;
            portfolio.market_value = portfolio.cash
                + bond_mv
                + mbs_mv
                + swap_mtm
                + portfolio.policy_loans
                + portfolio.hedge_open_swap_mtm();
        } else {
            tel.bond_closing_mv = portfolio.bonds.iter().map(|b| b.par_value).collect();
            tel.mbs_closing_mv = portfolio.mbs.iter().map(|m| m.current_balance).collect();
            portfolio.market_value = portfolio.book_value + portfolio.hedge_open_swap_mtm();
        }
        Some(tel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_curve() -> YieldCurve {
        YieldCurve::treasury_20251231()
    }

    fn bond(par_value: f64, coupon_rate: f64, remaining_months: u32) -> BondHolding {
        BondHolding {
            holding_id: String::new(),
            par_value,
            coupon_rate,
            remaining_months,
            purchase_yield: coupon_rate,
            rating: "1".to_string(),
            asset_class: "Corporate".to_string(),
            purchase_spread: 0.0,
            purchase_month: 0,
            default_charge: 0.0,
            expense_charge: 0.0,
            reset_interval_months: None,
            pik_fraction: 0.0,
            pik_rate_trigger: None,
        }
    }

    // ── reinvest-asset-classes R2 helpers ────────────────────────

    use crate::alm::PrepaymentModel;
    use crate::alm::reinvestment::{
        AllocationBucket, CashTargetMethod, LiquidityTier, TenorSpread,
    };

    fn empty_portfolio(cash: f64) -> AssetPortfolio {
        AssetPortfolio {
            cash,
            book_value: cash,
            market_value: cash,
            bonds: vec![],
            mbs: Vec::new(),
            swaps: Vec::new(),
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        }
    }

    fn direct_lending_spec() -> AssetClassSpec {
        AssetClassSpec {
            rating: "3".to_string(),
            entry_spreads: vec![TenorSpread {
                tenor_months: 60,
                spread: 0.0225,
            }],
            p_default: 0.02,
            recovery: 0.55,
            investment_expense: 0.0035,
            equity_like: false,
            liquidity_tier: LiquidityTier::Restricted,
            spread_beta: 0.0,
            spread_floor: None,
            spread_cap: None,
            structure: CashFlowStructure::Bullet,
            pik: None,
        }
    }

    /// Static-spread economic month for reinvest() tests (delta = 0).
    fn econ_static(month: u32) -> MonthlyEconomicData {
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

    fn strategy_with_buckets(buckets: Vec<AllocationBucket>) -> ReinvestmentStrategy {
        ReinvestmentStrategy {
            cash_target: CashTargetMethod::Fixed(0.0),
            allocation: buckets,
            purchase_rating: "1".to_string(),
            purchase_asset_class: "Corporate".to_string(),
            minimum_cash: 0.0,
        }
    }

    fn bucket(tenor_months: u32, weight: f64, class: Option<&str>) -> AllocationBucket {
        AllocationBucket {
            tenor_months,
            weight,
            label: None,
            class: class.map(|c| c.to_string()),
        }
    }

    /// REQ-115 defect regression: the configured strategy allocation must
    /// drive purchase tenors (pre-R2 the legacy default ladder always won).
    #[test]
    fn strategy_allocation_drives_purchases_defect_fix() {
        let model = BondPortfolioAssetModel::new()
            .with_strategy(strategy_with_buckets(vec![bucket(120, 1.0, None)]));
        let mut portfolio = empty_portfolio(100_000.0);
        model.reinvest(&mut portfolio, 100_000.0, &test_curve(), 5, &econ_static(5));

        assert_eq!(portfolio.bonds.len(), 1);
        let b = &portfolio.bonds[0];
        assert_eq!(
            b.remaining_months, 120,
            "configured 100% @ 120mo ladder must buy 120mo bonds \
             (pre-R2 the legacy 24/60/120/360 ladder applied)"
        );
        assert_eq!(b.purchase_month, 5);
        assert!((b.par_value - 100_000.0).abs() < 1e-9);
    }

    /// NFR-002 pin: a strategy replicating the legacy ladder reproduces the
    /// no-strategy purchases exactly (modulo the new bookkeeping fields).
    #[test]
    fn legacy_replica_strategy_matches_no_strategy_purchases() {
        let curve = test_curve();

        let no_strategy = BondPortfolioAssetModel::new();
        let mut a = empty_portfolio(100_000.0);
        no_strategy.reinvest(&mut a, 100_000.0, &curve, 3, &econ_static(3));

        // ReinvestmentAllocation::default() = 40% 5y, 30% 10y, 20% 2y, 10% 30y.
        let replica = BondPortfolioAssetModel::new().with_strategy(strategy_with_buckets(vec![
            bucket(60, 0.40, None),
            bucket(120, 0.30, None),
            bucket(24, 0.20, None),
            bucket(360, 0.10, None),
        ]));
        let mut b = empty_portfolio(100_000.0);
        replica.reinvest(&mut b, 100_000.0, &curve, 3, &econ_static(3));

        let key = |h: &BondHolding| {
            (
                h.remaining_months,
                (h.par_value * 100.0).round() as i64,
                (h.coupon_rate * 1e9).round() as i64,
                h.rating.clone(),
                h.asset_class.clone(),
            )
        };
        let mut ka: Vec<_> = a.bonds.iter().map(key).collect();
        let mut kb: Vec<_> = b.bonds.iter().map(key).collect();
        ka.sort();
        kb.sort();
        assert_eq!(ka, kb, "legacy-replica ladder must reproduce purchases");
        assert!((a.cash - b.cash).abs() < 1e-9);
    }

    /// REQ-112/120/121: class buckets price at curve + entry spread and
    /// record the AG 53 decomposition; legacy buckets stay charge-free.
    #[test]
    fn class_bucket_prices_at_entry_spread_and_records_ag53() {
        let curve = test_curve();
        let mut classes = BTreeMap::new();
        classes.insert("direct_lending".to_string(), direct_lending_spec());
        let model = BondPortfolioAssetModel::new()
            .with_strategy(strategy_with_buckets(vec![
                bucket(60, 0.5, Some("direct_lending")),
                bucket(120, 0.5, None),
            ]))
            .with_asset_classes(classes);

        let mut portfolio = empty_portfolio(200_000.0);
        model.reinvest(&mut portfolio, 200_000.0, &curve, 2, &econ_static(2));
        assert_eq!(portfolio.bonds.len(), 2);

        let dl = portfolio
            .bonds
            .iter()
            .find(|b| b.asset_class == "direct_lending")
            .expect("class purchase");
        assert!((dl.coupon_rate - (curve.rate_at(60) + 0.0225)).abs() < 1e-12);
        assert_eq!(dl.rating, "3");
        assert!((dl.purchase_spread - 0.0225).abs() < 1e-12);
        assert_eq!(dl.purchase_month, 2);
        assert!((dl.default_charge - 0.009).abs() < 1e-12);
        assert!((dl.expense_charge - 0.0035).abs() < 1e-12);

        let legacy = portfolio
            .bonds
            .iter()
            .find(|b| b.asset_class == "Corporate")
            .expect("legacy purchase");
        assert_eq!(legacy.rating, "1");
        // No spread table loaded ⇒ legacy spread 0.0 (pre-R2 behavior).
        assert!((legacy.coupon_rate - curve.rate_at(120)).abs() < 1e-12);
        assert_eq!(legacy.default_charge, 0.0);
        assert_eq!(legacy.expense_charge, 0.0);
    }

    /// R3 REQ-210/211: spliced pricing moves with the credit-series delta,
    /// the recorded purchase_spread is the spliced value, and the baseline
    /// is captured on the first process_cash_flows call.
    #[test]
    fn spliced_purchases_move_with_credit_delta_and_record_spread() {
        let curve = test_curve();
        let mut classes = BTreeMap::new();
        let mut dl = direct_lending_spec(); // entry 0.0225@60
        dl.spread_beta = 1.0;
        classes.insert("direct_lending".to_string(), dl);
        let model = BondPortfolioAssetModel::new()
            .with_strategy(strategy_with_buckets(vec![bucket(
                60,
                1.0,
                Some("direct_lending"),
            )]))
            .with_asset_classes(classes);

        let mut portfolio = empty_portfolio(100_000.0);
        // Baseline captured at S_0 = 0.01.
        let mut econ0 = econ_static(0);
        econ0.credit_spread = 0.01;
        econ0.yield_curve = Some(curve.clone());
        model.process_cash_flows(&mut portfolio, 0.0, &econ0);
        assert_eq!(portfolio.spread_baseline, Some(0.01));
        let first = portfolio.bonds.last().unwrap();
        assert!((first.purchase_spread - 0.0225).abs() < 1e-12); // delta 0

        // Spread widens to 0.03 → delta 0.02 → spliced 0.0425.
        portfolio.cash += 50_000.0;
        let mut econ2 = econ_static(2);
        econ2.credit_spread = 0.03;
        econ2.yield_curve = Some(curve.clone());
        model.process_cash_flows(&mut portfolio, 0.0, &econ2);
        // Baseline unchanged (first month wins).
        assert_eq!(portfolio.spread_baseline, Some(0.01));
        let spliced = portfolio
            .bonds
            .iter()
            .find(|b| b.purchase_month == 2)
            .expect("month-2 purchase");
        assert!((spliced.purchase_spread - 0.0425).abs() < 1e-12);
        assert!((spliced.coupon_rate - (curve.rate_at(60) + 0.0425)).abs() < 1e-12);
    }

    /// R3 REQ-220: purchase-time PHNY fires on the spliced crossing, once
    /// per (class, tenor); equity-like uses the net-yield measure.
    #[test]
    fn purchase_time_phny_first_crossing_and_measures() {
        let curve = test_curve();
        let mut classes = BTreeMap::new();
        let mut dl = direct_lending_spec();
        dl.spread_beta = 1.0; // entry 0.0225, charges 0.0125 → net 0.01 at delta 0
        classes.insert("direct_lending".to_string(), dl);
        let model = BondPortfolioAssetModel::new()
            .with_strategy(strategy_with_buckets(vec![bucket(
                60,
                1.0,
                Some("direct_lending"),
            )]))
            .with_asset_classes(classes);

        let mut portfolio = empty_portfolio(50_000.0);
        portfolio.spread_baseline = Some(0.01);
        // delta 0.025 → spliced 0.0475 → net 0.035 > 3% ⇒ crossing.
        let mut econ = econ_static(4);
        econ.credit_spread = 0.035;
        model.reinvest(&mut portfolio, 50_000.0, &curve, 4, &econ);
        assert_eq!(portfolio.phny_events.len(), 1);
        let ev = &portfolio.phny_events[0];
        assert_eq!(ev.class, "direct_lending");
        assert_eq!(ev.month, 4);
        assert_eq!(ev.measure, PhnyMeasure::NetSpread);
        assert!((ev.value - 0.035).abs() < 1e-12);

        // Second crossing purchase: deduped (first crossing only).
        portfolio.cash += 10_000.0;
        model.reinvest(&mut portfolio, 10_000.0, &curve, 5, &econ);
        assert_eq!(portfolio.phny_events.len(), 1);
        assert_eq!(portfolio.phny_events[0].month, 4);

        // Under threshold: no event.
        let mut quiet = empty_portfolio(50_000.0);
        quiet.spread_baseline = Some(0.01);
        let mut calm = econ_static(1);
        calm.credit_spread = 0.012; // delta 0.002 → net 0.012 < 3%
        model.reinvest(&mut quiet, 50_000.0, &curve, 1, &calm);
        assert!(quiet.phny_events.is_empty());

        // Equity-like: net-yield measure at the purchase curve.
        let mut eq_classes = BTreeMap::new();
        let mut eq = direct_lending_spec();
        eq.equity_like = true;
        eq.spread_beta = 1.0;
        eq_classes.insert("eq_private".to_string(), eq);
        let eq_model = BondPortfolioAssetModel::new()
            .with_strategy(strategy_with_buckets(vec![bucket(
                60,
                1.0,
                Some("eq_private"),
            )]))
            .with_asset_classes(eq_classes);
        let mut eq_portfolio = empty_portfolio(50_000.0);
        eq_portfolio.spread_baseline = Some(0.01);
        let mut hot = econ_static(3);
        hot.credit_spread = 0.06; // delta 0.05 → spliced 0.0725 → net 0.06; +base > 7%
        eq_model.reinvest(&mut eq_portfolio, 50_000.0, &curve, 3, &hot);
        assert_eq!(eq_portfolio.phny_events.len(), 1);
        assert_eq!(eq_portfolio.phny_events[0].measure, PhnyMeasure::NetYield);
    }

    // ── R4 cash-flow structures ──────────────────────────────────

    fn econ_with_rate(month: u32, rate: f64, curve: Option<YieldCurve>) -> MonthlyEconomicData {
        MonthlyEconomicData {
            month,
            risk_free_rate: rate,
            credit_spread: 0.01,
            yield_curve: curve,
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        }
    }

    fn floating_class(reset: u32) -> AssetClassSpec {
        let mut spec = direct_lending_spec(); // entry 0.0225@60
        spec.structure = CashFlowStructure::Floating {
            reset_interval_months: reset,
        };
        spec
    }

    /// R4 REQ-311/312: floaters price off the short rate with the spliced
    /// spread as the locked margin, and re-mark at each reset.
    #[test]
    fn floating_purchase_prices_off_short_rate_and_resets() {
        let curve = test_curve();
        let mut classes = BTreeMap::new();
        classes.insert("dl_float".to_string(), floating_class(2));
        let model = BondPortfolioAssetModel::new()
            .with_strategy(strategy_with_buckets(vec![bucket(
                60,
                1.0,
                Some("dl_float"),
            )]))
            .with_asset_classes(classes);

        let mut portfolio = empty_portfolio(100_000.0);
        let econ0 = econ_with_rate(0, 0.030, Some(curve.clone()));
        model.process_cash_flows(&mut portfolio, 0.0, &econ0);
        let b = portfolio.bonds.last().unwrap();
        // Initial coupon = short rate + spliced spread (NOT the tenor rate).
        assert!((b.coupon_rate - (0.030 + 0.0225)).abs() < 1e-12);
        assert_eq!(b.reset_interval_months, Some(2));
        assert!((b.purchase_spread - 0.0225).abs() < 1e-12);

        // Month 1 (between resets): coupon unchanged despite the rate move.
        let econ1 = econ_with_rate(1, 0.050, Some(curve.clone()));
        model.process_cash_flows(&mut portfolio, 0.0, &econ1);
        assert!((portfolio.bonds[0].coupon_rate - 0.0525).abs() < 1e-12);

        // Month 2 (reset): coupon re-marks to 0.050 + margin.
        let econ2 = econ_with_rate(2, 0.050, Some(curve.clone()));
        model.process_cash_flows(&mut portfolio, 0.0, &econ2);
        assert!((portfolio.bonds[0].coupon_rate - (0.050 + 0.0225)).abs() < 1e-12);
    }

    /// R4 REQ-320/321: PIK capitalizes the active fraction into par,
    /// reduces cash income, leaves the earned RATE untouched, and the
    /// trigger gates activation.
    #[test]
    fn pik_capitalizes_and_trigger_gates() {
        let par = 1_200_000.0;
        let coupon = 0.06;
        let mut pik_bond = bond(par, coupon, 60);
        pik_bond.pik_fraction = 0.5;
        let cash_bond = bond(par, coupon, 60);

        let model = BondPortfolioAssetModel::new();
        let monthly = par * coupon / 12.0;

        // No trigger: PIK always active.
        let mut p = empty_portfolio(0.0);
        p.bonds.push(pik_bond.clone());
        let mut c = empty_portfolio(0.0);
        c.bonds.push(cash_bond.clone());
        let econ = econ_with_rate(1, 0.04, None);
        model.process_cash_flows(&mut p, 0.0, &econ);
        model.process_cash_flows(&mut c, 0.0, &econ);
        assert!(
            (p.cash - monthly * 0.5).abs() < 1e-6,
            "half the coupon PIKs"
        );
        assert!((p.bonds[0].par_value - (par + monthly * 0.5)).abs() < 1e-6);
        assert!((c.cash - monthly).abs() < 1e-6);
        assert!((c.bonds[0].par_value - par).abs() < 1e-9);
        // Earned RATE identical (PIK is accrued income).
        assert!((model.earned_rate(&p, &econ) - model.earned_rate(&c, &econ)).abs() < 1e-9);
        // Book value reflects full earned income on both.
        assert!((p.book_value - c.book_value).abs() < 1e-6);

        // Rate trigger: inactive below, active above.
        let mut t = empty_portfolio(0.0);
        let mut trig = bond(par, coupon, 60);
        trig.pik_fraction = 1.0;
        trig.pik_rate_trigger = Some(0.05);
        t.bonds.push(trig);
        model.process_cash_flows(&mut t, 0.0, &econ_with_rate(1, 0.04, None));
        assert!((t.cash - monthly).abs() < 1e-6, "below trigger: cash pays");
        model.process_cash_flows(&mut t, 0.0, &econ_with_rate(2, 0.06, None));
        assert!(t.cash < monthly * 2.0 - 1.0, "above trigger: coupon PIKs");
        assert!(t.bonds[0].par_value > par);
    }

    /// R4 REQ-321: maturity repays the grown (PIK-capitalized) par.
    #[test]
    fn pik_maturity_repays_grown_par() {
        let model = BondPortfolioAssetModel::new();
        let mut b = bond(1_000_000.0, 0.06, 1);
        b.pik_fraction = 1.0;
        let mut p = empty_portfolio(0.0);
        p.bonds.push(b);
        let econ = econ_with_rate(1, 0.04, None);
        // Month 1: full coupon capitalizes, then the bond matures this month.
        model.process_cash_flows(&mut p, 0.0, &econ);
        let monthly = 1_000_000.0 * 0.06 / 12.0;
        assert!(p.bonds.is_empty(), "bond matured");
        assert!(
            (p.cash - (1_000_000.0 + monthly)).abs() < 1e-6,
            "matured par includes the capitalized coupon: got {}",
            p.cash
        );
    }

    /// R4 REQ-330/331: amortizing purchases create parameterized MbsHoldings
    /// with the AG 53-derived DefaultModel and the double-count guard.
    #[test]
    fn amortizing_purchase_creates_parameterized_mbs() {
        let curve = test_curve();
        let mut classes = BTreeMap::new();
        let mut spec = direct_lending_spec(); // p_default 0.02, recovery 0.55, expense 0.0035
        spec.structure = CashFlowStructure::Amortizing {
            prepayment: PrepaymentModel {
                psa_speed: 150.0,
                ..PrepaymentModel::default()
            },
            ramp_months: Some(24),
            recovery_lag_months: None,
            max_cdr: None,
        };
        classes.insert("amort_pc".to_string(), spec);
        let model = BondPortfolioAssetModel::new()
            .with_strategy(strategy_with_buckets(vec![bucket(
                120,
                1.0,
                Some("amort_pc"),
            )]))
            .with_asset_classes(classes);

        let mut portfolio = empty_portfolio(500_000.0);
        let econ = econ_with_rate(3, 0.04, Some(curve.clone()));
        model.process_cash_flows(&mut portfolio, 0.0, &econ);

        assert!(portfolio.bonds.is_empty(), "amortizing routes to mbs");
        assert_eq!(portfolio.mbs.len(), 1);
        let m = &portfolio.mbs[0];
        assert!((m.original_balance - 500_000.0).abs() < 1e-6);
        assert!((m.coupon_rate - (curve.rate_at(120) + 0.0225)).abs() < 1e-12);
        assert_eq!(m.remaining_months, 120);
        assert_eq!(m.rating, "3");
        assert_eq!(m.asset_class, "amort_pc");
        assert_eq!(m.prepayment_model.psa_speed, 150.0);
        let dm = m.default_model.as_ref().expect("derived default model");
        assert!((dm.base_cdr - 0.02).abs() < 1e-12);
        assert!((dm.loss_severity - 0.45).abs() < 1e-12);
        assert_eq!(dm.ramp_months, 24);
        // Double-count guard: default charge in cash flows, not earned rate.
        assert_eq!(m.default_charge, 0.0);
        assert!((m.expense_charge - 0.0035).abs() < 1e-12);
        assert!((m.purchase_spread - 0.0225).abs() < 1e-12);
        assert_eq!(m.purchase_month, 3);

        // p_default = 0 derives no default model.
        let mut classes0 = BTreeMap::new();
        let mut clean = direct_lending_spec();
        clean.p_default = 0.0;
        clean.structure = CashFlowStructure::Amortizing {
            prepayment: PrepaymentModel::default(),
            ramp_months: None,
            recovery_lag_months: None,
            max_cdr: None,
        };
        classes0.insert("clean".to_string(), clean);
        let model0 = BondPortfolioAssetModel::new()
            .with_strategy(strategy_with_buckets(vec![bucket(120, 1.0, Some("clean"))]))
            .with_asset_classes(classes0);
        let mut p0 = empty_portfolio(100_000.0);
        model0.process_cash_flows(&mut p0, 0.0, &econ);
        assert!(p0.mbs[0].default_model.is_none());
    }

    /// R4 REQ-331/332: the MBS earned-rate arm nets expense_charge, and the
    /// MBS valuation arm falls back to purchase_spread for registry classes.
    #[test]
    fn mbs_expense_netting_and_valuation_fallback() {
        let curve = test_curve();
        let model_blank = BondPortfolioAssetModel::new();
        let mut m = MbsHolding::new(1_000_000.0, 1_000_000.0, 0.06, 120, 120, "3", "amort_pc");
        m.expense_charge = 0.0035;
        m.purchase_spread = 0.0225;

        let mut p = empty_portfolio(0.0);
        p.mbs.push(m.clone());
        let econ = econ_with_rate(0, 0.04, Some(curve.clone()));
        // Earned rate nets the expense charge.
        assert!((model_blank.earned_rate(&p, &econ) - (0.06 - 0.0035)).abs() < 1e-12);

        // Valuation: registry class without a table curve → purchase_spread;
        // non-registry (legacy) MBS without a table → 0.0 spread chain.
        let mut classes = BTreeMap::new();
        classes.insert("amort_pc".to_string(), direct_lending_spec());
        let model_registry = BondPortfolioAssetModel::new().with_asset_classes(classes);
        let mut pr = empty_portfolio(0.0);
        pr.mbs.push(m.clone());
        model_registry.month_end_valuation(&mut pr, &econ);
        let mv_registry = pr.market_value;
        let mut pl = empty_portfolio(0.0);
        pl.mbs.push(m.clone());
        model_blank.month_end_valuation(&mut pl, &econ);
        let mv_legacy = pl.market_value;
        assert!(
            mv_registry < mv_legacy,
            "registry class discounts at purchase_spread (harder): {mv_registry} vs {mv_legacy}"
        );
        let expected = m.approximate_market_value(curve.rate_at(120) + 0.0225);
        assert!((mv_registry - expected).abs() < 1e-6);
    }

    // ── R5 liquidation ───────────────────────────────────────────

    /// Two zero-coupon bonds (deep discount MV under any positive curve).
    fn liq_portfolio(cash: f64) -> AssetPortfolio {
        let mut p = empty_portfolio(cash);
        let mut b1 = bond(30_000.0, 0.0, 24);
        b1.holding_id = "B1".to_string();
        let mut b2 = bond(30_000.0, 0.0, 60);
        b2.holding_id = "B2".to_string();
        p.bonds = vec![b1, b2];
        p.book_value = cash + 60_000.0;
        p
    }

    fn liq_model(priority: SalePriority) -> BondPortfolioAssetModel {
        BondPortfolioAssetModel::new().with_liquidation(LiquidationConfig {
            priority,
            enforce_liquidity_tiers: true,
        })
    }

    /// NFR-001: unconfigured (and configured-but-curve-less) months use the
    /// legacy par-sale arm verbatim — whole bonds at par, no events.
    #[test]
    fn legacy_par_arm_when_unconfigured_or_no_curve() {
        // Unconfigured.
        let model = BondPortfolioAssetModel::new();
        let mut p = liq_portfolio(-50_000.0);
        model.liquidate(&mut p, &econ_with_rate(1, 0.04, Some(test_curve())));
        assert!(
            (p.cash - 10_000.0).abs() < 1e-9,
            "par sales: -50k +30k +30k"
        );
        assert!(p.bonds.is_empty());
        assert!(p.sale_events.is_empty());

        // Configured but no curve: still the legacy arm.
        let model = liq_model(SalePriority::ShortestMaturity);
        let mut p = liq_portfolio(-50_000.0);
        model.liquidate(&mut p, &econ_with_rate(1, 0.04, None));
        assert!((p.cash - 10_000.0).abs() < 1e-9);
        assert!(p.sale_events.is_empty());
    }

    /// REQ-410/411: MV pricing with whole-then-partial sales landing cash
    /// at exactly zero; realized losses recorded per sale.
    #[test]
    fn mv_whole_then_partial_lands_cash_at_zero() {
        let curve = test_curve();
        let model = liq_model(SalePriority::ShortestMaturity);

        // Small deficit: partial sale of the shortest bond only.
        let mut p = liq_portfolio(-10_000.0);
        model.liquidate(&mut p, &econ_with_rate(1, 0.04, Some(curve.clone())));
        assert!(
            p.cash.abs() < 1e-9,
            "cash lands at exactly zero: {}",
            p.cash
        );
        assert_eq!(p.sale_events.len(), 1);
        let ev = &p.sale_events[0];
        assert_eq!(ev.holding_id, "B1");
        assert!((ev.proceeds - 10_000.0).abs() < 1e-9);
        assert!(
            ev.realized_gl < 0.0,
            "zero-coupon sold below par realizes a loss: {}",
            ev.realized_gl
        );
        assert!(ev.book_sold > ev.proceeds);
        // B1 remains with reduced par.
        assert_eq!(p.bonds.len(), 2);
        assert!(
            p.bonds
                .iter()
                .any(|b| b.holding_id == "B1" && b.par_value < 30_000.0)
        );

        // Larger deficit: whole B1, partial B2.
        let mut p = liq_portfolio(-30_000.0);
        model.liquidate(&mut p, &econ_with_rate(1, 0.04, Some(curve)));
        assert!(p.cash.abs() < 1e-9);
        assert_eq!(p.sale_events.len(), 2);
        assert!(
            !p.bonds.iter().any(|b| b.holding_id == "B1"),
            "B1 fully sold"
        );
        let total_proceeds: f64 = p.sale_events.iter().map(|e| e.proceeds).sum();
        assert!((total_proceeds - 30_000.0).abs() < 1e-9);
    }

    /// REQ-421: gains / smallest losses realize first.
    #[test]
    fn smallest_unrealized_loss_sells_gains_first() {
        let curve = test_curve();
        let model = liq_model(SalePriority::SmallestUnrealizedLoss);
        let mut p = empty_portfolio(-5_000.0);
        let mut gain = bond(30_000.0, 0.10, 60); // premium bond: mv > par
        gain.holding_id = "GAIN".to_string();
        let mut loss = bond(30_000.0, 0.0, 60); // deep discount: mv < par
        loss.holding_id = "LOSS".to_string();
        p.bonds = vec![loss, gain];
        p.book_value = 55_000.0;

        model.liquidate(&mut p, &econ_with_rate(1, 0.04, Some(curve)));
        assert_eq!(p.sale_events.len(), 1, "the gain bond covers the deficit");
        assert_eq!(p.sale_events[0].holding_id, "GAIN");
        assert!(p.sale_events[0].realized_gl > 0.0);
    }

    /// REQ-422: duration-preserving sells the identical fraction of every
    /// sellable holding (composition preserved); clamps at a full sale.
    #[test]
    fn duration_preserving_is_pro_rata() {
        let curve = test_curve();
        let model = liq_model(SalePriority::DurationPreserving);
        let mut p = liq_portfolio(-10_000.0);
        let ratio_before = p.bonds[0].par_value / p.bonds[1].par_value;
        model.liquidate(&mut p, &econ_with_rate(1, 0.04, Some(curve.clone())));
        assert!(p.cash.abs() < 1e-9);
        assert_eq!(p.sale_events.len(), 2, "both holdings sell a slice");
        let ratio_after = p.bonds[0].par_value / p.bonds[1].par_value;
        assert!(
            (ratio_before - ratio_after).abs() < 1e-9,
            "composition preserved: {ratio_before} vs {ratio_after}"
        );
        // Clamp: deficit beyond total sellable MV sells everything and
        // records the shortfall.
        let mut p = liq_portfolio(-100_000.0);
        model.liquidate(&mut p, &econ_with_rate(2, 0.04, Some(curve)));
        assert!(p.bonds.is_empty(), "full sale under clamp");
        assert!(p.cash < 0.0);
        assert_eq!(p.liquidation_shortfalls.len(), 1);
        assert_eq!(p.liquidation_shortfalls[0].0, 2);
    }

    /// REQ-440/441: stress-unsellable registry classes are excluded; the
    /// shortfall event names the residual and the unsellable balance held.
    #[test]
    fn tier_exclusion_and_shortfall_event() {
        let curve = test_curve();
        let mut frozen_spec = direct_lending_spec();
        frozen_spec.liquidity_tier = LiquidityTier::StressUnsellable;
        let mut classes = BTreeMap::new();
        classes.insert("frozen".to_string(), frozen_spec);
        let model = BondPortfolioAssetModel::new()
            .with_liquidation(LiquidationConfig::default())
            .with_asset_classes(classes);

        let mut p = empty_portfolio(-40_000.0);
        let mut sellable = bond(30_000.0, 0.05, 24);
        sellable.holding_id = "OK".to_string();
        let mut frozen = bond(50_000.0, 0.05, 60);
        frozen.holding_id = "FROZEN".to_string();
        frozen.asset_class = "frozen".to_string();
        p.bonds = vec![sellable, frozen];
        p.book_value = 40_000.0;

        model.liquidate(&mut p, &econ_with_rate(3, 0.04, Some(curve)));
        // Only the sellable bond sold; the frozen holding survives.
        assert!(p.bonds.iter().any(|b| b.holding_id == "FROZEN"));
        assert!(!p.bonds.iter().any(|b| b.holding_id == "OK"));
        assert!(p.cash < 0.0, "stress not absorbed");
        assert_eq!(p.liquidation_shortfalls.len(), 1);
        let (m, residual, unsellable) = p.liquidation_shortfalls[0];
        assert_eq!(m, 3);
        assert!(residual > 0.0);
        assert!((unsellable - 50_000.0).abs() < 1e-9);

        // Tiers off: the frozen holding sells too.
        let mut frozen_spec = direct_lending_spec();
        frozen_spec.liquidity_tier = LiquidityTier::StressUnsellable;
        let mut classes = BTreeMap::new();
        classes.insert("frozen".to_string(), frozen_spec);
        let model_off = BondPortfolioAssetModel::new()
            .with_liquidation(LiquidationConfig {
                priority: SalePriority::ShortestMaturity,
                enforce_liquidity_tiers: false,
            })
            .with_asset_classes(classes);
        let mut p2 = empty_portfolio(-40_000.0);
        let mut s1 = bond(30_000.0, 0.05, 24);
        s1.holding_id = "OK".to_string();
        let mut f1 = bond(50_000.0, 0.05, 60);
        f1.holding_id = "FROZEN".to_string();
        f1.asset_class = "frozen".to_string();
        p2.bonds = vec![s1, f1];
        model_off.liquidate(&mut p2, &econ_with_rate(3, 0.04, Some(test_curve())));
        assert!(p2.cash.abs() < 1e-9, "frozen sells when tiers are off");
    }

    // ── R6 dynamic strategy ──────────────────────────────────────

    use crate::alm::reinvestment::{
        AllocationRule, DurationTargeting, DynamicStrategyConfig, Trigger, TriggerMetric, TriggerOp,
    };

    fn r6_ladder(tenor: u32) -> Vec<AllocationBucket> {
        vec![bucket(tenor, 1.0, None)]
    }

    fn r6_dynamic(
        rules: Vec<AllocationRule>,
        dt: Option<DurationTargeting>,
    ) -> DynamicStrategyConfig {
        DynamicStrategyConfig {
            rules,
            duration_targeting: dt,
            krd_immunization: None,
        }
    }

    /// R6 REQ-523 hand vectors: zero-coupon Macaulay = maturity;
    /// par-coupon bond duration < maturity.
    #[test]
    fn asset_duration_hand_vectors() {
        let curve = YieldCurve::new(vec![(12, 0.04), (60, 0.04), (120, 0.04)]);
        let model = BondPortfolioAssetModel::new();

        // Zero-coupon 5y: duration = 5.0 exactly.
        let mut p = empty_portfolio(0.0);
        p.bonds.push(bond(100_000.0, 0.0, 60));
        assert!((model.asset_duration(&p, &curve, 0) - 5.0).abs() < 1e-9);

        // Coupon bond: duration strictly below maturity.
        let mut p2 = empty_portfolio(0.0);
        p2.bonds.push(bond(100_000.0, 0.06, 120));
        let d = model.asset_duration(&p2, &curve, 0);
        assert!(d > 5.0 && d < 10.0, "coupon 10y duration in (5, 10): {d}");

        // MBS WAL approximation: half the remaining term.
        let mut p3 = empty_portfolio(0.0);
        p3.mbs.push(MbsHolding::new(
            100_000.0, 100_000.0, 0.05, 120, 120, "1", "MBS",
        ));
        assert!((model.asset_duration(&p3, &curve, 0) - 5.0).abs() < 1e-9);
    }

    /// REQ-602 — the identity the whole feature reuses: adjusting the discount
    /// **spread** by `dy` is arithmetically the same as raising every curve
    /// tenor by `dy`, because each holding discounts at
    /// `curve.rate_at(remaining) + spread`. Pinned before anything depends on
    /// it; if it ever stops holding, `asset_effective_duration` is silently
    /// measuring something else.
    #[test]
    fn spread_bump_equals_curve_shift() {
        let dy = 0.001;
        let curve = YieldCurve::new(vec![(12, 0.03), (60, 0.04), (120, 0.05)]);
        let shifted = YieldCurve::new(
            curve
                .tenors()
                .iter()
                .map(|&(t, r)| (t, r + dy))
                .collect::<Vec<_>>(),
        );

        let b = bond(100_000.0, 0.06, 120);
        let via_spread = b.market_value_with_spread(&curve, 0.0050 + dy);
        let via_curve = b.market_value_with_spread(&shifted, 0.0050);
        assert!(
            (via_spread - via_curve).abs() <= 1e-12 * via_curve.abs(),
            "bond: {via_spread} vs {via_curve}"
        );

        let m = MbsHolding::new(100_000.0, 100_000.0, 0.05, 120, 120, "1", "MBS");
        let mv_spread = m.approximate_market_value(curve.rate_at(120) + 0.0050 + dy);
        let mv_curve = m.approximate_market_value(shifted.rate_at(120) + 0.0050);
        assert!((mv_spread - mv_curve).abs() <= 1e-12 * mv_curve.abs());
    }

    /// REQ-601 / REQ-603: the portfolio effective duration is the central
    /// difference of its market values, and for fixed cash flows it IS the
    /// modified duration — `macaulay / (1 + y)` — up to the `O(dy²)`
    /// truncation. Gap measured and printed rather than guessed.
    #[test]
    fn asset_effective_duration_is_modified_duration_for_fixed_cash_flows() {
        let curve = YieldCurve::new(vec![(12, 0.04), (60, 0.04), (120, 0.04)]);
        let model = BondPortfolioAssetModel::new();
        let dy = 0.001;

        // Zero-coupon 5y: Macaulay 5.0, so modified = 5 / 1.04.
        let mut p = empty_portfolio(0.0);
        p.bonds.push(bond(100_000.0, 0.0, 60));
        let mac = model.asset_duration(&p, &curve, 0);
        let eff = model.asset_effective_duration(&p, &curve, 0, dy);
        let modified = mac / 1.04;
        let gap = (eff - modified).abs();
        println!("REQ-603 zero-coupon: macaulay {mac}, effective {eff}, modified {modified}");
        println!("  gap {gap:.3e}");
        assert!((mac - 5.0).abs() < 1e-9);
        // The gap is the central difference's O(dy²) truncation, and it is not a
        // guess: for a zero-coupon at T years the term is
        // (dy²/6)·T(T+1)(T+2)/(1+y)³ = 3.1115e-5 here, against a measured
        // 3.111e-5 — agreement to 4 significant figures. The bound carries an
        // order of magnitude of headroom over that.
        //
        // (The first draft of this test asserted 1e-5, which is below the term
        // the arithmetic guarantees. REQ-603 exists to require measuring the
        // bound, and the draft guessed it anyway; the test caught it.)
        let analytic = (dy * dy / 6.0) * 5.0 * 6.0 * 7.0 / 1.04_f64.powi(3);
        assert!(
            (gap - analytic).abs() < 0.01 * analytic,
            "gap {gap:.4e} should match the analytic truncation {analytic:.4e}"
        );
        assert!(
            gap < 1e-4,
            "effective should be modified duration, gap {gap:.3e}"
        );
        assert!(
            eff < mac,
            "modified is shorter than Macaulay at positive rates"
        );

        // Two holdings: the portfolio value is the market-value-weighted blend,
        // which is the same thing as the central difference of the sums.
        let mut p2 = empty_portfolio(0.0);
        p2.bonds.push(bond(100_000.0, 0.0, 60));
        p2.bonds.push(bond(100_000.0, 0.06, 120));
        let blended = model.asset_effective_duration(&p2, &curve, 0, dy);
        let short = model.asset_effective_duration(&p, &curve, 0, dy);
        let mut p3 = empty_portfolio(0.0);
        p3.bonds.push(bond(100_000.0, 0.06, 120));
        let long = model.asset_effective_duration(&p3, &curve, 0, dy);
        assert!(
            blended > short && blended < long,
            "blend {blended} must sit between {short} and {long}"
        );
    }

    /// REQ-606 / REQ-607 — the measured before/after. The same portfolio and
    /// the same liability duration select **different ladders** depending on
    /// which measure is compared, and this test records by how much.
    ///
    /// That is the feature, not a side effect: Macaulay duration is a weighted
    /// average time to payment and cannot see whether cash flows move when
    /// rates do, so the two gaps differ by the assets' own
    /// Macaulay-minus-modified spread — before any liability-side difference is
    /// counted at all.
    #[test]
    fn statistic_switch_changes_the_gap_and_the_ladder() {
        let curve = YieldCurve::new(vec![(12, 0.04), (60, 0.04), (120, 0.04)]);
        let model = BondPortfolioAssetModel::new();
        let dy = 0.001;

        let mut p = empty_portfolio(0.0);
        p.bonds.push(bond(100_000.0, 0.0, 60)); // zero-coupon 5y
        p.bonds.push(bond(100_000.0, 0.06, 120)); // coupon 10y

        let mac = model.asset_duration(&p, &curve, 0);
        let eff = model.asset_effective_duration(&p, &curve, 0, dy);
        println!("asset duration — macaulay {mac:.6}, effective {eff:.6}");
        println!(
            "  asset measure differs by {:.6} years ({:.2}%)",
            mac - eff,
            100.0 * (mac - eff) / mac
        );

        // The assets alone already disagree by roughly y/(1+y) of the duration,
        // because effective IS modified here (fixed cash flows).
        assert!(
            eff < mac,
            "modified is shorter than Macaulay at positive rates"
        );
        assert!(
            ((mac - eff) / mac - 0.04 / 1.04).abs() < 0.01,
            "the asset-side spread should be about y/(1+y): {:.4}",
            (mac - eff) / mac
        );

        // With a liability duration sitting between the two asset measures and
        // a tight band, the choice of measure flips which side of the band the
        // gap lands on — lengthen under one, no tilt under the other.
        let liability = (mac + eff) / 2.0;
        let band = (mac - eff) / 4.0;
        let gap_mac = liability - mac;
        let gap_eff = liability - eff;
        println!("  liability {liability:.6}, band {band:.6}");
        println!("  gap under macaulay {gap_mac:+.6}, under effective {gap_eff:+.6}");
        assert!(gap_mac < -band, "macaulay pair ⇒ shorten");
        assert!(gap_eff > band, "effective pair ⇒ lengthen");
    }

    // ── asset-key-rate-duration ──

    /// REQ-702 / REQ-703: one node moves, the source is untouched, and through
    /// `rate_at` the result is a tent between neighbours and a **plateau** past
    /// the end nodes. The plateau is the assertion that matters: the shortest
    /// key rate carries every shorter tenor and the longest every longer one.
    #[test]
    fn asset_key_rate_shift_is_a_tent_inside_and_a_plateau_at_the_ends() {
        let curve = YieldCurve::new(vec![(12, 0.030), (60, 0.038), (120, 0.042), (360, 0.046)]);
        let dy = 0.001;
        let delta = |shifted: &YieldCurve, t: u32| shifted.rate_at(t) - curve.rate_at(t);

        // Interior node 60: full at 60, zero at both neighbours.
        let up60 = shift_curve_node(&curve, 60, dy);
        assert_eq!(up60.tenors().len(), curve.tenors().len(), "no node added");
        assert!((delta(&up60, 60) - dy).abs() < 1e-15);
        assert!(
            delta(&up60, 12).abs() < 1e-15,
            "zero at the lower neighbour"
        );
        assert!(
            delta(&up60, 120).abs() < 1e-15,
            "zero at the upper neighbour"
        );
        // The shape between nodes is NOT a tent in rate space. `rate_at`
        // interpolates linearly in `ln(DF)`, and `ln(DF(t)) ∝ t·ln(1+r)`, so
        // the share arriving at tenor `t` is a linear tent in `t` scaled by
        // `t_node / t`:
        //
        //     share(t) = (t_node / t) · (linear tent in t)
        //
        // That factor amplifies below the shocked node and damps above it, so
        // the profile is skewed toward the short side — at 36mo, halfway
        // between 12 and 60, the share is 0.83 rather than the 0.50 a
        // rate-space tent would give. Asserted as the formula, not a band,
        // because the skew is the thing a reader will get wrong.
        //
        // The formula is FIRST ORDER: it takes `ln(1+r) ≈ r` and ignores that
        // the shocked node's own rate enters `ln(DF)` non-linearly. Measured
        // deviation across these points is ≤ 0.002 of the shift, so the bound
        // below carries about 2.5× headroom over it — measured, as three
        // earlier specs in this line each had to learn.
        let share = |t: u32| delta(&up60, t) / dy;
        let predicted_below = |t: f64| (60.0 / t) * ((t - 12.0) / (60.0 - 12.0));
        let predicted_above = |t: f64| (60.0 / t) * ((120.0 - t) / (120.0 - 60.0));
        for t in [18u32, 24, 36, 48] {
            let got = share(t);
            let want = predicted_below(f64::from(t));
            assert!(
                (got - want).abs() < 5e-3,
                "{t}mo below the node: got {got:.4}, predicted {want:.4}"
            );
        }
        for t in [72u32, 90] {
            let got = share(t);
            let want = predicted_above(f64::from(t));
            assert!(
                (got - want).abs() < 5e-3,
                "{t}mo above the node: got {got:.4}, predicted {want:.4}"
            );
        }
        assert!(share(36) > 0.8, "skewed short: {} at 36mo", share(36));
        assert!(share(90) < 0.4, "damped long: {} at 90mo", share(90));

        // Shortest node: plateau below.
        let up12 = shift_curve_node(&curve, 12, dy);
        assert!((delta(&up12, 12) - dy).abs() < 1e-15);
        assert!(
            (delta(&up12, 1) - dy).abs() < 1e-15,
            "plateau below the first node"
        );
        assert!(delta(&up12, 60).abs() < 1e-15);

        // Longest node: plateau above — the 30y key rate is the whole long end.
        let up360 = shift_curve_node(&curve, 360, dy);
        assert!((delta(&up360, 360) - dy).abs() < 1e-15);
        assert!(
            (delta(&up360, 600) - dy).abs() < 1e-15,
            "plateau above the last node"
        );
        assert!(delta(&up360, 120).abs() < 1e-15);

        // Source untouched.
        assert_eq!(
            curve.tenors(),
            &[(12, 0.030), (60, 0.038), (120, 0.042), (360, 0.046)]
        );
    }

    /// REQ-704: the K single-node shifts sum to one parallel shift **at the
    /// nodes**.
    ///
    /// Weaker than the liability side's identity, deliberately. There the sum
    /// is exact at the nodes *and* the tent is linear in the same quantity the
    /// bootstrap consumes. Here each holding's rate comes through log-linear
    /// interpolation on discount factors, so node-level equality does not carry
    /// to every holding's term — which is why REQ-705 measures the
    /// reconciliation instead of asserting a tight bound.
    #[test]
    fn asset_key_rate_shifts_sum_to_a_parallel_shift_at_the_nodes() {
        let curve = YieldCurve::new(vec![(12, 0.030), (60, 0.038), (120, 0.042), (360, 0.046)]);
        let dy = 0.001;

        let mut summed = vec![0.0; curve.tenors().len()];
        for &(tenor, _) in curve.tenors() {
            let up = shift_curve_node(&curve, tenor, dy);
            for (i, &(_, r)) in up.tenors().iter().enumerate() {
                summed[i] += r - curve.tenors()[i].1;
            }
        }
        for (i, &(t, _)) in curve.tenors().iter().enumerate() {
            assert!(
                (summed[i] - dy).abs() < 1e-15,
                "tenor {t}: Σ single-node shifts = {}, parallel = {dy}",
                summed[i]
            );
        }
    }

    /// REQ-701 / REQ-705 / REQ-706: the vector, its reconciliation against the
    /// asset effective duration, and that it puts weight where the holdings sit.
    #[test]
    fn asset_key_rate_vector_reconciles_and_locates_the_holdings() {
        let curve = YieldCurve::new(vec![(12, 0.030), (60, 0.038), (120, 0.042), (360, 0.046)]);
        let model = BondPortfolioAssetModel::new();
        let dy = 0.001;

        let mut p = empty_portfolio(0.0);
        p.bonds.push(bond(100_000.0, 0.04, 60)); // exactly on a node
        p.bonds.push(bond(100_000.0, 0.05, 360)); // exactly on a node
        // And one OFF a node, so the reconciliation actually exercises the
        // interpolation. With on-node holdings only, each bond is touched by
        // exactly one key rate and the sum is machine-exact — which would make
        // this test pass without testing anything.
        p.bonds.push(bond(100_000.0, 0.045, 90));

        let vector = model.asset_key_rate_durations(&p, &curve, 0, dy);
        let eff = model.asset_effective_duration(&p, &curve, 0, dy);
        let sum: f64 = vector.iter().map(|(_, d)| d).sum();
        let gap = (sum - eff).abs();
        let rel = gap / eff.abs();
        println!("asset KRD vector:");
        for (t, d) in &vector {
            println!("  {t:>4}mo: {d:.6}");
        }
        println!("  Σ = {sum:.6}, effective = {eff:.6}, gap {gap:.3e} ({rel:.3e} relative)");

        assert_eq!(vector.len(), curve.tenors().len());
        // REQ-705: measured, with headroom. The residual is the log-DF
        // interpolation's non-linearity, not an error.
        assert!(
            rel < 1e-2,
            "Σ KRD {sum} vs effective {eff} — {rel:.3e} relative is larger than the \
             interpolation's non-linearity explains; suspect a tenor that stopped \
             being shifted before suspecting this bound"
        );

        // REQ-706: weight sits where the holdings do.
        let largest = |v: &[(u32, f64)]| {
            v.iter()
                .copied()
                .fold((0u32, f64::MIN), |a, b| if b.1 > a.1 { b } else { a })
                .0
        };
        let mut short_only = empty_portfolio(0.0);
        short_only.bonds.push(bond(100_000.0, 0.04, 24));
        let mut long_only = empty_portfolio(0.0);
        long_only.bonds.push(bond(100_000.0, 0.05, 360));
        let vs = model.asset_key_rate_durations(&short_only, &curve, 0, dy);
        let vl = model.asset_key_rate_durations(&long_only, &curve, 0, dy);
        println!("  short-only largest tenor: {}mo", largest(&vs));
        println!("  long-only  largest tenor: {}mo", largest(&vl));
        assert!(
            largest(&vs) < largest(&vl),
            "short book loads a shorter key rate than a long book"
        );
        assert_eq!(largest(&vl), 360, "a 30y-only book loads the 30y key rate");
    }

    /// REQ-608a: the bond model's duration report carries all three measures
    /// at the shift the liability side used, so both legs of each gap are
    /// comparable and the key-rate vector decomposes the effective duration it
    /// sits beside.
    #[test]
    fn bond_model_duration_report_carries_all_three_measures() {
        use crate::alm::asset_model::AssetModel;
        let curve = YieldCurve::new(vec![(12, 0.030), (60, 0.038), (120, 0.042), (360, 0.046)]);
        let model = BondPortfolioAssetModel::new();
        let mut p = empty_portfolio(0.0);
        p.bonds.push(bond(100_000.0, 0.04, 120));
        p.bonds.push(bond(100_000.0, 0.05, 90)); // off a node, so interpolation matters

        let report = model
            .duration_report(&p, &curve, 0, 0.001)
            .expect("the bond model reports durations");

        assert!(report.macaulay > 0.0);
        assert!(
            report.effective < report.macaulay,
            "effective is modified duration for fixed cash flows: {} vs {}",
            report.effective,
            report.macaulay
        );
        assert_eq!(report.key_rate.len(), curve.tenors().len());
        let sum: f64 = report.key_rate.iter().map(|(_, d)| d).sum();
        assert!(
            (sum - report.effective).abs() / report.effective < 1e-2,
            "Σ key-rate {sum} should reconcile with effective {}",
            report.effective
        );
    }

    /// R6 REQ-530/522/511: precedence (duration > rules > default), strict
    /// band boundary, the None-liability time-0 proxy, metric definitions,
    /// and first-match rule ordering.
    #[test]
    fn effective_allocation_precedence_and_metrics() {
        let curve = YieldCurve::new(vec![(12, 0.03), (60, 0.04), (120, 0.05)]);
        let strategy = strategy_with_buckets(r6_ladder(60));
        let rules = vec![
            AllocationRule {
                name: "rates_high".to_string(),
                when: Trigger {
                    metric: TriggerMetric::RateLevel,
                    op: TriggerOp::Gt,
                    threshold: 0.05,
                },
                allocation: r6_ladder(24),
            },
            AllocationRule {
                name: "steep".to_string(),
                when: Trigger {
                    metric: TriggerMetric::CurveSlope,
                    op: TriggerOp::Gt,
                    threshold: 0.01,
                },
                allocation: r6_ladder(120),
            },
        ];
        let dt = DurationTargeting {
            statistic: Default::default(),
            band: 1.5,
            lengthen: r6_ladder(360),
            shorten: r6_ladder(12),
            stochastic: None,
        };
        let model = BondPortfolioAssetModel::new()
            .with_strategy(strategy.clone())
            .with_dynamic(r6_dynamic(rules.clone(), Some(dt)));

        // Portfolio: one zero-coupon 5y bond ⇒ asset duration 5.0.
        let mut p = empty_portfolio(0.0);
        p.bonds.push(bond(100_000.0, 0.0, 60));

        let econ_low = econ_with_rate(1, 0.04, Some(curve.clone()));

        // None liability ⇒ duration targeting never fires (time-0 proxy);
        // slope = 0.05 − 0.03 = 0.02 > 0.01 ⇒ rule 'steep' (second) matches
        // because rule 1 (rate > 0.05) does not.
        let (ladder, src) = model.effective_allocation(&strategy, &p, &curve, &econ_low);
        assert_eq!(ladder[0].tenor_months, 120);
        assert_eq!(src, "rule:steep");

        // First match wins: rate 0.06 > 0.05 ⇒ rule 1 despite rule 2 also true.
        let econ_high = econ_with_rate(2, 0.06, Some(curve.clone()));
        let (ladder, src) = model.effective_allocation(&strategy, &p, &curve, &econ_high);
        assert_eq!(ladder[0].tenor_months, 24);
        assert_eq!(src, "rule:rates_high");

        // Liability present: gap = 8 − 5 = 3 > band 1.5 ⇒ lengthen beats rules.
        p.liability_duration = Some(8.0);
        let (ladder, src) = model.effective_allocation(&strategy, &p, &curve, &econ_high);
        assert_eq!(ladder[0].tenor_months, 360);
        assert_eq!(src, "duration_lengthen");

        // Inside the band (strict >): gap exactly at band ⇒ rules decide.
        p.liability_duration = Some(6.5); // gap = 1.5 = band, NOT > band
        let (_, src) = model.effective_allocation(&strategy, &p, &curve, &econ_high);
        assert_eq!(src, "rule:rates_high");

        // Assets too long ⇒ shorten.
        p.liability_duration = Some(2.0); // gap = −3 < −1.5
        let (ladder, src) = model.effective_allocation(&strategy, &p, &curve, &econ_low);
        assert_eq!(ladder[0].tenor_months, 12);
        assert_eq!(src, "duration_shorten");

        // No dynamic config: default ladder, byte-identical path.
        let plain = BondPortfolioAssetModel::new().with_strategy(strategy.clone());
        let (ladder, src) = plain.effective_allocation(&strategy, &p, &curve, &econ_high);
        assert_eq!(ladder[0].tenor_months, 60);
        assert_eq!(src, "default");

        // spread_width metric: pre-baseline ⇒ 0 (rule can't fire); with a
        // baseline the R3 delta drives it.
        let spread_rule = vec![AllocationRule {
            name: "wide".to_string(),
            when: Trigger {
                metric: TriggerMetric::SpreadWidth,
                op: TriggerOp::Gt,
                threshold: 0.015,
            },
            allocation: r6_ladder(36),
        }];
        let model_sw = BondPortfolioAssetModel::new()
            .with_strategy(strategy.clone())
            .with_dynamic(r6_dynamic(spread_rule, None));
        let mut pw = empty_portfolio(0.0);
        let mut econ_wide = econ_with_rate(3, 0.04, Some(curve.clone()));
        econ_wide.credit_spread = 0.03;
        // No baseline yet ⇒ width 0 ⇒ default.
        let (_, src) = model_sw.effective_allocation(&strategy, &pw, &curve, &econ_wide);
        assert_eq!(src, "default");
        pw.spread_baseline = Some(0.01); // width = 0.02 > 0.015
        let (ladder, src) = model_sw.effective_allocation(&strategy, &pw, &curve, &econ_wide);
        assert_eq!(ladder[0].tenor_months, 36);
        assert_eq!(src, "rule:wide");
    }

    /// R6 REQ-540: selection changes are recorded once (change-only) and
    /// purchases use the effective ladder.
    #[test]
    fn dynamic_selection_changes_record_once_and_drive_purchases() {
        let curve = test_curve();
        let strategy = strategy_with_buckets(r6_ladder(60));
        let rule = vec![AllocationRule {
            name: "rates_high".to_string(),
            when: Trigger {
                metric: TriggerMetric::RateLevel,
                op: TriggerOp::Gt,
                threshold: 0.05,
            },
            allocation: r6_ladder(24),
        }];
        let model = BondPortfolioAssetModel::new()
            .with_strategy(strategy)
            .with_dynamic(r6_dynamic(rule, None));

        let mut p = empty_portfolio(50_000.0);
        // Months 0,1 low; 2,3 high; 4 low again.
        for (m, rate) in [(0, 0.04), (1, 0.04), (2, 0.06), (3, 0.06), (4, 0.04)] {
            p.cash += 10_000.0;
            let mut econ = econ_with_rate(m, rate, Some(curve.clone()));
            econ.yield_curve = Some(curve.clone());
            model.process_cash_flows(&mut p, 0.0, &econ);
        }
        // Changes: (0: None→default), (2: default→rule), (4: rule→default).
        assert_eq!(p.dynamic_events.len(), 3, "{:?}", p.dynamic_events);
        assert_eq!(p.dynamic_events[1].0, 2);
        assert_eq!(p.dynamic_events[1].2, "rule:rates_high");
        assert_eq!(p.dynamic_events[2].0, 4);
        // Purchases at months 2/3 bought the 24mo rule ladder.
        assert!(
            p.bonds
                .iter()
                .any(|b| b.purchase_month == 2 && b.remaining_months >= 22)
        );
        assert!(
            p.bonds
                .iter()
                .filter(|b| b.purchase_month == 2)
                .all(|b| b.remaining_months <= 24)
        );
    }

    /// REQ-130: earned rate nets each holding's AG 53 charges; zero-charge
    /// holdings contribute exactly as before.
    #[test]
    fn earned_rate_nets_ag53_charges() {
        let model = BondPortfolioAssetModel::new();
        let mut charged = bond(1_000_000.0, 0.07, 60);
        charged.default_charge = 0.009;
        charged.expense_charge = 0.0035;
        let clean = bond(1_000_000.0, 0.04, 120);

        let portfolio = AssetPortfolio {
            cash: 0.0,
            book_value: 2_000_000.0,
            market_value: 2_000_000.0,
            bonds: vec![charged, clean],
            mbs: Vec::new(),
            swaps: Vec::new(),
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        };
        let econ = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.0,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        };
        let expected = (1_000_000.0 * (0.07 - 0.0125) + 1_000_000.0 * 0.04) / 2_000_000.0;
        assert!((model.earned_rate(&portfolio, &econ) - expected).abs() < 1e-12);
    }

    /// REQ-135: registry-class holdings without a spread-table curve value at
    /// their recorded purchase spread; non-registry holdings keep the exact
    /// legacy chain (here: no table ⇒ 0.0 spread).
    #[test]
    fn valuation_falls_back_to_purchase_spread_for_registry_classes() {
        let curve = test_curve();
        let mut classes = BTreeMap::new();
        classes.insert("direct_lending".to_string(), direct_lending_spec());
        let model = BondPortfolioAssetModel::new().with_asset_classes(classes);

        let mut class_bond = bond(1_000_000.0, 0.06, 60);
        class_bond.asset_class = "direct_lending".to_string();
        class_bond.purchase_spread = 0.0225;
        let legacy_bond = bond(1_000_000.0, 0.06, 60);

        let mut portfolio = AssetPortfolio {
            cash: 0.0,
            book_value: 2_000_000.0,
            market_value: 0.0,
            bonds: vec![class_bond.clone(), legacy_bond.clone()],
            mbs: Vec::new(),
            swaps: Vec::new(),
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        };
        let econ = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.0,
            yield_curve: Some(curve.clone()),
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        };
        model.month_end_valuation(&mut portfolio, &econ);

        let expected = class_bond.market_value_with_spread(&curve, 0.0225)
            + legacy_bond.market_value_with_spread(&curve, 0.0);
        assert!(
            (portfolio.market_value - expected).abs() < 1e-6,
            "class holding must value at purchase_spread, legacy at 0.0: \
             got {}, expected {expected}",
            portfolio.market_value
        );
        // The class holding is genuinely discounted harder than the legacy one.
        assert!(
            class_bond.market_value_with_spread(&curve, 0.0225)
                < legacy_bond.market_value_with_spread(&curve, 0.0)
        );
    }

    #[test]
    fn bond_monthly_coupon_income() {
        let bond = bond(1_000_000.0, 0.04, 120);
        // Annual coupon = 40,000. Semiannual = 20,000. Monthly = 3,333.33...
        let expected = 1_000_000.0 * 0.04 / 12.0;
        assert!(
            (bond.monthly_coupon_income() - expected).abs() < 0.01,
            "Monthly coupon: expected {expected}, got {}",
            bond.monthly_coupon_income()
        );
    }

    #[test]
    fn bond_market_value_at_par_when_coupon_equals_market() {
        // When coupon rate equals the market rate for the tenor, MV ≈ par
        let curve = test_curve();
        let rate_5yr = curve.rate_at(60);
        let bond = bond(1_000_000.0, rate_5yr, 60);
        let mv = bond.market_value(&curve);
        // Should be close to par (small deviation from discrete vs continuous)
        let pct_diff = ((mv - 1_000_000.0) / 1_000_000.0).abs();
        assert!(
            pct_diff < 0.005,
            "MV should be near par when coupon=market rate, got {mv} ({:.3}% off)",
            pct_diff * 100.0
        );
    }

    #[test]
    fn bond_market_value_above_par_when_coupon_above_market() {
        // A bond with a 6% coupon in a ~4% market should trade above par
        let curve = test_curve();
        let b = bond(1_000_000.0, 0.06, 120);
        let mv = b.market_value(&curve);
        assert!(
            mv > 1_000_000.0,
            "High-coupon bond should trade above par, got {mv}"
        );
    }

    #[test]
    fn bond_market_value_below_par_when_coupon_below_market() {
        // A bond with a 2% coupon in a ~4% market should trade below par
        let curve = test_curve();
        let b = bond(1_000_000.0, 0.02, 120);
        let mv = b.market_value(&curve);
        assert!(
            mv < 1_000_000.0,
            "Low-coupon bond should trade below par, got {mv}"
        );
    }

    #[test]
    fn earned_rate_is_weighted_average_coupon() {
        let portfolio = AssetPortfolio {
            cash: 0.0,
            book_value: 2_000_000.0,
            market_value: 2_000_000.0,
            bonds: vec![bond(1_000_000.0, 0.04, 60), bond(1_000_000.0, 0.05, 120)],
            mbs: Vec::new(),
            swaps: Vec::new(),
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        };

        let model = BondPortfolioAssetModel::new();
        let econ = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        };

        // Weighted avg: (1M * 4% + 1M * 5%) / 2M = 4.5%
        let earned = model.earned_rate(&portfolio, &econ);
        assert!(
            (earned - 0.045).abs() < 1e-12,
            "Expected 4.5%, got {earned}"
        );
    }

    #[test]
    fn earned_rate_excludes_policy_loans() {
        // Earned-rate feature (T-021): policy-loan balances must NOT enter the
        // earned-rate calc — loan interest is a liability-side transfer (the
        // two-pool crediting mechanism), and crediting it as portfolio earnings
        // would over-credit policyholders. A portfolio with a large policy-loan
        // balance must yield the same earned rate as the bonds alone.
        let model = BondPortfolioAssetModel::new();
        let econ = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        };
        let bonds_only = AssetPortfolio {
            cash: 0.0,
            book_value: 1_000_000.0,
            market_value: 1_000_000.0,
            bonds: vec![bond(1_000_000.0, 0.045, 120)],
            mbs: Vec::new(),
            swaps: Vec::new(),
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        };
        let with_loans = AssetPortfolio {
            policy_loans: 500_000.0,
            ..bonds_only.clone()
        };
        let r_no_loans = model.earned_rate(&bonds_only, &econ);
        let r_with_loans = model.earned_rate(&with_loans, &econ);
        assert!((r_no_loans - 0.045).abs() < 1e-12, "got {r_no_loans}");
        assert!(
            (r_with_loans - r_no_loans).abs() < 1e-12,
            "policy loans must not change the earned rate: {r_with_loans} vs {r_no_loans}"
        );
    }

    #[test]
    fn earned_rate_zero_when_no_bonds() {
        let portfolio = AssetPortfolio {
            cash: 1_000_000.0,
            book_value: 1_000_000.0,
            market_value: 1_000_000.0,
            bonds: vec![],
            mbs: Vec::new(),
            swaps: Vec::new(),
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        };
        let model = BondPortfolioAssetModel::new();
        let econ = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        };
        assert!((model.earned_rate(&portfolio, &econ)).abs() < 1e-12);
    }

    #[test]
    fn reinvestment_creates_new_bonds() {
        let model = BondPortfolioAssetModel::new();
        let curve = test_curve();

        let mut portfolio = AssetPortfolio {
            cash: 100_000.0,
            book_value: 100_000.0,
            market_value: 100_000.0,
            bonds: vec![],
            mbs: Vec::new(),
            swaps: Vec::new(),
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        };

        let econ = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: Some(curve),
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        };

        // Process zero net cash flow — should trigger reinvestment of excess cash
        model.process_cash_flows(&mut portfolio, 0.0, &econ);

        assert!(
            !portfolio.bonds.is_empty(),
            "Should have created bonds from reinvestment"
        );
        // Cash should be near threshold
        assert!(
            portfolio.cash < 1_100.0,
            "Cash should be near threshold, got {}",
            portfolio.cash
        );
    }

    #[test]
    fn matured_bonds_return_par_to_cash() {
        let model = BondPortfolioAssetModel {
            reinvestment_threshold: f64::MAX, // disable reinvestment for this test
            ..BondPortfolioAssetModel::new()
        };

        let mut portfolio = AssetPortfolio {
            cash: 0.0,
            book_value: 1_000_000.0,
            market_value: 1_000_000.0,
            bonds: vec![bond(1_000_000.0, 0.04, 1)],
            mbs: Vec::new(),
            swaps: Vec::new(),
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        };

        let econ = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        };

        model.process_cash_flows(&mut portfolio, 0.0, &econ);

        assert!(portfolio.bonds.is_empty(), "Matured bond should be removed");
        // Cash = coupon income + matured par
        let monthly_coupon = 1_000_000.0 * 0.04 / 12.0;
        assert!(
            (portfolio.cash - (monthly_coupon + 1_000_000.0)).abs() < 0.01,
            "Cash should be coupon + par, got {}",
            portfolio.cash
        );
    }

    #[test]
    fn liquidation_sells_shortest_bonds_first() {
        let model = BondPortfolioAssetModel {
            reinvestment_threshold: f64::MAX, // disable reinvestment
            ..BondPortfolioAssetModel::new()
        };

        let mut portfolio = AssetPortfolio {
            cash: 0.0,
            book_value: 3_000_000.0,
            market_value: 3_000_000.0,
            bonds: vec![
                bond(500_000.0, 0.04, 120), // 10-year
                bond(500_000.0, 0.04, 24),  // 2-year (shortest)
                bond(500_000.0, 0.04, 60),  // 5-year
            ],
            mbs: Vec::new(),
            swaps: Vec::new(),
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        };

        let econ = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        };

        // Large negative cash flow should trigger liquidation
        model.process_cash_flows(&mut portfolio, -600_000.0, &econ);

        // Should have sold the 2-year bond (500K) — not enough, then 5-year
        // After coupon income (~5K/month on remaining bonds) + selling bonds
        assert!(
            portfolio.cash >= 0.0,
            "Cash should be non-negative after liquidation, got {}",
            portfolio.cash
        );
        // The 10-year bond should still be there (it's the longest)
        assert!(
            portfolio.bonds.iter().any(|b| b.remaining_months > 100),
            "Longest bond should survive liquidation"
        );
    }

    #[test]
    fn build_initial_portfolio_creates_correct_ladder() {
        let curve = test_curve();
        let allocation = ReinvestmentAllocation::default();
        let bonds =
            BondPortfolioAssetModel::build_initial_portfolio(10_000_000.0, &allocation, &curve);

        assert_eq!(bonds.len(), 4, "Should have 4 bonds in the ladder");

        let total_par: f64 = bonds.iter().map(|b| b.par_value).sum();
        assert!(
            (total_par - 10_000_000.0).abs() < 1.0,
            "Total par should equal investment amount"
        );

        // Check the 5-year bond gets 40%
        let five_yr = bonds.iter().find(|b| b.remaining_months == 60).unwrap();
        assert!(
            (five_yr.par_value - 4_000_000.0).abs() < 1.0,
            "5-year bond should be 40% = 4M"
        );

        // Coupon rates should match the curve
        for bond in &bonds {
            let expected_rate = curve.rate_at(bond.remaining_months);
            assert!(
                (bond.coupon_rate - expected_rate).abs() < 1e-12,
                "Coupon rate should match curve rate for tenor {}",
                bond.remaining_months
            );
        }
    }

    #[test]
    fn month_end_valuation_reflects_yield_curve() {
        let model = BondPortfolioAssetModel::new();
        let curve = test_curve();

        let mut portfolio = AssetPortfolio {
            cash: 100_000.0,
            book_value: 1_100_000.0,
            market_value: 0.0,
            bonds: vec![bond(1_000_000.0, 0.06, 120)],
            mbs: Vec::new(),
            swaps: Vec::new(),
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        };

        let econ = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: Some(curve),
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        };

        model.month_end_valuation(&mut portfolio, &econ);

        // High-coupon bond should push MV above book
        assert!(
            portfolio.market_value > portfolio.book_value,
            "MV ({}) should exceed BV ({}) for above-market coupon",
            portfolio.market_value,
            portfolio.book_value
        );
    }
}
