//! Reinvestment strategy for ALM asset portfolios.
//!
//! Controls how excess cash is invested and how the cash buffer is maintained
//! relative to liability obligations. Replaces the simple threshold-based
//! reinvestment with a strategy that considers:
//!
//! - **Cash target**: maintain a buffer relative to projected outflows
//! - **Tenor allocation**: weighted bucket targets for new purchases
//! - **Credit quality**: rating and asset class for new purchases
//! - **Duration target**: optional target duration for the overall portfolio

use crate::alm::mbs::PrepaymentModel;
use flexible_engine::duration_stats::{ConvergenceRule, EffectiveDurationConfig, KeyRateConfig};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// Reinvestment strategy configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReinvestmentStrategy {
    /// How to determine the cash buffer target.
    pub cash_target: CashTargetMethod,
    /// Tenor allocation for new bond purchases (weights should sum to 1.0).
    pub allocation: Vec<AllocationBucket>,
    /// NAIC rating for new purchases (default: "2").
    pub purchase_rating: String,
    /// Asset class for new purchases (default: "Corporate").
    pub purchase_asset_class: String,
    /// Minimum cash floor — never invest below this absolute amount.
    /// Prevents forced selling to meet a zero-cash reinvestment.
    pub minimum_cash: f64,
}

/// How to determine the target cash level.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum CashTargetMethod {
    /// Fixed dollar amount (e.g., $1,000 for testing).
    Fixed(f64),
    /// Months of projected liability outflows to hold as cash.
    /// Uses the prior month's net cash flow (annualized) as the outflow estimate.
    MonthsOfOutflow {
        /// Number of months of outflows to hold (e.g., 3 = one quarter).
        months: f64,
    },
    /// Percentage of total account value.
    PctOfAccountValue(f64),
    /// Percentage of total assets (book value).
    PctOfAssets(f64),
}

/// A single bucket in the reinvestment allocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllocationBucket {
    /// Tenor in months for new bonds (e.g., 60 = 5-year).
    pub tenor_months: u32,
    /// Weight of this bucket (all weights should sum to 1.0).
    pub weight: f64,
    /// Optional label (e.g., "5-year Corporate").
    pub label: Option<String>,
    /// Asset-class registry reference (reinvest-asset-classes R2). `None` =
    /// legacy behavior: the strategy's `purchase_rating` /
    /// `purchase_asset_class` priced via the credit-spread table.
    /// `Some(name)` must resolve in `ReinvestmentConfig.asset_classes`
    /// (validated; REQ-105).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
}

/// Liquidity tier of an asset class (BMA SBA classification). Schema-only in
/// R2 — carried so R5's forced-sale candidate filter has it to consume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiquidityTier {
    Liquid,
    Restricted,
    /// Excluded from forced-sale candidates under stress (BMA "unsellable").
    StressUnsellable,
}

/// One entry-spread node: decimal spread over the scenario base (treasury)
/// curve at a tenor. Externally calibrated (yield-sourcing framework §1);
/// the engine never fits these (NFR-005).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenorSpread {
    /// Tenor in months.
    pub tenor_months: u32,
    /// Decimal spread over the base curve (e.g. 0.0225 = 225 bps).
    pub spread: f64,
}

/// Asset-class characteristics for reinvestment purchases
/// (reinvest-asset-classes R2 — see `spec/reinvest-asset-classes/`).
///
/// The AG 53 fields (`p_default`, `recovery`, `investment_expense`) are
/// **required** — no serde defaults — so a net yield is always derivable:
/// `Y_net = Y_gross − p_default·(1 − recovery) − investment_expense`
/// (decision `plan-reinvest-ag53-schema-506`: defensibility as schema).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetClassSpec {
    /// NAIC rating recorded on purchases (and used for credit-spread-table
    /// valuation grading when a matching curve exists).
    pub rating: String,
    /// Entry-spread pick-up by tenor, over the scenario base curve.
    pub entry_spreads: Vec<TenorSpread>,
    /// Annual probability of default (decimal). REQUIRED (AG 53).
    pub p_default: f64,
    /// Expected recovery rate in `[0, 1]`. REQUIRED (AG 53).
    pub recovery: f64,
    /// Annual incremental investment/sourcing expense (decimal). REQUIRED (AG 53).
    pub investment_expense: f64,
    /// PHNY classification: equity-like ⇒ 7% all-in net-yield review
    /// threshold; otherwise the 3% net-spread threshold applies.
    #[serde(default)]
    pub equity_like: bool,
    /// Liquidity tier (consumed by R5's BMA constraint; schema-only in R2).
    pub liquidity_tier: LiquidityTier,
    /// Sensitivity of the purchase spread to movements in the scenario
    /// public-credit series (reinvest-scenario-yields R3, framework §2):
    /// `spliced = clamp(entry_spread + spread_beta × (S_t − S_0), floor, cap)`.
    /// 0.0 (default) = static R2 pricing; negative = inverse sensitivity.
    /// Externally calibrated — the engine never fits (decision 505).
    #[serde(default)]
    pub spread_beta: f64,
    /// Floor on the SPLICED total spread (absent ⇒ 0.0 — no negative
    /// all-in spread).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spread_floor: Option<f64>,
    /// Cap on the SPLICED total spread (absent ⇒ uncapped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spread_cap: Option<f64>,
    /// Cash-flow structure this class's purchases take
    /// (reinvest-cash-flow-structures R4). `Bullet` (default) is exactly
    /// the R2/R3 behavior.
    #[serde(default)]
    pub structure: CashFlowStructure,
    /// PIK toggle (Bullet/Floating only — validated): `fraction` of the
    /// coupon capitalizes into principal, always or only while the scenario
    /// reference rate exceeds `rate_trigger`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pik: Option<PikConfig>,
}

/// Cash-flow structure for class-routed purchases (R4, framework §3).
///
/// Internally tagged (`kind = "floating"`) for TOML ergonomics, using strict
/// per-variant key validation (`#630` CFG-02) so unknown or misspelled keys
/// inside a structure table fail loudly at parse time.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum CashFlowStructure {
    /// Fixed coupon, principal at maturity (R2/R3 behavior).
    #[default]
    Bullet,
    /// Coupon = scenario reference (short) rate + the margin locked at
    /// purchase (the R3-spliced spread), reset every `reset_interval_months`.
    Floating {
        /// Reset interval in months (1 = monthly, 3 = quarterly).
        reset_interval_months: u32,
    },
    /// Amortizing private credit as a parameterized `MbsHolding`. The
    /// `DefaultModel` is DERIVED from the class AG 53 fields
    /// (`base_cdr = p_default`, `loss_severity = 1 − recovery`) — these
    /// keys override only the shape parameters (REQ-330/331).
    Amortizing {
        /// Prepayment behavior (PSA speed, refi sensitivity, burnout…).
        #[serde(default)]
        prepayment: PrepaymentModel,
        /// CDR seasoning ramp override (months; default 36).
        #[serde(default)]
        ramp_months: Option<u32>,
        /// Recovery lag override (months; default 12).
        #[serde(default)]
        recovery_lag_months: Option<u32>,
        /// Annualized CDR cap override (default 0.50).
        #[serde(default)]
        max_cdr: Option<f64>,
    },
}

impl<'de> Deserialize<'de> for CashFlowStructure {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case", tag = "kind")]
        enum Raw {
            Bullet,
            Floating {
                reset_interval_months: u32,
            },
            Amortizing {
                #[serde(default)]
                prepayment: PrepaymentModel,
                #[serde(default)]
                ramp_months: Option<u32>,
                #[serde(default)]
                recovery_lag_months: Option<u32>,
                #[serde(default)]
                max_cdr: Option<f64>,
            },
        }

        let raw: Raw = actuarial_math::common::deserialize_strict_tagged(
            deserializer,
            "kind",
            &["bullet", "floating", "amortizing"],
            |v| match v {
                "bullet" => Some(&[]),
                "floating" => Some(&["reset_interval_months"]),
                "amortizing" => Some(&[
                    "prepayment",
                    "ramp_months",
                    "recovery_lag_months",
                    "max_cdr",
                ]),
                _ => None,
            },
        )?;
        Ok(match raw {
            Raw::Bullet => Self::Bullet,
            Raw::Floating {
                reset_interval_months,
            } => Self::Floating {
                reset_interval_months,
            },
            Raw::Amortizing {
                prepayment,
                ramp_months,
                recovery_lag_months,
                max_cdr,
            } => Self::Amortizing {
                prepayment,
                ramp_months,
                recovery_lag_months,
                max_cdr,
            },
        })
    }
}

/// PIK toggle (reinvest-cash-flow-structures R4): `fraction` of the coupon
/// capitalizes into principal — always when `rate_trigger` is absent, or
/// only in months where the scenario reference rate exceeds it (a
/// borrower-stress proxy). Changes cash timing, never the earned rate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PikConfig {
    /// Share of the coupon that capitalizes, in `(0, 1]`.
    pub fraction: f64,
    /// PIK activates only while `risk_free_rate > rate_trigger`
    /// (absent ⇒ always active).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_trigger: Option<f64>,
}

impl AssetClassSpec {
    /// Entry spread at a tenor: linear interpolation between declared nodes,
    /// flat extrapolation outside the declared range (the same semantics as
    /// `CreditSpreadTable` per-tenor curves).
    pub fn entry_spread_at(&self, tenor_months: u32) -> f64 {
        let nodes = &self.entry_spreads;
        if nodes.is_empty() {
            return 0.0; // unreachable post-validation; defensive
        }
        let t = tenor_months;
        if t <= nodes[0].tenor_months {
            return nodes[0].spread;
        }
        if t >= nodes[nodes.len() - 1].tenor_months {
            return nodes[nodes.len() - 1].spread;
        }
        for [lo, hi] in nodes.array_windows() {
            if t >= lo.tenor_months && t <= hi.tenor_months {
                let frac =
                    (t - lo.tenor_months) as f64 / (hi.tenor_months - lo.tenor_months) as f64;
                return lo.spread + (hi.spread - lo.spread) * frac;
            }
        }
        nodes[nodes.len() - 1].spread // unreachable; defensive
    }

    /// AG 53 annual default charge: `p_default × (1 − recovery)`.
    pub fn default_charge(&self) -> f64 {
        self.p_default * (1.0 - self.recovery)
    }

    /// AG 53 net spread over the base curve at a tenor:
    /// `entry_spread − default_charge − investment_expense`.
    pub fn net_spread_at(&self, tenor_months: u32) -> f64 {
        self.entry_spread_at(tenor_months) - self.default_charge() - self.investment_expense
    }

    /// Scenario-spliced total spread (reinvest-scenario-yields R3):
    /// `clamp(entry_spread_at(tenor) + spread_beta × delta, floor, cap)`
    /// where `delta = S_t − S_0` of the public-credit series. With
    /// `spread_beta == 0.0` this is the identity on the (non-negative)
    /// entry spread — REQ-212's bit-compatibility is structural.
    pub fn spliced_spread_at(&self, tenor_months: u32, delta: f64) -> f64 {
        let raw = self.entry_spread_at(tenor_months) + self.spread_beta * delta;
        let floored = raw.max(self.spread_floor.unwrap_or(0.0));
        match self.spread_cap {
            Some(cap) => floored.min(cap),
            None => floored,
        }
    }
}

/// AG 53 "Projected High Net Yield" review thresholds. Defaults are the
/// regulatory constants; overridable for sensitivity analysis only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhnyThresholds {
    /// Net-spread review threshold for non-equity-like classes (default 3%).
    #[serde(default = "default_net_spread_max")]
    pub net_spread_max: f64,
    /// All-in net-yield review threshold for equity-like classes (default 7%).
    #[serde(default = "default_net_yield_max")]
    pub net_yield_max: f64,
}

fn default_net_spread_max() -> f64 {
    0.03
}

fn default_net_yield_max() -> f64 {
    0.07
}

impl Default for PhnyThresholds {
    fn default() -> Self {
        Self {
            net_spread_max: default_net_spread_max(),
            net_yield_max: default_net_yield_max(),
        }
    }
}

/// Which AG 53 PHNY measure a flag crossed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhnyMeasure {
    /// Net spread over base (non-equity-like classes; 3% default threshold).
    NetSpread,
    /// All-in net yield (equity-like classes; 7% default threshold).
    NetYield,
}

/// One AG 53 PHNY review-threshold crossing (reinvest-asset-classes R2).
/// A review trigger for documented-rationale duty — never an error.
#[derive(Debug, Clone, PartialEq)]
pub struct PhnyFlag {
    /// Affinity-group key whose resolved strategy allocates this class.
    pub group: String,
    /// Asset-class registry name.
    pub class: String,
    /// Allocated tenor at which the threshold was crossed.
    pub tenor_months: u32,
    /// Which measure crossed.
    pub measure: PhnyMeasure,
    /// Measured value (decimal).
    pub value: f64,
    /// Threshold it exceeded (decimal).
    pub threshold: f64,
}

impl PhnyFlag {
    /// Stable map key for manifest surfacing: `<group>/<class>@<tenor>mo`.
    pub fn key(&self) -> String {
        format!("{}/{}@{}mo", self.group, self.class, self.tenor_months)
    }

    /// Human-readable crossing summary, e.g. `net_spread 3.4% > 3%`.
    pub fn summary(&self) -> String {
        let name = match self.measure {
            PhnyMeasure::NetSpread => "net_spread",
            PhnyMeasure::NetYield => "net_yield",
        };
        format!(
            "{name} {}% > {}%",
            fmt_num(self.value * 100.0),
            fmt_num(self.threshold * 100.0)
        )
    }
}

/// First-crossing AG 53 PHNY event recorded at purchase time
/// (reinvest-scenario-yields R3). Lives on `AssetPortfolio.phny_events`
/// (hence serde) until the ALM orchestrator drains it into diagnostics at
/// month end; one event per (class, tenor) per portfolio — the recorded
/// month is the first crossing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhnyPurchaseEvent {
    /// Asset-class registry name.
    pub class: String,
    /// Purchase tenor.
    pub tenor_months: u32,
    /// First crossing month.
    pub month: u32,
    /// Which measure crossed.
    pub measure: PhnyMeasure,
    /// Measured value (decimal) at the crossing.
    pub value: f64,
    /// Threshold it exceeded.
    pub threshold: f64,
}

impl PhnyPurchaseEvent {
    /// Human-readable crossing summary, e.g. `net_spread 3.4% > 3%`.
    pub fn summary(&self) -> String {
        let name = match self.measure {
            PhnyMeasure::NetSpread => "net_spread",
            PhnyMeasure::NetYield => "net_yield",
        };
        format!(
            "{name} {}% > {}%",
            fmt_num(self.value * 100.0),
            fmt_num(self.threshold * 100.0)
        )
    }
}

/// Evaluate the AG 53 PHNY review thresholds for every `(group, class,
/// allocated tenor)` in the resolved configuration, against the month-0 base
/// curve (`base_rate_at`). Pure; both engine paths call it at run setup.
///
/// R2 limitation (documented, revisited in R3): spreads are static config, so
/// the net-spread test is exact for the whole projection, while the
/// equity-like net-yield test is evaluated at the month-0 curve only — a
/// crossing that emerges on high-rate scenario paths mid-projection is not
/// flagged until spreads become scenario-dynamic in R3.
pub fn evaluate_phny(
    cfg: &ReinvestmentConfig,
    group_keys: &[String],
    base_rate_at: impl Fn(u32) -> f64,
) -> Vec<PhnyFlag> {
    let thresholds = cfg.phny.clone().unwrap_or_default();
    let mut flags = Vec::new();
    for group in group_keys {
        let Some(strategy) = cfg.resolve_for(group) else {
            continue;
        };
        for bucket in &strategy.allocation {
            let Some(class) = &bucket.class else {
                continue;
            };
            let Some(spec) = cfg.asset_classes.get(class) else {
                continue; // validate() rejects this before projection
            };
            let tenor = bucket.tenor_months;
            let net_spread = spec.net_spread_at(tenor);
            if spec.equity_like {
                let net_yield = base_rate_at(tenor) + net_spread;
                if net_yield > thresholds.net_yield_max {
                    flags.push(PhnyFlag {
                        group: group.clone(),
                        class: class.clone(),
                        tenor_months: tenor,
                        measure: PhnyMeasure::NetYield,
                        value: net_yield,
                        threshold: thresholds.net_yield_max,
                    });
                }
            } else if net_spread > thresholds.net_spread_max {
                flags.push(PhnyFlag {
                    group: group.clone(),
                    class: class.clone(),
                    tenor_months: tenor,
                    measure: PhnyMeasure::NetSpread,
                    value: net_spread,
                    threshold: thresholds.net_spread_max,
                });
            }
        }
    }
    flags
}

/// Context for computing the cash target each month.
pub struct CashTargetContext {
    /// Net cash flow from the prior month (negative = net outflow).
    pub prior_net_cash_flow: f64,
    /// Total account value across all policies.
    pub total_account_value: f64,
    /// Total portfolio book value.
    pub total_book_value: f64,
}

impl ReinvestmentStrategy {
    /// Compute the target cash level for this month.
    pub fn target_cash(&self, ctx: &CashTargetContext) -> f64 {
        let target = match &self.cash_target {
            CashTargetMethod::Fixed(amount) => *amount,
            CashTargetMethod::MonthsOfOutflow { months } => {
                // Use prior month net CF as outflow estimate.
                // If net CF is positive (premiums > claims), use a minimum floor.
                let monthly_outflow = (-ctx.prior_net_cash_flow).max(0.0);
                monthly_outflow * months
            }
            CashTargetMethod::PctOfAccountValue(pct) => ctx.total_account_value * pct,
            CashTargetMethod::PctOfAssets(pct) => ctx.total_book_value * pct,
        };
        target.max(self.minimum_cash)
    }

    /// Amount available for reinvestment (cash above target).
    /// Returns 0 if cash is at or below target.
    pub fn investable_cash(&self, current_cash: f64, ctx: &CashTargetContext) -> f64 {
        let target = self.target_cash(ctx);
        (current_cash - target).max(0.0)
    }

    /// Standard insurance company reinvestment strategy.
    ///
    /// - Cash target: 3 months of outflows
    /// - Allocation: 40% 5yr, 30% 10yr, 20% 2yr, 10% 30yr
    /// - Purchase quality: NAIC 2, Corporate
    /// - Minimum cash: $10,000
    pub fn standard() -> Self {
        Self {
            cash_target: CashTargetMethod::MonthsOfOutflow { months: 3.0 },
            allocation: vec![
                AllocationBucket {
                    tenor_months: 24,
                    weight: 0.20,
                    label: Some("2-year".into()),
                    class: None,
                },
                AllocationBucket {
                    tenor_months: 60,
                    weight: 0.40,
                    label: Some("5-year".into()),
                    class: None,
                },
                AllocationBucket {
                    tenor_months: 120,
                    weight: 0.30,
                    label: Some("10-year".into()),
                    class: None,
                },
                AllocationBucket {
                    tenor_months: 360,
                    weight: 0.10,
                    label: Some("30-year".into()),
                    class: None,
                },
            ],
            purchase_rating: "2".to_string(),
            purchase_asset_class: "Corporate".to_string(),
            minimum_cash: 10_000.0,
        }
    }

    /// Conservative strategy: higher cash buffer, shorter duration.
    pub fn conservative() -> Self {
        Self {
            cash_target: CashTargetMethod::MonthsOfOutflow { months: 6.0 },
            allocation: vec![
                AllocationBucket {
                    tenor_months: 12,
                    weight: 0.30,
                    label: Some("1-year".into()),
                    class: None,
                },
                AllocationBucket {
                    tenor_months: 36,
                    weight: 0.40,
                    label: Some("3-year".into()),
                    class: None,
                },
                AllocationBucket {
                    tenor_months: 60,
                    weight: 0.20,
                    label: Some("5-year".into()),
                    class: None,
                },
                AllocationBucket {
                    tenor_months: 120,
                    weight: 0.10,
                    label: Some("10-year".into()),
                    class: None,
                },
            ],
            purchase_rating: "1".to_string(),
            purchase_asset_class: "Corporate".to_string(),
            minimum_cash: 50_000.0,
        }
    }

    /// Simple fixed threshold (backward-compatible with original behavior).
    pub fn fixed_threshold(threshold: f64) -> Self {
        Self {
            cash_target: CashTargetMethod::Fixed(threshold),
            allocation: vec![
                AllocationBucket {
                    tenor_months: 24,
                    weight: 0.20,
                    label: None,
                    class: None,
                },
                AllocationBucket {
                    tenor_months: 60,
                    weight: 0.40,
                    label: None,
                    class: None,
                },
                AllocationBucket {
                    tenor_months: 120,
                    weight: 0.30,
                    label: None,
                    class: None,
                },
                AllocationBucket {
                    tenor_months: 360,
                    weight: 0.10,
                    label: None,
                    class: None,
                },
            ],
            purchase_rating: "1".to_string(),
            purchase_asset_class: "Corporate".to_string(),
            minimum_cash: threshold,
        }
    }
}

impl Default for ReinvestmentStrategy {
    fn default() -> Self {
        Self::standard()
    }
}

/// Audit label for affinity groups with no resolved reinvestment strategy
/// (legacy fixed-threshold behavior, `BondPortfolioAssetModel.strategy = None`).
pub const LEGACY_THRESHOLD_LABEL: &str = "legacy_threshold";

/// Run-config `reinvestment` section selecting reinvestment strategies per
/// affinity group (reinvest-config R1 — see `spec/reinvest-config/`).
///
/// Selection only: resolution picks *which* [`ReinvestmentStrategy`] each
/// group's `BondPortfolioAssetModel` runs; strategy mechanics are unchanged.
/// An absent section (or a group resolving to `None`) keeps the legacy
/// fixed-threshold behavior, byte-identical to pre-feature runs.
///
/// `deny_unknown_fields`: a typo'd key (e.g. `defaults`) must fail the parse,
/// not silently produce an empty config that no-ops.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReinvestmentConfig {
    /// Strategy applied to every group without an explicit override.
    /// `None` ⇒ groups without overrides keep legacy threshold behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<ReinvestmentStrategy>,
    /// Per-affinity-group overrides keyed by `product_key`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub overrides: HashMap<String, ReinvestmentStrategy>,
    /// Asset-class registry (reinvest-asset-classes R2): class name →
    /// characteristics. Referenced by `AllocationBucket.class`; a referenced
    /// name that is absent here is a validation error, never a silent
    /// legacy fallback.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub asset_classes: BTreeMap<String, AssetClassSpec>,
    /// AG 53 PHNY review-threshold overrides (defaults 3% net spread /
    /// 7% net yield). Sensitivity use only — the defaults are regulatory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phny: Option<PhnyThresholds>,
    /// Tolerance for the NAER consistency check (reinvest-scenario-yields
    /// R3, REQ-230/231): warn when a basis's `EarnedRateSpec::Naer`
    /// default/expense charge diverges from the allocation-weighted class
    /// charges by more than this. Absent ⇒ 25 bps (0.0025). Warn-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub naer_tolerance: Option<f64>,
    /// Forced-sale behavior (reinvest-liquidation R5). Absent (the default)
    /// ⇒ the legacy par-sale arm, byte-identical to pre-R5 runs; present ⇒
    /// market-value sales with the configured priority and the BMA
    /// liquidity-tier constraint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liquidation: Option<LiquidationConfig>,
    /// Dynamic allocation layer (reinvest-dynamic-strategy R6): scenario-
    /// state rules + liability-duration targeting select the effective
    /// purchase ladder per block-month. Absent ⇒ the strategy's own ladder,
    /// byte-identical to pre-R6 runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic: Option<DynamicStrategyConfig>,
}

/// Scenario-state metric a dynamic-allocation trigger evaluates
/// (reinvest-dynamic-strategy R6, REQ-510).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerMetric {
    /// The scenario short rate (`MonthlyEconomicData.risk_free_rate`).
    RateLevel,
    /// `curve.rate_at(120) − curve.rate_at(12)` (10y − 1y; fixed definition).
    CurveSlope,
    /// The R3 splicing delta: `credit_spread − spread_baseline` (0 before
    /// the baseline is captured).
    SpreadWidth,
}

/// Trigger comparison operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerOp {
    Gt,
    Lt,
}

/// One scenario-state trigger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    pub metric: TriggerMetric,
    pub op: TriggerOp,
    pub threshold: f64,
}

/// One allocation rule: when the trigger matches, this FULL ladder replaces
/// the default for that month's purchases (first matching rule wins; the
/// authored ladders are the bounds — decision: ordered rule list).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllocationRule {
    /// Unique audit name (surfaces on selection-change diagnostics).
    pub name: String,
    pub when: Trigger,
    pub allocation: Vec<AllocationBucket>,
}

/// Liability-duration targeting (reinvest-dynamic-strategy R6). The
/// liability duration is computed from the best-estimate inner loop at each
/// firing (user design); before the first firing the asset duration is the
/// proxy — the gap is structurally zero and no tilt occurs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurationTargeting {
    /// Rebalancing band in years: |liability − asset| ≤ band ⇒ no tilt.
    pub band: f64,
    /// Ladder when assets are too SHORT (gap > band).
    pub lengthen: Vec<AllocationBucket>,
    /// Ladder when assets are too LONG (gap < −band).
    pub shorten: Vec<AllocationBucket>,
    /// asset-effective-duration: which duration measure R6 compares
    /// (REQ-604). Default `Macaulay` — every run without this field is
    /// byte-identical.
    #[serde(default)]
    pub statistic: DurationStatistic,
    /// stochastic-liability-duration: make the targeted liability duration
    /// the converged mean over inner-loop scenarios instead of the single
    /// deterministic best-estimate path. Absent ⇒ today's behaviour, byte
    /// for byte (NFR-001).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stochastic: Option<StochasticDurationConfig>,
}

/// Which duration measure `duration_targeting` compares (spec
/// `asset-effective-duration` REQ-604).
///
/// `Macaulay` is the default and the pre-feature behaviour: a PV-weighted
/// average time to payment on both sides. `Effective` compares par-shift
/// effective durations instead — the liability's total rate sensitivity,
/// crediting response included, against the assets' pure discount sensitivity.
///
/// That pairing is deliberately **not** symmetric (D-2). A bond's cash flows
/// are fixed, so its effective duration is its modified duration; a UL
/// liability's are not. Macaulay-to-Macaulay looks more symmetric and measures
/// less: it cannot see the crediting channel at all, which on a representative
/// block is the largest single contributor to rate sensitivity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurationStatistic {
    /// PV-weighted average time to payment, both sides. The default.
    #[default]
    Macaulay,
    /// Par-shift effective duration, both sides. Requires the liability-side
    /// `stochastic.effective` block, since its shift size defines the
    /// comparison (REQ-605).
    Effective,
}

/// `[reinvestment.dynamic.duration_targeting.stochastic]`
/// (stochastic-liability-duration PR-3, design §2.8). On every
/// best-estimate firing of a stochastic product the ALM runs the
/// scenario-major duration pass — one block duration per inner-loop
/// scenario, folded into a running mean until its standard error is within
/// `tolerance_years` (after `min_scenarios`, never past `max_scenarios`) —
/// and, from `from_month` on, writes that mean where the deterministic
/// duration was written before. Earlier firings write the deterministic
/// value; both are recorded per firing in a `StochasticDurationResolved`
/// diagnostic.
///
/// No numeric defaults: the three numbers are the user's. The documented
/// recommendation is `0.05 / 10 / 200`; `min_scenarios` below ~10 gives a
/// variance estimate too noisy to stop on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StochasticDurationConfig {
    /// Standard-error tolerance of the running mean, in years.
    pub tolerance_years: f64,
    /// Scenarios to observe before the tolerance may stop the pass (≥ 2).
    pub min_scenarios: u32,
    /// Scenarios after which the pass stops regardless; must not exceed the
    /// run's inner-loop `num_scenarios` (the pass consumes a prefix of the
    /// already-generated set).
    pub max_scenarios: u32,
    /// First ALM month at which the stochastic mean is written; earlier
    /// firings write the deterministic duration. Default 0.
    #[serde(default)]
    pub from_month: u32,
    /// stochastic-effective-duration: also report the **par-shift effective
    /// duration** at each firing — the block's `(PV(−Δy) − PV(+Δy)) /
    /// (2·Δy·PV(0))` under a parallel shift of the scenario's par yield curve,
    /// at constant credit spread, with the credited rate and the behaviour
    /// keyed off it responding to the shift.
    ///
    /// Diagnostic only. The value written to `portfolio.liability_duration`
    /// stays the Macaulay mean above, and the scenarios the pass consumes are
    /// unchanged — enabling this costs projections and nothing else
    /// (`stochastic-effective-duration` NFR-401). Absent ⇒ byte-identical.
    ///
    /// Nested here rather than beside `stochastic` so that "configured without
    /// its parent" is unrepresentable: the effective leg reuses this block's
    /// tolerance, scenario bounds and handover month, and has no meaning
    /// without them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective: Option<EffectiveDurationConfig>,
    /// key-rate-duration: also report the **key-rate duration vector** at each
    /// firing — one sensitivity per par tenor, decomposing the parallel
    /// statistic above by where on the curve the exposure sits.
    ///
    /// Diagnostic only, and computed on one scenario per firing rather than
    /// across the convergence pass (D-1), so its cost is flat in
    /// `max_scenarios`. Absent ⇒ byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_rate: Option<KeyRateConfig>,
}

impl StochasticDurationConfig {
    /// The pure stop rule this block configures.
    pub fn rule(&self) -> ConvergenceRule {
        ConvergenceRule {
            tolerance_years: self.tolerance_years,
            min_scenarios: self.min_scenarios,
            max_scenarios: self.max_scenarios,
        }
    }

    /// The local invariants (REQ-104 via the rule) plus the effective leg's
    /// own (`stochastic-effective-duration` REQ-404). `max_scenarios ≤
    /// num_scenarios` needs the run's inner-loop config and is checked at
    /// run setup.
    pub fn validate(&self) -> Result<(), String> {
        self.rule().validate()?;
        if let Some(effective) = &self.effective {
            effective
                .validate()
                .map_err(|e| format!("effective: {e}"))?;
        }
        if let Some(key_rate) = &self.key_rate {
            key_rate.validate().map_err(|e| format!("key_rate: {e}"))?;
        }
        Ok(())
    }

    /// One-line manifest provenance. The effective clause is appended only
    /// when the leg is configured, so an unconfigured run's manifest line is
    /// byte-identical to what it was before this feature
    /// (`stochastic-effective-duration` REQ-436).
    pub fn manifest_summary(&self) -> String {
        let base = format!(
            "tolerance_years={}; min_scenarios={}; max_scenarios={}; from_month={}",
            self.tolerance_years, self.min_scenarios, self.max_scenarios, self.from_month
        );
        let base = match &self.effective {
            Some(e) => format!("{base}; par_shift_bp={}", e.par_shift_bp),
            None => base,
        };
        match &self.key_rate {
            Some(k) if k.method == flexible_engine::duration_stats::KeyRateMethod::AdSinglePass => {
                format!(
                    "{base}; key_rate_shift_bp={}; krd_method=ad_single_pass",
                    k.shift_bp
                )
            }
            Some(k) => format!("{base}; key_rate_shift_bp={}", k.shift_bp),
            None => base,
        }
    }
}

/// The R6 dynamic-allocation layer. Precedence:
/// `krd_immunization` (mutually exclusive with `duration_targeting`) > rules (in order) >
/// the strategy's default ladder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicStrategyConfig {
    #[serde(default)]
    pub rules: Vec<AllocationRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_targeting: Option<DurationTargeting>,
    /// Multi-tenor dollar-KRD reinvestment optimizer (`spec/krd-reinvestment-optimizer`, #449).
    /// Mutually exclusive with `duration_targeting`. Absent ⇒ byte-identical to pre-#449 runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub krd_immunization: Option<KrdImmunizationConfig>,
}

/// One explicit candidate instrument for [`KrdImmunizationConfig`]
/// (`spec/krd-reinvestment-optimizer` REQ-302).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KrdCandidate {
    /// Purchase tenor in months (`> 0`).
    pub tenor_months: u32,
    /// Optional asset-class registry key (`None` = legacy strategy rating/class).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// Optional purchase-slice lower weight bound in `[0, 1]` (default `0.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_weight: Option<f64>,
    /// Optional purchase-slice upper weight bound in `[0, 1]` (default `1.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_weight: Option<f64>,
}

fn default_krd_regularization() -> f64 {
    1e-10
}

fn default_max_krd_age_months() -> Option<u32> {
    Some(12)
}

/// `[reinvestment.dynamic.krd_immunization]` (`spec/krd-reinvestment-optimizer`, #449).
///
/// Minimizes post-purchase dollar-KRD mismatch normalized by post-purchase invested
/// assets `A_inv = A_0 + ΔA` (cash excluded; retained cash has zero KRD), with an
/// optional α-scaled net-yield trade-off (default `yield_weight = 0.0`) under
/// `purchase_slice` linear constraints over an explicit candidate list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KrdImmunizationConfig {
    /// Explicit candidate instruments (non-empty; no grid expansion, no cash bucket in v1).
    pub candidates: Vec<KrdCandidate>,
    /// Optional standalone liability KRD firing config (decoupled from `stochastic_duration`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_rate: Option<KeyRateConfig>,
    /// Yield-pickup trade-off weight `λ >= 0` (default `0.0` = pure dollar-KRD matching).
    #[serde(default)]
    pub yield_weight: f64,
    /// Strict-convexity ridge regularization `ε_reg > 0` (default `1e-10`).
    #[serde(default = "default_krd_regularization")]
    pub regularization: f64,
    /// Optional positive diagonal tenor weights `W` (absent tenors default to `1.0`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tenor_weights: BTreeMap<u32, f64>,
    /// Purchase-slice NAIC rating caps (`rating -> max total weight in [0, 1]`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub max_rating_weights: BTreeMap<String, f64>,
    /// Purchase-slice per-asset-class caps (`class -> max total weight in [0, 1]`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub max_class_weights: BTreeMap<String, f64>,
    /// Optional uniform single-class concentration cap in `[0, 1]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_single_class_weight: Option<f64>,
    /// Optional minimum weight in `LiquidityTier::Liquid` classes (unclassed bonds = Liquid).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_liquid_weight: Option<f64>,
    /// Optional maximum weight in non-liquid (`Restricted | StressUnsellable`) classes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_illiquid_weight: Option<f64>,
    /// Optional purchase-slice AG 53 net-yield floor (decimal, e.g. `0.045`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_net_yield: Option<f64>,
    /// Maximum allowed age (in months) of the published liability KRD vector before
    /// stale fallback. Default `Some(12)` (allows annual firings where Phase 3 of month 12
    /// reads month-0 KRD before Phase 5 refreshes it). `None` disables age expiry.
    #[serde(default = "default_max_krd_age_months")]
    pub max_krd_age_months: Option<u32>,
    /// Allow optimizing when liability KRD covers fewer than all in-force policies in
    /// the block. Default `false` (refuse partial coverage with `Warning` fallback).
    #[serde(default)]
    pub allow_partial_coverage: bool,
}

/// Which liability KRD producer generated a [`PublishedLiabilityKrd`] envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiabilityKrdSource {
    UlAdSinglePass,
    UlBumpAndRevalue,
    /// VA `VaBlockGreeks.krd_profile`: holds separate-account returns fixed (discount-only).
    VaDiscountOnly,
}

impl LiabilityKrdSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::UlAdSinglePass => "ul_ad_single_pass",
            Self::UlBumpAndRevalue => "ul_bump_and_revalue",
            Self::VaDiscountOnly => "va_discount_only",
        }
    }
}

/// Liability KRD snapshot published onto `AssetPortfolio` by `AlmOrchestrator`
/// (`spec/krd-reinvestment-optimizer` REQ-501).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublishedLiabilityKrd {
    /// ALM projection month at which this liability KRD was computed.
    pub as_of_month: u32,
    /// Exact base liability present value `L` (`pv_base` / `agg_pv`) that produced `key_rate`.
    pub liability_pv: f64,
    /// Per-par-tenor liability key-rate durations `(tenor_months, years)`.
    pub key_rate: Vec<(u32, f64)>,
    /// Producer provenance (`ul_ad_single_pass`, `ul_bump_and_revalue`, `va_discount_only`).
    pub source: LiabilityKrdSource,
    /// Number of in-force policies included in the KRD calculation.
    pub covered_policies: usize,
    /// Total in-force policies in the block at `as_of_month`.
    pub total_inforce_policies: usize,
    /// Distinct product keys excluded from the KRD pass (empty on full coverage).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_products: Vec<String>,
}

/// Structured reason why the KRD reinvestment optimizer fell back on a given month.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "reason")]
pub enum KrdFallbackReason {
    StaleLiabilityKrd {
        age_months: u32,
        max_age_months: u32,
    },
    PartialLiabilityCoverage {
        covered: usize,
        total: usize,
    },
    InvalidLiabilityInput {
        detail: String,
    },
    CurveBootstrapError {
        detail: String,
    },
    NoMatchedTenors,
    Infeasible {
        detail: String,
    },
    SolverError {
        detail: String,
    },
}

impl KrdFallbackReason {
    /// Concise stable code used in `allocation_source` labels (`krd_fallback(<code>)`)
    /// and `KrdOptimizationBlockSummary.fallback_reasons`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::StaleLiabilityKrd { .. } => "stale_krd",
            Self::PartialLiabilityCoverage { .. } => "partial_coverage",
            Self::InvalidLiabilityInput { .. } => "invalid_liability_input",
            Self::CurveBootstrapError { .. } => "curve_bootstrap_error",
            Self::NoMatchedTenors => "no_matched_tenors",
            Self::Infeasible { .. } => "infeasible",
            Self::SolverError { .. } => "solver_error",
        }
    }
}

/// Per-month audit record emitted by the KRD reinvestment optimizer and drained
/// into diagnostics and manifest summaries (`spec/krd-reinvestment-optimizer` REQ-601–603).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum KrdOptimizationEvent {
    PreFirstFiring {
        month: u32,
        fallback_source: String,
    },
    Optimized {
        month: u32,
        krd_as_of_month: u32,
        krd_age_months: u32,
        source: LiabilityKrdSource,
        pre_l2_mismatch: f64,
        post_l2_mismatch: f64,
        pre_dv01_mismatch: f64,
        post_dv01_mismatch: f64,
        residual_dv01_by_tenor: Vec<(u32, f64)>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unmatched_liability_tenors: Vec<u32>,
        expected_net_yield: f64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        binding_constraints: Vec<String>,
        partial_coverage_ratio: Option<(usize, usize)>,
    },
    Fallback {
        month: u32,
        reason: KrdFallbackReason,
        fallback_source: String,
    },
}

pub use actuarial_math::common::KrdOptimizationBlockSummary;

/// Aggregate monthly [`KrdOptimizationEvent`] records into a per-block
/// [`KrdOptimizationBlockSummary`] (`spec/krd-reinvestment-optimizer` REQ-603).
pub fn krd_optimization_block_summary(
    events: &[KrdOptimizationEvent],
) -> KrdOptimizationBlockSummary {
    let mut out = KrdOptimizationBlockSummary::default();
    let mut dv01_sum = 0.0_f64;
    let mut sources = std::collections::BTreeSet::new();
    let mut prev_mode: Option<&'static str> = None;
    for ev in events {
        let mode = match ev {
            KrdOptimizationEvent::PreFirstFiring { .. } => {
                out.pre_firing_months += 1;
                "pre_firing"
            }
            KrdOptimizationEvent::Optimized {
                krd_age_months,
                source,
                post_dv01_mismatch,
                ..
            } => {
                out.optimized_months += 1;
                out.max_krd_age_months_observed =
                    out.max_krd_age_months_observed.max(*krd_age_months);
                dv01_sum += *post_dv01_mismatch;
                sources.insert(source.as_str().to_string());
                "optimized"
            }
            KrdOptimizationEvent::Fallback { reason, .. } => {
                out.fallback_months += 1;
                *out.fallback_reasons
                    .entry(reason.code().to_string())
                    .or_insert(0) += 1;
                "fallback"
            }
        };
        if let Some(prev) = prev_mode
            && prev != mode
        {
            out.transition_count += 1;
        }
        prev_mode = Some(mode);
    }
    if out.optimized_months > 0 {
        out.mean_post_dv01_mismatch = dv01_sum / f64::from(out.optimized_months);
    }
    out.sources_used = sources.into_iter().collect();
    out
}

/// Forced-sale order under the configured liquidation arm
/// (reinvest-liquidation R5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SalePriority {
    /// Legacy ordering at market value: shortest remaining maturity first.
    #[default]
    ShortestMaturity,
    /// Realize gains / smallest losses first (`mv − book` descending).
    SmallestUnrealizedLoss,
    /// Pro-rata across every sellable holding — preserves the tenor /
    /// duration composition exactly (duration-preserving v1).
    DurationPreserving,
}

impl SalePriority {
    /// Stable snake_case name for labels/manifest surfacing.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ShortestMaturity => "shortest_maturity",
            Self::SmallestUnrealizedLoss => "smallest_unrealized_loss",
            Self::DurationPreserving => "duration_preserving",
        }
    }
}

/// Market-value forced-sale configuration (reinvest-liquidation R5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiquidationConfig {
    /// Sale order (default: shortest maturity, the legacy ordering).
    #[serde(default)]
    pub priority: SalePriority,
    /// Exclude `stress_unsellable` registry classes from forced sales
    /// (BMA SBA). Default true.
    #[serde(default = "default_enforce_tiers")]
    pub enforce_liquidity_tiers: bool,
}

fn default_enforce_tiers() -> bool {
    true
}

impl Default for LiquidationConfig {
    fn default() -> Self {
        Self {
            priority: SalePriority::default(),
            enforce_liquidity_tiers: true,
        }
    }
}

/// One forced sale (possibly fractional), recorded on
/// `AssetPortfolio.sale_events` for the run's audit trail
/// (reinvest-liquidation R5, REQ-430). `realized_gl = proceeds − book_sold`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SaleEvent {
    pub month: u32,
    pub holding_id: String,
    pub asset_class: String,
    pub par_sold: f64,
    pub book_sold: f64,
    pub proceeds: f64,
    pub realized_gl: f64,
}

impl ReinvestmentConfig {
    /// Resolve the strategy for one affinity group: override → default →
    /// `None` (legacy threshold behavior for that group).
    pub fn resolve_for(&self, product_key: &str) -> Option<&ReinvestmentStrategy> {
        self.overrides.get(product_key).or(self.default.as_ref())
    }

    /// Validate the default and every override, collecting all violations
    /// rather than failing fast. Each message names the offending group key
    /// (or `default`).
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        for (name, spec) in &self.asset_classes {
            validate_asset_class(name, spec, &mut errors);
        }
        if let Some(d) = &self.default {
            validate_strategy("default", d, &mut errors);
            self.validate_bucket_classes("default", d, &mut errors);
        }
        let mut keys: Vec<&String> = self.overrides.keys().collect();
        keys.sort();
        for key in keys {
            validate_strategy(key, &self.overrides[key], &mut errors);
            self.validate_bucket_classes(key, &self.overrides[key], &mut errors);
        }
        if let Some(tol) = self.naer_tolerance
            && !(tol.is_finite() && tol >= 0.0)
        {
            errors.push(format!(
                "reinvestment: naer_tolerance must be finite and >= 0 (got {tol})"
            ));
        }
        if let Some(dynamic) = &self.dynamic {
            let mut seen_names = std::collections::HashSet::new();
            for (i, rule) in dynamic.rules.iter().enumerate() {
                let ctx = format!("dynamic.rules[{i} '{}']", rule.name);
                if rule.name.trim().is_empty() {
                    errors.push(format!("{ctx}: rule name must not be empty"));
                }
                if !seen_names.insert(rule.name.clone()) {
                    errors.push(format!("{ctx}: duplicate rule name"));
                }
                if !rule.when.threshold.is_finite() {
                    errors.push(format!(
                        "{ctx}: threshold must be finite (got {})",
                        rule.when.threshold
                    ));
                }
                validate_allocation(&ctx, &rule.allocation, &mut errors);
                self.validate_ladder_classes(&ctx, &rule.allocation, &mut errors);
            }
            if let Some(dt) = &dynamic.duration_targeting {
                if !(dt.band.is_finite() && dt.band > 0.0) {
                    errors.push(format!(
                        "dynamic.duration_targeting: band must be finite and > 0 (got {})",
                        dt.band
                    ));
                }
                for (ctx, ladder) in [
                    ("dynamic.duration_targeting.lengthen", &dt.lengthen),
                    ("dynamic.duration_targeting.shorten", &dt.shorten),
                ] {
                    validate_allocation(ctx, ladder, &mut errors);
                    self.validate_ladder_classes(ctx, ladder, &mut errors);
                }
                // REQ-605: an effective target needs the liability-side block,
                // whose shift size defines the comparison. Targeting an
                // effective asset duration against a Macaulay liability one is
                // worse than either consistent pair, so it is refused rather
                // than warned.
                if dt.statistic == DurationStatistic::Effective
                    && dt
                        .stochastic
                        .as_ref()
                        .and_then(|s| s.effective.as_ref())
                        .is_none()
                {
                    errors.push(
                        "dynamic.duration_targeting.statistic = \"effective\" requires \
                         dynamic.duration_targeting.stochastic.effective (the par shift \
                         that defines the comparison); without it the tilt would compare \
                         an effective asset duration against a Macaulay liability one"
                            .to_string(),
                    );
                }
                if let Some(stochastic) = &dt.stochastic
                    && let Err(e) = stochastic.validate()
                {
                    errors.push(format!("dynamic.duration_targeting.stochastic: {e}"));
                }
            }
            if dynamic.duration_targeting.is_some() && dynamic.krd_immunization.is_some() {
                errors.push(
                    "dynamic: duration_targeting and krd_immunization are mutually exclusive \
                     (configure only one)"
                        .to_string(),
                );
            }
            if let Some(krd) = &dynamic.krd_immunization {
                self.validate_krd_immunization(krd, &mut errors);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Validate `reinvestment.dynamic.krd_immunization` (`spec/krd-reinvestment-optimizer`
    /// REQ-302, REQ-401, REQ-403).
    fn validate_krd_immunization(&self, krd: &KrdImmunizationConfig, errors: &mut Vec<String>) {
        let ctx = "dynamic.krd_immunization";
        if krd.candidates.is_empty() {
            errors.push(format!("{ctx}: candidates must not be empty"));
        }
        let mut seen = std::collections::HashSet::new();
        let mut sum_min = 0.0_f64;
        let mut sum_max = 0.0_f64;
        for (i, c) in krd.candidates.iter().enumerate() {
            if c.tenor_months == 0 {
                errors.push(format!("{ctx}.candidates[{i}]: tenor_months must be > 0"));
            }
            if let Some(class) = &c.class
                && !self.asset_classes.contains_key(class)
            {
                errors.push(format!(
                    "{ctx}.candidates[{i}]: unknown asset class '{class}' (not in asset_classes)"
                ));
            }
            if !seen.insert((c.class.clone(), c.tenor_months)) {
                errors.push(format!(
                    "{ctx}.candidates[{i}]: duplicate candidate ({:?}, {}mo)",
                    c.class, c.tenor_months
                ));
            }
            // allow-silent-default: optional candidate simplex bounds default to [0.0, 1.0] (REQ-302)
            let lo = c.min_weight.unwrap_or(0.0);
            // allow-silent-default: optional candidate simplex bounds default to [0.0, 1.0] (REQ-302)
            let hi = c.max_weight.unwrap_or(1.0);
            if !(lo.is_finite() && (0.0..=1.0).contains(&lo)) {
                errors.push(format!(
                    "{ctx}.candidates[{i}]: min_weight must be in [0, 1] (got {lo})"
                ));
            }
            if !(hi.is_finite() && (0.0..=1.0).contains(&hi)) {
                errors.push(format!(
                    "{ctx}.candidates[{i}]: max_weight must be in [0, 1] (got {hi})"
                ));
            }
            if lo.is_finite() && hi.is_finite() && lo > hi {
                errors.push(format!(
                    "{ctx}.candidates[{i}]: min_weight ({lo}) > max_weight ({hi})"
                ));
            }
            sum_min += lo;
            sum_max += hi;
        }
        if !krd.candidates.is_empty() {
            if sum_min > 1.0 + 1e-9 {
                errors.push(format!(
                    "{ctx}: sum of candidate min_weight ({sum_min}) exceeds 1.0"
                ));
            }
            if sum_max < 1.0 - 1e-9 {
                errors.push(format!(
                    "{ctx}: sum of candidate max_weight ({sum_max}) is less than 1.0"
                ));
            }
        }
        if !(krd.yield_weight.is_finite() && krd.yield_weight >= 0.0) {
            errors.push(format!(
                "{ctx}: yield_weight must be finite and >= 0 (got {})",
                krd.yield_weight
            ));
        }
        if !(krd.regularization.is_finite() && krd.regularization > 0.0) {
            errors.push(format!(
                "{ctx}: regularization must be finite and > 0 (got {})",
                krd.regularization
            ));
        }
        for (&tenor, &w) in &krd.tenor_weights {
            if tenor == 0 || !(w.is_finite() && w > 0.0) {
                errors.push(format!(
                    "{ctx}.tenor_weights[{tenor}]: tenor must be > 0 and weight finite > 0 (got {w})"
                ));
            }
        }
        for (rating, &cap) in &krd.max_rating_weights {
            if rating.trim().is_empty() || !(cap.is_finite() && (0.0..=1.0).contains(&cap)) {
                errors.push(format!(
                    "{ctx}.max_rating_weights['{rating}']: rating non-empty and cap in [0, 1] (got {cap})"
                ));
            }
        }
        for (class, &cap) in &krd.max_class_weights {
            if !self.asset_classes.contains_key(class) {
                errors.push(format!(
                    "{ctx}.max_class_weights['{class}']: unknown asset class (not in asset_classes)"
                ));
            }
            if !(cap.is_finite() && (0.0..=1.0).contains(&cap)) {
                errors.push(format!(
                    "{ctx}.max_class_weights['{class}']: cap must be in [0, 1] (got {cap})"
                ));
            }
        }
        for (name, val) in [
            ("max_single_class_weight", krd.max_single_class_weight),
            ("min_liquid_weight", krd.min_liquid_weight),
            ("max_illiquid_weight", krd.max_illiquid_weight),
        ] {
            if let Some(v) = val
                && !(v.is_finite() && (0.0..=1.0).contains(&v))
            {
                errors.push(format!("{ctx}.{name}: must be in [0, 1] (got {v})"));
            }
        }
        if let Some(y_min) = krd.min_net_yield
            && !y_min.is_finite()
        {
            errors.push(format!("{ctx}.min_net_yield: must be finite (got {y_min})"));
        }
        if let Some(kr) = &krd.key_rate
            && let Err(e) = kr.validate()
        {
            errors.push(format!("{ctx}.key_rate: {e}"));
        }
    }

    /// Class cross-check for any ladder (R6 rule/duration ladders reuse it).
    fn validate_ladder_classes(
        &self,
        ctx: &str,
        allocation: &[AllocationBucket],
        errors: &mut Vec<String>,
    ) {
        for (i, b) in allocation.iter().enumerate() {
            if let Some(class) = &b.class
                && !self.asset_classes.contains_key(class)
            {
                errors.push(format!(
                    "{ctx}: allocation[{i}] references unknown asset class '{class}' \
                         (not in asset_classes)"
                ));
            }
        }
    }

    /// Every `AllocationBucket.class` must resolve in the registry (REQ-105).
    fn validate_bucket_classes(
        &self,
        key: &str,
        s: &ReinvestmentStrategy,
        errors: &mut Vec<String>,
    ) {
        for (i, b) in s.allocation.iter().enumerate() {
            if let Some(class) = &b.class
                && !self.asset_classes.contains_key(class)
            {
                errors.push(format!(
                    "reinvestment[{key}]: allocation[{i}] references unknown \
                         asset class '{class}' (not in asset_classes)"
                ));
            }
        }
    }
}

impl ReinvestmentStrategy {
    /// One-line audit label, e.g.
    /// `months_of_outflow(3) → 20/40/30/10 @ 24/60/120/360mo, NAIC 2 Corporate, min $10000`.
    /// Registry-blind form: classed buckets render without beta annotations.
    pub fn mode_label(&self) -> String {
        self.mode_label_with_classes(&BTreeMap::new())
    }

    /// Audit label with registry access (reinvest-scenario-yields R3,
    /// REQ-240): classed buckets carrying a non-zero `spread_beta` gain a
    /// `β<x>` suffix, e.g. `[direct_lending β0.8/—]`.
    pub fn mode_label_with_classes(&self, registry: &BTreeMap<String, AssetClassSpec>) -> String {
        let target = match &self.cash_target {
            CashTargetMethod::Fixed(amount) => format!("fixed(${})", fmt_num(*amount)),
            CashTargetMethod::MonthsOfOutflow { months } => {
                format!("months_of_outflow({})", fmt_num(*months))
            }
            CashTargetMethod::PctOfAccountValue(pct) => {
                format!("pct_of_account_value({}%)", fmt_num(pct * 100.0))
            }
            CashTargetMethod::PctOfAssets(pct) => {
                format!("pct_of_assets({}%)", fmt_num(pct * 100.0))
            }
        };
        let weights: Vec<String> = self
            .allocation
            .iter()
            .map(|b| fmt_num(b.weight * 100.0))
            .collect();
        let tenors: Vec<String> = self
            .allocation
            .iter()
            .map(|b| b.tenor_months.to_string())
            .collect();
        // Class dimension (reinvest-asset-classes R2, REQ-150): bracket
        // segment listing each bucket's class ('—' = legacy bucket), omitted
        // entirely when no bucket has a class so R1 labels stay stable.
        // Spread-beta annotation (reinvest-scenario-yields R3, REQ-240):
        // classed entries gain ' β<x>' when the registry class carries a
        // non-zero beta. Structure markers (reinvest-cash-flow-structures
        // R4, REQ-341): '~flt' / '~amz' for non-bullet structures, '+pik'
        // when PIK is configured. Bullet/beta-0/no-PIK labels are
        // byte-stable with R2/R3.
        let classes = if self.allocation.iter().any(|b| b.class.is_some()) {
            let names: Vec<String> = self
                .allocation
                .iter()
                .map(|b| match b.class.as_deref() {
                    None => "—".to_string(),
                    Some(name) => match registry.get(name) {
                        Some(spec) => {
                            let mut entry = name.to_string();
                            if spec.spread_beta != 0.0 {
                                entry.push_str(&format!(" β{}", fmt_num(spec.spread_beta)));
                            }
                            match spec.structure {
                                CashFlowStructure::Floating { .. } => entry.push_str("~flt"),
                                CashFlowStructure::Amortizing { .. } => entry.push_str("~amz"),
                                CashFlowStructure::Bullet => {}
                            }
                            if spec.pik.is_some() {
                                entry.push_str("+pik");
                            }
                            entry
                        }
                        None => name.to_string(),
                    },
                })
                .collect();
            format!(" [{}]", names.join("/"))
        } else {
            String::new()
        };
        format!(
            "{target} → {} @ {}mo{classes}, NAIC {} {}, min ${}",
            weights.join("/"),
            tenors.join("/"),
            self.purchase_rating,
            self.purchase_asset_class,
            fmt_num(self.minimum_cash)
        )
    }
}

/// Format a number for labels: up to 4 decimals, trailing zeros trimmed.
fn fmt_num(x: f64) -> String {
    let s = format!("{x:.4}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn validate_strategy(key: &str, s: &ReinvestmentStrategy, errors: &mut Vec<String>) {
    let ctx = format!("reinvestment[{key}]");
    match &s.cash_target {
        CashTargetMethod::Fixed(amount) => {
            if !(amount.is_finite() && *amount >= 0.0) {
                errors.push(format!(
                    "{ctx}: Fixed cash target must be finite and >= 0 (got {amount})"
                ));
            }
        }
        CashTargetMethod::MonthsOfOutflow { months } => {
            if !(months.is_finite() && *months > 0.0) {
                errors.push(format!(
                    "{ctx}: MonthsOfOutflow months must be finite and > 0 (got {months})"
                ));
            }
        }
        CashTargetMethod::PctOfAccountValue(pct) | CashTargetMethod::PctOfAssets(pct) => {
            if !(pct.is_finite() && *pct > 0.0 && *pct <= 1.0) {
                errors.push(format!(
                    "{ctx}: percentage cash target must be in (0, 1] (got {pct})"
                ));
            }
        }
    }
    validate_allocation(&ctx, &s.allocation, errors);
    if !(s.minimum_cash.is_finite() && s.minimum_cash >= 0.0) {
        errors.push(format!(
            "{ctx}: minimum_cash must be finite and >= 0 (got {})",
            s.minimum_cash
        ));
    }
    if s.purchase_rating.trim().is_empty() {
        errors.push(format!("{ctx}: purchase_rating must not be empty"));
    }
    if s.purchase_asset_class.trim().is_empty() {
        errors.push(format!("{ctx}: purchase_asset_class must not be empty"));
    }
}

/// Per-ladder structural checks, shared by the default allocation and every
/// R6 rule / duration ladder (REQ-502).
fn validate_allocation(ctx: &str, allocation: &[AllocationBucket], errors: &mut Vec<String>) {
    if allocation.is_empty() {
        errors.push(format!("{ctx}: allocation must not be empty"));
        return;
    }
    for (i, b) in allocation.iter().enumerate() {
        if !(b.weight.is_finite() && b.weight > 0.0) {
            errors.push(format!(
                "{ctx}: allocation[{i}] weight must be finite and > 0 (got {})",
                b.weight
            ));
        }
        if b.tenor_months == 0 {
            errors.push(format!("{ctx}: allocation[{i}] tenor_months must be > 0"));
        }
    }
    let sum: f64 = allocation.iter().map(|b| b.weight).sum();
    if (sum - 1.0).abs() > 1e-6 {
        errors.push(format!(
            "{ctx}: allocation weights must sum to 1.0 (got {sum})"
        ));
    }
}

fn validate_asset_class(name: &str, spec: &AssetClassSpec, errors: &mut Vec<String>) {
    let ctx = format!("asset_classes[{name}]");
    if spec.rating.trim().is_empty() {
        errors.push(format!("{ctx}: rating must not be empty"));
    }
    if !(spec.p_default.is_finite() && (0.0..1.0).contains(&spec.p_default)) {
        errors.push(format!(
            "{ctx}: p_default must be finite and in [0, 1) (got {})",
            spec.p_default
        ));
    }
    if !(spec.recovery.is_finite() && (0.0..=1.0).contains(&spec.recovery)) {
        errors.push(format!(
            "{ctx}: recovery must be finite and in [0, 1] (got {})",
            spec.recovery
        ));
    }
    if !(spec.investment_expense.is_finite() && spec.investment_expense >= 0.0) {
        errors.push(format!(
            "{ctx}: investment_expense must be finite and >= 0 (got {})",
            spec.investment_expense
        ));
    }
    if !spec.spread_beta.is_finite() {
        errors.push(format!(
            "{ctx}: spread_beta must be finite (got {})",
            spec.spread_beta
        ));
    }
    for (name, v) in [
        ("spread_floor", spec.spread_floor),
        ("spread_cap", spec.spread_cap),
    ] {
        if let Some(v) = v
            && !v.is_finite()
        {
            errors.push(format!("{ctx}: {name} must be finite (got {v})"));
        }
    }
    if let (Some(floor), Some(cap)) = (spec.spread_floor, spec.spread_cap)
        && floor > cap
    {
        errors.push(format!(
            "{ctx}: spread_floor ({floor}) must be <= spread_cap ({cap})"
        ));
    }
    match &spec.structure {
        CashFlowStructure::Floating {
            reset_interval_months,
        } if *reset_interval_months == 0 => {
            errors.push(format!("{ctx}: reset_interval_months must be > 0"));
        }
        CashFlowStructure::Amortizing {
            prepayment,
            max_cdr,
            ..
        } => {
            if !(prepayment.psa_speed.is_finite() && prepayment.psa_speed >= 0.0) {
                errors.push(format!(
                    "{ctx}: prepayment psa_speed must be finite and >= 0 (got {})",
                    prepayment.psa_speed
                ));
            }
            if !(prepayment.max_cpr.is_finite()
                && prepayment.max_cpr > 0.0
                && prepayment.max_cpr <= 1.0)
            {
                errors.push(format!(
                    "{ctx}: prepayment max_cpr must be in (0, 1] (got {})",
                    prepayment.max_cpr
                ));
            }
            if let Some(m) = max_cdr
                && !(m.is_finite() && *m > 0.0 && *m <= 1.0)
            {
                errors.push(format!("{ctx}: max_cdr must be in (0, 1] (got {m})"));
            }
        }
        _ => {}
    }
    if let Some(pik) = &spec.pik {
        if !(pik.fraction.is_finite() && pik.fraction > 0.0 && pik.fraction <= 1.0) {
            errors.push(format!(
                "{ctx}: pik.fraction must be in (0, 1] (got {})",
                pik.fraction
            ));
        }
        if let Some(t) = pik.rate_trigger
            && !t.is_finite()
        {
            errors.push(format!("{ctx}: pik.rate_trigger must be finite (got {t})"));
        }
        if matches!(spec.structure, CashFlowStructure::Amortizing { .. }) {
            errors.push(format!(
                "{ctx}: pik is not supported on amortizing structures \
                 (interest capitalization on amortizing loans is out of scope)"
            ));
        }
    }
    if spec.entry_spreads.is_empty() {
        errors.push(format!("{ctx}: entry_spreads must not be empty"));
    } else {
        let mut prev_tenor = 0u32;
        for (i, node) in spec.entry_spreads.iter().enumerate() {
            if node.tenor_months == 0 {
                errors.push(format!(
                    "{ctx}: entry_spreads[{i}] tenor_months must be > 0"
                ));
            }
            if i > 0 && node.tenor_months <= prev_tenor {
                errors.push(format!(
                    "{ctx}: entry_spreads tenors must be strictly ascending \
                     ({} after {prev_tenor})",
                    node.tenor_months
                ));
            }
            if !node.spread.is_finite() {
                errors.push(format!(
                    "{ctx}: entry_spreads[{i}] spread must be finite (got {})",
                    node.spread
                ));
            }
            prev_tenor = node.tenor_months;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_with_outflow(outflow: f64, av: f64) -> CashTargetContext {
        CashTargetContext {
            prior_net_cash_flow: -outflow, // negative = outflow
            total_account_value: av,
            total_book_value: av * 1.05,
        }
    }

    #[test]
    fn test_fixed_target() {
        let strategy = ReinvestmentStrategy::fixed_threshold(50_000.0);
        let ctx = ctx_with_outflow(100_000.0, 10_000_000.0);
        assert!((strategy.target_cash(&ctx) - 50_000.0).abs() < 1.0);
    }

    #[test]
    fn test_months_of_outflow() {
        let strategy = ReinvestmentStrategy::standard(); // 3 months
        let ctx = ctx_with_outflow(500_000.0, 10_000_000.0);
        // 3 months × $500K/month = $1.5M
        assert!((strategy.target_cash(&ctx) - 1_500_000.0).abs() < 1.0);
    }

    #[test]
    fn test_months_of_outflow_positive_cf() {
        // When net CF is positive (premiums > outflows), target defaults to minimum
        let strategy = ReinvestmentStrategy::standard();
        let ctx = CashTargetContext {
            prior_net_cash_flow: 200_000.0, // positive = net inflow
            total_account_value: 10_000_000.0,
            total_book_value: 10_500_000.0,
        };
        // monthly_outflow = max(-200K, 0) = 0 → target = minimum_cash
        assert!((strategy.target_cash(&ctx) - strategy.minimum_cash).abs() < 1.0);
    }

    #[test]
    fn test_pct_of_av() {
        let mut strategy = ReinvestmentStrategy::standard();
        strategy.cash_target = CashTargetMethod::PctOfAccountValue(0.02); // 2%
        strategy.minimum_cash = 0.0;
        let ctx = ctx_with_outflow(100_000.0, 50_000_000.0);
        // 2% × $50M = $1M
        assert!((strategy.target_cash(&ctx) - 1_000_000.0).abs() < 1.0);
    }

    #[test]
    fn test_investable_cash() {
        let strategy = ReinvestmentStrategy::fixed_threshold(100_000.0);
        let ctx = ctx_with_outflow(50_000.0, 10_000_000.0);

        // Cash = $500K, target = $100K → investable = $400K
        assert!((strategy.investable_cash(500_000.0, &ctx) - 400_000.0).abs() < 1.0);

        // Cash = $50K, target = $100K → investable = $0
        assert!((strategy.investable_cash(50_000.0, &ctx)).abs() < 1.0);
    }

    #[test]
    fn test_minimum_cash_floor() {
        let mut strategy = ReinvestmentStrategy::standard();
        strategy.minimum_cash = 500_000.0;
        let ctx = CashTargetContext {
            prior_net_cash_flow: 1_000_000.0, // net inflow → outflow = 0
            total_account_value: 10_000_000.0,
            total_book_value: 10_500_000.0,
        };
        // Months-of-outflow = 0, but minimum_cash = 500K
        assert!((strategy.target_cash(&ctx) - 500_000.0).abs() < 1.0);
    }

    // ── ReinvestmentConfig (reinvest-config R1) ──────────────────────

    /// A strategy with the given cash target and a single full-weight bucket.
    fn strategy_with(target: CashTargetMethod) -> ReinvestmentStrategy {
        ReinvestmentStrategy {
            cash_target: target,
            allocation: vec![AllocationBucket {
                tenor_months: 120,
                weight: 1.0,
                label: None,
                class: None,
            }],
            purchase_rating: "2".to_string(),
            purchase_asset_class: "Corporate".to_string(),
            minimum_cash: 10_000.0,
        }
    }

    fn config_with_default_and_override() -> ReinvestmentConfig {
        let mut overrides = HashMap::new();
        overrides.insert(
            "gul_lifetime".to_string(),
            strategy_with(CashTargetMethod::PctOfAccountValue(0.02)),
        );
        ReinvestmentConfig {
            default: Some(ReinvestmentStrategy::standard()),
            overrides,
            asset_classes: BTreeMap::new(),
            phny: None,
            naer_tolerance: None,
            liquidation: None,
            dynamic: None,
        }
    }

    #[test]
    fn config_round_trips_json_all_variants() {
        for target in [
            CashTargetMethod::Fixed(50_000.0),
            CashTargetMethod::MonthsOfOutflow { months: 3.0 },
            CashTargetMethod::PctOfAccountValue(0.02),
            CashTargetMethod::PctOfAssets(0.01),
        ] {
            let cfg = ReinvestmentConfig {
                default: Some(strategy_with(target)),
                overrides: HashMap::new(),
                asset_classes: BTreeMap::new(),
                phny: None,
                naer_tolerance: None,
                liquidation: None,
                dynamic: None,
            };
            let json = serde_json::to_string(&cfg).unwrap();
            let back: ReinvestmentConfig = serde_json::from_str(&json).unwrap();
            assert_eq!(cfg, back, "JSON round-trip failed for {json}");
        }
        // Default + override together.
        let cfg = config_with_default_and_override();
        let json = serde_json::to_string(&cfg).unwrap();
        let back: ReinvestmentConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, back);
    }

    #[test]
    fn config_round_trips_toml_all_variants() {
        for target in [
            CashTargetMethod::Fixed(50_000.0),
            CashTargetMethod::MonthsOfOutflow { months: 3.0 },
            CashTargetMethod::PctOfAccountValue(0.02),
            CashTargetMethod::PctOfAssets(0.01),
        ] {
            let cfg = ReinvestmentConfig {
                default: Some(strategy_with(target)),
                overrides: HashMap::new(),
                asset_classes: BTreeMap::new(),
                phny: None,
                naer_tolerance: None,
                liquidation: None,
                dynamic: None,
            };
            let toml_str = toml::to_string(&cfg).unwrap();
            let back: ReinvestmentConfig = toml::from_str(&toml_str).unwrap();
            assert_eq!(cfg, back, "TOML round-trip failed for:\n{toml_str}");
        }
        let cfg = config_with_default_and_override();
        let toml_str = toml::to_string(&cfg).unwrap();
        let back: ReinvestmentConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(cfg, back);
    }

    #[test]
    fn config_parses_hand_written_section_shapes() {
        // Overrides-only JSON (no default).
        let json = r#"{
            "overrides": {
                "ul_standard": {
                    "cash_target": { "MonthsOfOutflow": { "months": 6.0 } },
                    "allocation": [
                        { "tenor_months": 24, "weight": 0.5 },
                        { "tenor_months": 120, "weight": 0.5 }
                    ],
                    "purchase_rating": "1",
                    "purchase_asset_class": "Corporate",
                    "minimum_cash": 0.0
                }
            }
        }"#;
        let cfg: ReinvestmentConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.default.is_none());
        assert!(cfg.overrides.contains_key("ul_standard"));
        assert!(cfg.validate().is_ok());

        // Default-only TOML (run-set upload shape).
        let toml_str = r#"
            [default]
            cash_target = { PctOfAssets = 0.01 }
            allocation = [ { tenor_months = 60, weight = 1.0 } ]
            purchase_rating = "2"
            purchase_asset_class = "Corporate"
            minimum_cash = 5000.0
        "#;
        let cfg: ReinvestmentConfig = toml::from_str(toml_str).unwrap();
        assert!(cfg.default.is_some());
        assert!(cfg.overrides.is_empty());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn config_rejects_unknown_keys() {
        // A typo'd key must fail loudly, not parse as an empty (no-op) config.
        let json = r#"{ "defaults": {} }"#;
        assert!(serde_json::from_str::<ReinvestmentConfig>(json).is_err());
    }

    #[test]
    fn config_empty_section_parses_and_resolves_none() {
        let cfg: ReinvestmentConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg, ReinvestmentConfig::default());
        assert!(cfg.resolve_for("anything").is_none());
        assert!(cfg.validate().is_ok());

        let cfg: ReinvestmentConfig = toml::from_str("").unwrap();
        assert!(cfg.resolve_for("anything").is_none());
    }

    #[test]
    fn resolve_for_override_beats_default_else_default_else_none() {
        let cfg = config_with_default_and_override();
        // Override wins for its group.
        assert_eq!(
            cfg.resolve_for("gul_lifetime").unwrap().cash_target,
            CashTargetMethod::PctOfAccountValue(0.02)
        );
        // Default fills every other group.
        assert_eq!(
            cfg.resolve_for("ul_standard").unwrap().cash_target,
            CashTargetMethod::MonthsOfOutflow { months: 3.0 }
        );
        // Neither → None (legacy).
        let cfg = ReinvestmentConfig {
            default: None,
            overrides: cfg.overrides,
            asset_classes: BTreeMap::new(),
            phny: None,
            naer_tolerance: None,
            liquidation: None,
            dynamic: None,
        };
        assert!(cfg.resolve_for("ul_standard").is_none());
        assert!(cfg.resolve_for("gul_lifetime").is_some());
    }

    #[test]
    fn validate_collects_all_violations_with_group_keys() {
        let mut bad = strategy_with(CashTargetMethod::MonthsOfOutflow { months: -1.0 });
        bad.allocation = vec![
            AllocationBucket {
                tenor_months: 0,
                weight: 0.3,
                label: None,
                class: None,
            },
            AllocationBucket {
                tenor_months: 60,
                weight: -0.1,
                label: None,
                class: None,
            },
        ];
        bad.minimum_cash = -5.0;
        bad.purchase_rating = "  ".to_string();
        bad.purchase_asset_class = String::new();

        let mut overrides = HashMap::new();
        overrides.insert("bad_group".to_string(), bad);
        let cfg = ReinvestmentConfig {
            default: Some(strategy_with(CashTargetMethod::Fixed(f64::NAN))),
            overrides,
            asset_classes: BTreeMap::new(),
            phny: None,
            naer_tolerance: None,
            liquidation: None,
            dynamic: None,
        };

        let errors = cfg.validate().unwrap_err();
        // Default: NaN fixed target. Override: months, tenor 0, negative weight,
        // weight sum, minimum_cash, rating, asset class.
        assert!(
            errors
                .iter()
                .any(|e| e.starts_with("reinvestment[default]:"))
        );
        let bad_group: Vec<_> = errors
            .iter()
            .filter(|e| e.starts_with("reinvestment[bad_group]:"))
            .collect();
        assert!(
            bad_group.len() >= 6,
            "expected >= 6 violations, got {errors:?}"
        );
        assert!(errors.iter().any(|e| e.contains("weights must sum to 1.0")));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("tenor_months must be > 0"))
        );
        assert!(errors.iter().any(|e| e.contains("minimum_cash")));
        assert!(errors.iter().any(|e| e.contains("purchase_rating")));
        assert!(errors.iter().any(|e| e.contains("purchase_asset_class")));
    }

    #[test]
    fn validate_rejects_each_bad_cash_target() {
        for (target, fragment) in [
            (CashTargetMethod::Fixed(-1.0), "Fixed cash target"),
            (
                CashTargetMethod::MonthsOfOutflow { months: 0.0 },
                "months must be finite and > 0",
            ),
            (CashTargetMethod::PctOfAccountValue(0.0), "in (0, 1]"),
            (CashTargetMethod::PctOfAssets(1.5), "in (0, 1]"),
        ] {
            let cfg = ReinvestmentConfig {
                default: Some(strategy_with(target)),
                overrides: HashMap::new(),
                asset_classes: BTreeMap::new(),
                phny: None,
                naer_tolerance: None,
                liquidation: None,
                dynamic: None,
            };
            let errors = cfg.validate().unwrap_err();
            assert!(
                errors.iter().any(|e| e.contains(fragment)),
                "expected {fragment:?} in {errors:?}"
            );
        }
    }

    #[test]
    fn validate_rejects_empty_allocation_and_bad_weight_sum() {
        let mut empty = strategy_with(CashTargetMethod::Fixed(1_000.0));
        empty.allocation.clear();
        let cfg = ReinvestmentConfig {
            default: Some(empty),
            overrides: HashMap::new(),
            asset_classes: BTreeMap::new(),
            phny: None,
            naer_tolerance: None,
            liquidation: None,
            dynamic: None,
        };
        let errors = cfg.validate().unwrap_err();
        assert!(errors.iter().any(|e| e.contains("must not be empty")));

        let mut half = strategy_with(CashTargetMethod::Fixed(1_000.0));
        half.allocation[0].weight = 0.5;
        let cfg = ReinvestmentConfig {
            default: Some(half),
            overrides: HashMap::new(),
            asset_classes: BTreeMap::new(),
            phny: None,
            naer_tolerance: None,
            liquidation: None,
            dynamic: None,
        };
        let errors = cfg.validate().unwrap_err();
        assert!(errors.iter().any(|e| e.contains("sum to 1.0 (got 0.5)")));
    }

    #[test]
    fn mode_label_covers_each_variant_and_legacy_constant() {
        assert_eq!(LEGACY_THRESHOLD_LABEL, "legacy_threshold");

        assert_eq!(
            ReinvestmentStrategy::standard().mode_label(),
            "months_of_outflow(3) → 20/40/30/10 @ 24/60/120/360mo, NAIC 2 Corporate, min $10000"
        );
        assert_eq!(
            strategy_with(CashTargetMethod::Fixed(50_000.0)).mode_label(),
            "fixed($50000) → 100 @ 120mo, NAIC 2 Corporate, min $10000"
        );
        assert_eq!(
            strategy_with(CashTargetMethod::PctOfAccountValue(0.02)).mode_label(),
            "pct_of_account_value(2%) → 100 @ 120mo, NAIC 2 Corporate, min $10000"
        );
        assert_eq!(
            strategy_with(CashTargetMethod::PctOfAssets(0.015)).mode_label(),
            "pct_of_assets(1.5%) → 100 @ 120mo, NAIC 2 Corporate, min $10000"
        );
    }

    // ── AssetClassSpec registry (reinvest-asset-classes R2) ─────────

    /// Direct-lending vector from the yield-sourcing framework §1/§4:
    /// 225 bps entry at 5y, 250 at 10y; p_default 2%, recovery 55%,
    /// expense 35 bps. default_charge = 0.02 × 0.45 = 0.009.
    fn direct_lending() -> AssetClassSpec {
        AssetClassSpec {
            rating: "3".to_string(),
            entry_spreads: vec![
                TenorSpread {
                    tenor_months: 60,
                    spread: 0.0225,
                },
                TenorSpread {
                    tenor_months: 120,
                    spread: 0.0250,
                },
            ],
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

    /// Infrastructure-debt vector (framework §4: Moody's 1983–2024 —
    /// low default, high recovery): annualized p_default 0.16%, recovery 67%.
    fn infra_debt() -> AssetClassSpec {
        AssetClassSpec {
            rating: "3".to_string(),
            entry_spreads: vec![TenorSpread {
                tenor_months: 240,
                spread: 0.0290,
            }],
            p_default: 0.0016,
            recovery: 0.67,
            investment_expense: 0.0040,
            equity_like: false,
            liquidity_tier: LiquidityTier::StressUnsellable,
            spread_beta: 0.0,
            spread_floor: None,
            spread_cap: None,
            structure: CashFlowStructure::Bullet,
            pik: None,
        }
    }

    fn config_with_classes() -> ReinvestmentConfig {
        let mut strategy = strategy_with(CashTargetMethod::Fixed(1_000.0));
        strategy.allocation = vec![
            AllocationBucket {
                tenor_months: 60,
                weight: 0.6,
                label: None,
                class: Some("direct_lending".to_string()),
            },
            AllocationBucket {
                tenor_months: 120,
                weight: 0.4,
                label: None,
                class: None, // legacy bucket
            },
        ];
        let mut asset_classes = BTreeMap::new();
        asset_classes.insert("direct_lending".to_string(), direct_lending());
        asset_classes.insert("infra_debt".to_string(), infra_debt());
        ReinvestmentConfig {
            default: Some(strategy),
            overrides: HashMap::new(),
            asset_classes,
            phny: None,
            naer_tolerance: None,
            liquidation: None,
            dynamic: None,
        }
    }

    #[test]
    fn class_registry_round_trips_json_and_toml() {
        let cfg = config_with_classes();
        let json = serde_json::to_string(&cfg).unwrap();
        let back: ReinvestmentConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, back);

        let toml_str = toml::to_string(&cfg).unwrap();
        let back: ReinvestmentConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(cfg, back, "TOML round-trip failed:\n{toml_str}");
    }

    #[test]
    fn r1_shaped_section_parses_with_empty_registry() {
        // Pre-R2 config: no asset_classes, no bucket class keys.
        let json = r#"{
            "default": {
                "cash_target": { "Fixed": 1000.0 },
                "allocation": [ { "tenor_months": 60, "weight": 1.0 } ],
                "purchase_rating": "2",
                "purchase_asset_class": "Corporate",
                "minimum_cash": 0.0
            }
        }"#;
        let cfg: ReinvestmentConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.asset_classes.is_empty());
        assert!(cfg.phny.is_none());
        assert!(cfg.default.as_ref().unwrap().allocation[0].class.is_none());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn missing_required_ag53_field_fails_parse() {
        // recovery omitted — must be a parse error, not a default (AG 53
        // defensibility as schema, decision plan-reinvest-ag53-schema-506).
        let json = r#"{
            "rating": "3",
            "entry_spreads": [ { "tenor_months": 60, "spread": 0.02 } ],
            "p_default": 0.02,
            "investment_expense": 0.0035,
            "liquidity_tier": "restricted"
        }"#;
        assert!(serde_json::from_str::<AssetClassSpec>(json).is_err());

        // Unknown key rejected (deny_unknown_fields).
        let json = r#"{
            "rating": "3",
            "entry_spreads": [ { "tenor_months": 60, "spread": 0.02 } ],
            "p_default": 0.02,
            "recovery": 0.55,
            "investment_expense": 0.0035,
            "liquidity_tier": "restricted",
            "defualt_charge": 0.01
        }"#;
        assert!(serde_json::from_str::<AssetClassSpec>(json).is_err());
    }

    #[test]
    fn entry_spread_at_interpolates_and_extrapolates_flat() {
        let dl = direct_lending();
        // Flat below the first node and above the last.
        assert!((dl.entry_spread_at(12) - 0.0225).abs() < 1e-12);
        assert!((dl.entry_spread_at(360) - 0.0250).abs() < 1e-12);
        // Exact at nodes.
        assert!((dl.entry_spread_at(60) - 0.0225).abs() < 1e-12);
        assert!((dl.entry_spread_at(120) - 0.0250).abs() < 1e-12);
        // Linear midpoint.
        assert!((dl.entry_spread_at(90) - 0.02375).abs() < 1e-12);
        // Single-node class is flat everywhere.
        let infra = infra_debt();
        assert!((infra.entry_spread_at(12) - 0.0290).abs() < 1e-12);
        assert!((infra.entry_spread_at(480) - 0.0290).abs() < 1e-12);
    }

    #[test]
    fn ag53_net_spread_algebra() {
        let dl = direct_lending();
        assert!((dl.default_charge() - 0.009).abs() < 1e-12);
        // net spread @60 = 0.0225 − 0.009 − 0.0035 = 0.0100
        assert!((dl.net_spread_at(60) - 0.0100).abs() < 1e-12);

        let infra = infra_debt();
        // default charge = 0.0016 × 0.33 = 0.000528
        assert!((infra.default_charge() - 0.000528).abs() < 1e-12);
        // net spread = 0.0290 − 0.000528 − 0.0040 = 0.024472
        assert!((infra.net_spread_at(240) - 0.024472).abs() < 1e-12);
    }

    #[test]
    fn validate_rejects_bad_asset_class_fields() {
        let mut cfg = config_with_classes();
        {
            let spec = cfg.asset_classes.get_mut("direct_lending").unwrap();
            spec.p_default = 1.5;
            spec.recovery = -0.1;
            spec.investment_expense = f64::NAN;
            spec.rating = "  ".to_string();
            spec.entry_spreads = vec![
                TenorSpread {
                    tenor_months: 120,
                    spread: 0.02,
                },
                TenorSpread {
                    tenor_months: 60, // not ascending
                    spread: f64::INFINITY,
                },
            ];
        }
        let errors = cfg.validate().unwrap_err();
        let dl: Vec<_> = errors
            .iter()
            .filter(|e| e.starts_with("asset_classes[direct_lending]:"))
            .collect();
        assert!(dl.len() >= 5, "expected >= 5 violations, got {errors:?}");
        assert!(errors.iter().any(|e| e.contains("p_default")));
        assert!(errors.iter().any(|e| e.contains("recovery")));
        assert!(errors.iter().any(|e| e.contains("investment_expense")));
        assert!(errors.iter().any(|e| e.contains("strictly ascending")));

        // Empty entry_spreads is its own violation.
        let mut cfg = config_with_classes();
        cfg.asset_classes
            .get_mut("infra_debt")
            .unwrap()
            .entry_spreads
            .clear();
        let errors = cfg.validate().unwrap_err();
        assert!(errors
            .iter()
            .any(|e| e.contains("asset_classes[infra_debt]") && e.contains("must not be empty")));
    }

    #[test]
    fn evaluate_phny_flags_each_measure_with_boundary_semantics() {
        // direct_lending net spread @60 = 1.0% — under the 3% default.
        let cfg = config_with_classes();
        let groups = vec!["g1".to_string()];
        assert!(evaluate_phny(&cfg, &groups, |_| 0.04).is_empty());

        // Hot class: entry 5%, charges 0 ⇒ net spread 5% > 3% (non-equity).
        let mut cfg = config_with_classes();
        cfg.asset_classes.insert(
            "hot_private".to_string(),
            AssetClassSpec {
                rating: "4".to_string(),
                entry_spreads: vec![TenorSpread {
                    tenor_months: 60,
                    spread: 0.05,
                }],
                p_default: 0.0,
                recovery: 0.0,
                investment_expense: 0.0,
                equity_like: false,
                liquidity_tier: LiquidityTier::Restricted,
                spread_beta: 0.0,
                spread_floor: None,
                spread_cap: None,
                structure: CashFlowStructure::Bullet,
                pik: None,
            },
        );
        cfg.default.as_mut().unwrap().allocation[0].class = Some("hot_private".to_string());
        let flags = evaluate_phny(&cfg, &groups, |_| 0.04);
        assert_eq!(flags.len(), 1);
        let f = &flags[0];
        assert_eq!(f.measure, PhnyMeasure::NetSpread);
        assert_eq!(f.key(), "g1/hot_private@60mo");
        assert_eq!(f.summary(), "net_spread 5% > 3%");

        // Equity-like: net yield = base + net spread is curve-dependent.
        cfg.asset_classes
            .get_mut("hot_private")
            .unwrap()
            .equity_like = true;
        // base 1% + 5% = 6% ≤ 7% ⇒ no flag.
        assert!(evaluate_phny(&cfg, &groups, |_| 0.01).is_empty());
        // base 4% + 5% = 9% > 7% ⇒ flag.
        let flags = evaluate_phny(&cfg, &groups, |_| 0.04);
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0].measure, PhnyMeasure::NetYield);
        assert_eq!(flags[0].summary(), "net_yield 9% > 7%");

        // Strictly greater-than: exactly at threshold is NOT flagged.
        cfg.asset_classes
            .get_mut("hot_private")
            .unwrap()
            .equity_like = false;
        let mut at = cfg.clone();
        at.phny = Some(PhnyThresholds {
            net_spread_max: 0.05,
            net_yield_max: 0.07,
        });
        assert!(evaluate_phny(&at, &groups, |_| 0.04).is_empty());

        // Threshold override flags the previously-clean class.
        let mut tight = config_with_classes();
        tight.phny = Some(PhnyThresholds {
            net_spread_max: 0.005,
            net_yield_max: 0.07,
        });
        assert!(!evaluate_phny(&tight, &groups, |_| 0.04).is_empty());

        // Class-free config: nothing to evaluate.
        let mut clean = config_with_classes();
        clean.default.as_mut().unwrap().allocation[0].class = None;
        clean.asset_classes.clear();
        assert!(evaluate_phny(&clean, &groups, |_| 0.04).is_empty());
    }

    #[test]
    fn mode_label_includes_classes_only_when_present() {
        // R1 label stability: class-free strategies are unchanged.
        assert_eq!(
            ReinvestmentStrategy::standard().mode_label(),
            "months_of_outflow(3) → 20/40/30/10 @ 24/60/120/360mo, NAIC 2 Corporate, min $10000"
        );
        // Class-bearing allocation gains the bracket segment.
        let cfg = config_with_classes();
        let label = cfg.default.as_ref().unwrap().mode_label();
        assert_eq!(
            label,
            "fixed($1000) → 60/40 @ 60/120mo [direct_lending/—], NAIC 2 Corporate, min $10000"
        );
    }

    #[test]
    fn spliced_spread_at_beta_floor_cap_semantics() {
        let mut dl = direct_lending(); // entry 0.0225@60
        dl.spread_beta = 0.5;
        // delta +0.02 → 0.0225 + 0.01 = 0.0325
        assert!((dl.spliced_spread_at(60, 0.02) - 0.0325).abs() < 1e-12);
        // negative delta narrows; default floor 0.0 binds on big narrowing
        assert!((dl.spliced_spread_at(60, -0.01) - 0.0175).abs() < 1e-12);
        assert!((dl.spliced_spread_at(60, -1.0) - 0.0).abs() < 1e-12);
        // explicit floor binds before zero
        dl.spread_floor = Some(0.01);
        assert!((dl.spliced_spread_at(60, -1.0) - 0.01).abs() < 1e-12);
        // cap binds on widening
        dl.spread_cap = Some(0.03);
        assert!((dl.spliced_spread_at(60, 0.05) - 0.03).abs() < 1e-12);
        // negative beta = inverse sensitivity
        dl.spread_beta = -0.5;
        dl.spread_floor = None;
        dl.spread_cap = None;
        assert!((dl.spliced_spread_at(60, 0.02) - 0.0125).abs() < 1e-12);
        // beta 0 is the identity on the entry spread (REQ-212 structural pin)
        dl.spread_beta = 0.0;
        for delta in [-0.5, 0.0, 0.7] {
            assert_eq!(dl.spliced_spread_at(60, delta), dl.entry_spread_at(60));
        }
    }

    #[test]
    fn splicing_fields_round_trip_and_validate() {
        let mut cfg = config_with_classes();
        {
            let dl = cfg.asset_classes.get_mut("direct_lending").unwrap();
            dl.spread_beta = 0.8;
            dl.spread_floor = Some(0.005);
            dl.spread_cap = Some(0.06);
        }
        cfg.naer_tolerance = Some(0.005);
        let json = serde_json::to_string(&cfg).unwrap();
        let back: ReinvestmentConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, back);
        let toml_str = toml::to_string(&cfg).unwrap();
        let back: ReinvestmentConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(cfg, back);
        assert!(cfg.validate().is_ok());

        // R2-shaped spec (no splicing keys) parses with beta 0 / None.
        let json = r#"{
            "rating": "3",
            "entry_spreads": [ { "tenor_months": 60, "spread": 0.02 } ],
            "p_default": 0.02, "recovery": 0.55,
            "investment_expense": 0.0035,
            "liquidity_tier": "restricted"
        }"#;
        let spec: AssetClassSpec = serde_json::from_str(json).unwrap();
        assert_eq!(spec.spread_beta, 0.0);
        assert!(spec.spread_floor.is_none() && spec.spread_cap.is_none());

        // Validation rejections.
        let mut bad = config_with_classes();
        {
            let dl = bad.asset_classes.get_mut("direct_lending").unwrap();
            dl.spread_beta = f64::NAN;
            dl.spread_floor = Some(0.05);
            dl.spread_cap = Some(0.01);
        }
        bad.naer_tolerance = Some(-0.01);
        let errors = bad.validate().unwrap_err();
        assert!(errors.iter().any(|e| e.contains("spread_beta")));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("spread_floor (0.05) must be <= spread_cap"))
        );
        assert!(errors.iter().any(|e| e.contains("naer_tolerance")));
    }

    #[test]
    fn mode_label_beta_suffix_only_when_nonzero() {
        let mut cfg = config_with_classes();
        // beta 0: byte-stable with R2 (no suffix).
        assert_eq!(
            cfg.default
                .as_ref()
                .unwrap()
                .mode_label_with_classes(&cfg.asset_classes),
            "fixed($1000) → 60/40 @ 60/120mo [direct_lending/—], NAIC 2 Corporate, min $10000"
        );
        // non-zero beta gains the suffix.
        cfg.asset_classes
            .get_mut("direct_lending")
            .unwrap()
            .spread_beta = 0.8;
        assert_eq!(
            cfg.default
                .as_ref()
                .unwrap()
                .mode_label_with_classes(&cfg.asset_classes),
            "fixed($1000) → 60/40 @ 60/120mo [direct_lending β0.8/—], NAIC 2 Corporate, min $10000"
        );
        // registry-blind mode_label() never annotates.
        assert!(!cfg.default.as_ref().unwrap().mode_label().contains('β'));
    }

    #[test]
    fn structure_and_pik_round_trip_and_default() {
        // R3-shaped spec (no structure/pik keys) parses as Bullet/no-PIK.
        let json = r#"{
            "rating": "3",
            "entry_spreads": [ { "tenor_months": 60, "spread": 0.02 } ],
            "p_default": 0.02, "recovery": 0.55,
            "investment_expense": 0.0035,
            "liquidity_tier": "restricted"
        }"#;
        let spec: AssetClassSpec = serde_json::from_str(json).unwrap();
        assert_eq!(spec.structure, CashFlowStructure::Bullet);
        assert!(spec.pik.is_none());

        // Floating + PIK round-trips (JSON and internally-tagged TOML).
        let mut cfg = config_with_classes();
        {
            let dl = cfg.asset_classes.get_mut("direct_lending").unwrap();
            dl.structure = CashFlowStructure::Floating {
                reset_interval_months: 3,
            };
            dl.pik = Some(PikConfig {
                fraction: 0.25,
                rate_trigger: Some(0.06),
            });
        }
        let json = serde_json::to_string(&cfg).unwrap();
        let back: ReinvestmentConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, back);
        let toml_str = toml::to_string(&cfg).unwrap();
        let back: ReinvestmentConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(cfg, back, "TOML round-trip failed:\n{toml_str}");
        assert!(cfg.validate().is_ok());

        // Amortizing with prepayment defaults + overrides round-trips.
        let toml_str = r#"
            kind = "amortizing"
            ramp_months = 24
            max_cdr = 0.3
        "#;
        let st: CashFlowStructure = toml::from_str(toml_str).unwrap();
        match &st {
            CashFlowStructure::Amortizing {
                prepayment,
                ramp_months,
                max_cdr,
                ..
            } => {
                assert_eq!(prepayment.psa_speed, 100.0); // defaulted
                assert_eq!(*ramp_months, Some(24));
                assert_eq!(*max_cdr, Some(0.3));
            }
            _ => panic!("expected amortizing"),
        }

        // PikConfig rejects unknown keys.
        assert!(
            serde_json::from_str::<PikConfig>(r#"{ "fraction": 0.5, "rate_trigge": 0.05 }"#)
                .is_err()
        );
    }

    #[test]
    fn validate_rejects_bad_structures_and_pik() {
        // Zero reset interval.
        let mut cfg = config_with_classes();
        cfg.asset_classes
            .get_mut("direct_lending")
            .unwrap()
            .structure = CashFlowStructure::Floating {
            reset_interval_months: 0,
        };
        let errors = cfg.validate().unwrap_err();
        assert!(errors.iter().any(|e| e.contains("reset_interval_months")));

        // PIK fraction out of range + PIK on amortizing.
        let mut cfg = config_with_classes();
        {
            let dl = cfg.asset_classes.get_mut("direct_lending").unwrap();
            dl.structure = CashFlowStructure::Amortizing {
                prepayment: PrepaymentModel::default(),
                ramp_months: None,
                recovery_lag_months: None,
                max_cdr: Some(1.5),
            };
            dl.pik = Some(PikConfig {
                fraction: 1.5,
                rate_trigger: Some(f64::NAN),
            });
        }
        let errors = cfg.validate().unwrap_err();
        assert!(errors.iter().any(|e| e.contains("pik.fraction")));
        assert!(errors.iter().any(|e| e.contains("pik.rate_trigger")));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("pik is not supported on amortizing"))
        );
        assert!(errors.iter().any(|e| e.contains("max_cdr")));
    }

    #[test]
    fn mode_label_structure_markers() {
        let mut cfg = config_with_classes();
        // Bullet/no-PIK: byte-stable with R3 (no markers).
        assert_eq!(
            cfg.default
                .as_ref()
                .unwrap()
                .mode_label_with_classes(&cfg.asset_classes),
            "fixed($1000) → 60/40 @ 60/120mo [direct_lending/—], NAIC 2 Corporate, min $10000"
        );
        // Floating + PIK + beta compose in order: name β<x>~flt+pik.
        {
            let dl = cfg.asset_classes.get_mut("direct_lending").unwrap();
            dl.spread_beta = 0.8;
            dl.structure = CashFlowStructure::Floating {
                reset_interval_months: 3,
            };
            dl.pik = Some(PikConfig {
                fraction: 0.25,
                rate_trigger: None,
            });
        }
        let label = cfg
            .default
            .as_ref()
            .unwrap()
            .mode_label_with_classes(&cfg.asset_classes);
        assert!(
            label.contains("[direct_lending β0.8~flt+pik/—]"),
            "got: {label}"
        );
        // Amortizing marker.
        cfg.asset_classes
            .get_mut("direct_lending")
            .unwrap()
            .structure = CashFlowStructure::Amortizing {
            prepayment: PrepaymentModel::default(),
            ramp_months: None,
            recovery_lag_months: None,
            max_cdr: None,
        };
        cfg.asset_classes.get_mut("direct_lending").unwrap().pik = None;
        let label = cfg
            .default
            .as_ref()
            .unwrap()
            .mode_label_with_classes(&cfg.asset_classes);
        assert!(label.contains("direct_lending β0.8~amz/"), "got: {label}");
    }

    #[test]
    fn liquidation_config_round_trips_and_defaults() {
        // R4-shaped config (no key) → None.
        let cfg = config_with_classes();
        assert!(cfg.liquidation.is_none());

        // Empty subsection: shortest-maturity + tiers enforced.
        let lc: LiquidationConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(lc.priority, SalePriority::ShortestMaturity);
        assert!(lc.enforce_liquidity_tiers);

        // Each priority round-trips (JSON + TOML) on the full config.
        for priority in [
            SalePriority::ShortestMaturity,
            SalePriority::SmallestUnrealizedLoss,
            SalePriority::DurationPreserving,
        ] {
            let mut cfg = config_with_classes();
            cfg.liquidation = Some(LiquidationConfig {
                priority,
                enforce_liquidity_tiers: false,
            });
            let json = serde_json::to_string(&cfg).unwrap();
            let back: ReinvestmentConfig = serde_json::from_str(&json).unwrap();
            assert_eq!(cfg, back);
            let toml_str = toml::to_string(&cfg).unwrap();
            let back: ReinvestmentConfig = toml::from_str(&toml_str).unwrap();
            assert_eq!(cfg, back);
            assert!(cfg.validate().is_ok());
        }

        // Unknown key rejected.
        assert!(
            serde_json::from_str::<LiquidationConfig>(r#"{ "priorty": "shortest_maturity" }"#)
                .is_err()
        );
    }

    fn ladder(tenor: u32) -> Vec<AllocationBucket> {
        vec![AllocationBucket {
            tenor_months: tenor,
            weight: 1.0,
            label: None,
            class: None,
        }]
    }

    fn dynamic_with_rule() -> DynamicStrategyConfig {
        DynamicStrategyConfig {
            rules: vec![AllocationRule {
                name: "high_rates".to_string(),
                when: Trigger {
                    metric: TriggerMetric::RateLevel,
                    op: TriggerOp::Gt,
                    threshold: 0.05,
                },
                allocation: ladder(24),
            }],
            duration_targeting: Some(DurationTargeting {
                statistic: Default::default(),
                band: 1.5,
                lengthen: ladder(360),
                shorten: ladder(12),
                stochastic: None,
            }),
            krd_immunization: None,
        }
    }

    #[test]
    fn dynamic_config_round_trips_and_defaults() {
        // R5-shaped config (no key) → None.
        assert!(config_with_classes().dynamic.is_none());

        let mut cfg = config_with_classes();
        cfg.dynamic = Some(dynamic_with_rule());
        let json = serde_json::to_string(&cfg).unwrap();
        let back: ReinvestmentConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, back);
        let toml_str = toml::to_string(&cfg).unwrap();
        let back: ReinvestmentConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(cfg, back, "TOML round-trip failed:\n{toml_str}");
        assert!(cfg.validate().is_ok());

        // Unknown keys rejected at each level.
        assert!(
            serde_json::from_str::<Trigger>(
                r#"{ "metric": "rate_level", "op": "gt", "treshold": 0.05 }"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<DynamicStrategyConfig>(r#"{ "rule": [] }"#).is_err());
    }

    /// stochastic-liability-duration REQ-301: the block round-trips through
    /// JSON and TOML, defaults `from_month` to 0, rejects unknown keys, and
    /// validation surfaces its local invariants under the block's path.
    #[test]
    fn stochastic_duration_block_round_trips_and_validates() {
        let mut cfg = config_with_classes();
        let mut dynamic = dynamic_with_rule();
        dynamic
            .duration_targeting
            .as_mut()
            .expect("fixture carries duration targeting")
            .stochastic = Some(StochasticDurationConfig {
            tolerance_years: 0.05,
            min_scenarios: 10,
            max_scenarios: 200,
            from_month: 12,
            effective: None,
            key_rate: None,
        });
        cfg.dynamic = Some(dynamic);
        let json = serde_json::to_string(&cfg).unwrap();
        let back: ReinvestmentConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, back);
        let toml_str = toml::to_string(&cfg).unwrap();
        let back: ReinvestmentConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(cfg, back, "TOML round-trip failed:\n{toml_str}");
        assert!(cfg.validate().is_ok());

        // from_month defaults to 0; a misspelled key is rejected.
        let parsed: StochasticDurationConfig =
            toml::from_str("tolerance_years = 0.05\nmin_scenarios = 10\nmax_scenarios = 200\n")
                .unwrap();
        assert_eq!(parsed.from_month, 0);
        assert!(
            toml::from_str::<StochasticDurationConfig>(
                "tolerance_years = 0.05\nmin_scenarios = 10\nmax_scenario = 200\n",
            )
            .is_err()
        );
        assert_eq!(
            parsed.manifest_summary(),
            "tolerance_years=0.05; min_scenarios=10; max_scenarios=200; from_month=0"
        );

        // Local invariants surface under the block's config path.
        let dt = cfg
            .dynamic
            .as_mut()
            .unwrap()
            .duration_targeting
            .as_mut()
            .unwrap();
        dt.stochastic.as_mut().unwrap().min_scenarios = 1;
        let errs = cfg.validate().unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("duration_targeting.stochastic")
                && e.contains("min_scenarios")),
            "{errs:?}"
        );
    }

    #[test]
    fn dynamic_validation_rejects_bad_rules_and_bands() {
        let mut cfg = config_with_classes();
        let mut dynamic = dynamic_with_rule();
        // Bad rule ladder (weights 0.5), duplicate + empty names, NaN
        // threshold, unknown class in a duration ladder, band <= 0.
        dynamic.rules[0].allocation[0].weight = 0.5;
        dynamic.rules.push(AllocationRule {
            name: "high_rates".to_string(),
            when: Trigger {
                metric: TriggerMetric::CurveSlope,
                op: TriggerOp::Lt,
                threshold: f64::NAN,
            },
            allocation: ladder(60),
        });
        dynamic.rules.push(AllocationRule {
            name: "  ".to_string(),
            when: Trigger {
                metric: TriggerMetric::SpreadWidth,
                op: TriggerOp::Gt,
                threshold: 0.01,
            },
            allocation: ladder(60),
        });
        let dt = dynamic.duration_targeting.as_mut().unwrap();
        dt.band = 0.0;
        dt.lengthen[0].class = Some("no_such_class".to_string());
        cfg.dynamic = Some(dynamic);

        let errors = cfg.validate().unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("weights must sum to 1.0") && e.contains("dynamic.rules[0"))
        );
        assert!(errors.iter().any(|e| e.contains("duplicate rule name")));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("rule name must not be empty"))
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("threshold must be finite"))
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("band must be finite and > 0"))
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("duration_targeting.lengthen")
                    && e.contains("unknown asset class 'no_such_class'"))
        );
    }

    #[test]
    fn validate_rejects_unknown_bucket_class() {
        let mut cfg = config_with_classes();
        cfg.default.as_mut().unwrap().allocation[0].class = Some("no_such_class".to_string());
        let errors = cfg.validate().unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("unknown asset class 'no_such_class'")),
            "got {errors:?}"
        );
        // Valid config passes.
        assert!(config_with_classes().validate().is_ok());
    }
    // ── asset-effective-duration (REQ-604, REQ-605) ──

    /// The statistic defaults to Macaulay, round-trips, and `effective` without
    /// the liability-side block is **rejected** — not warned. Targeting an
    /// effective asset duration against a Macaulay liability one is worse than
    /// either consistent pair.
    #[test]
    fn duration_statistic_defaults_and_requires_the_liability_block() {
        use flexible_engine::duration_stats::EffectiveDurationConfig;

        let mut cfg = config_with_classes();
        let mut dynamic = dynamic_with_rule();
        let dt = dynamic.duration_targeting.as_mut().unwrap();
        assert_eq!(dt.statistic, DurationStatistic::Macaulay, "default");

        dt.statistic = DurationStatistic::Effective;
        cfg.dynamic = Some(dynamic.clone());
        let errs = cfg.validate().unwrap_err();
        let joined = errs.join(" | ");
        assert!(joined.contains("statistic"), "{joined}");
        assert!(joined.contains("stochastic.effective"), "{joined}");

        let dt = dynamic.duration_targeting.as_mut().unwrap();
        dt.stochastic = Some(StochasticDurationConfig {
            tolerance_years: 0.05,
            min_scenarios: 10,
            max_scenarios: 200,
            from_month: 0,
            effective: Some(EffectiveDurationConfig { par_shift_bp: 10.0 }),
            key_rate: None,
        });
        cfg.dynamic = Some(dynamic);
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
        let json = serde_json::to_string(&cfg).unwrap();
        assert_eq!(
            serde_json::from_str::<ReinvestmentConfig>(&json).unwrap(),
            cfg
        );
        let toml_str = toml::to_string(&cfg).unwrap();
        assert_eq!(
            toml::from_str::<ReinvestmentConfig>(&toml_str).unwrap(),
            cfg
        );
    }

    // ── stochastic-effective-duration PR-3 (REQ-431, REQ-432) ──

    /// REQ-431: the effective sub-block round-trips through JSON and TOML,
    /// rejects an unknown key, and — because it is nested *inside* the
    /// stochastic block rather than beside it — cannot be configured without
    /// its parent at all. That case is unrepresentable, not merely rejected.
    #[test]
    fn effective_duration_block_round_trips_and_rejects_unknown_keys() {
        use flexible_engine::duration_stats::EffectiveDurationConfig;

        let mut cfg = config_with_classes();
        let mut dynamic = dynamic_with_rule();
        dynamic
            .duration_targeting
            .as_mut()
            .expect("fixture carries duration targeting")
            .stochastic = Some(StochasticDurationConfig {
            tolerance_years: 0.05,
            min_scenarios: 10,
            max_scenarios: 200,
            from_month: 12,
            effective: Some(EffectiveDurationConfig { par_shift_bp: 10.0 }),
            key_rate: None,
        });
        cfg.dynamic = Some(dynamic);

        let json = serde_json::to_string(&cfg).unwrap();
        assert_eq!(
            serde_json::from_str::<ReinvestmentConfig>(&json).unwrap(),
            cfg
        );
        let toml_str = toml::to_string(&cfg).unwrap();
        assert_eq!(
            toml::from_str::<ReinvestmentConfig>(&toml_str).unwrap(),
            cfg,
            "TOML round-trip failed:\n{toml_str}"
        );
        assert!(cfg.validate().is_ok());

        let misspelled = json.replace("par_shift_bp", "par_shift_bps");
        assert!(
            serde_json::from_str::<ReinvestmentConfig>(&misspelled).is_err(),
            "deny_unknown_fields must reject a misspelled key"
        );
    }

    /// REQ-431: an invalid shift is rejected by the parent's `validate`, with
    /// the field named and the sub-block identified.
    #[test]
    fn effective_duration_block_validates_its_shift() {
        use flexible_engine::duration_stats::EffectiveDurationConfig;

        let cfg = StochasticDurationConfig {
            tolerance_years: 0.05,
            min_scenarios: 10,
            max_scenarios: 200,
            from_month: 0,
            effective: Some(EffectiveDurationConfig { par_shift_bp: 0.0 }),
            key_rate: None,
        };
        let err = cfg.validate().unwrap_err();
        assert!(err.contains("effective"), "{err}");
        assert!(err.contains("par_shift_bp"), "{err}");
    }

    /// REQ-432: the effective leg reuses the parent's stop rule — there is no
    /// second tolerance or scenario bound to drift out of step with the first.
    /// And the manifest line only grows when the leg is configured, so an
    /// unconfigured run's provenance is byte-identical to before.
    #[test]
    fn effective_duration_reuses_the_parent_rule_and_manifest_line() {
        use flexible_engine::duration_stats::EffectiveDurationConfig;

        let plain = StochasticDurationConfig {
            tolerance_years: 0.05,
            min_scenarios: 10,
            max_scenarios: 200,
            from_month: 12,
            effective: None,
            key_rate: None,
        };
        let with_leg = StochasticDurationConfig {
            effective: Some(EffectiveDurationConfig { par_shift_bp: 10.0 }),
            key_rate: None,
            ..plain.clone()
        };

        assert_eq!(plain.rule(), with_leg.rule(), "one rule, both statistics");
        assert_eq!(
            plain.manifest_summary(),
            "tolerance_years=0.05; min_scenarios=10; max_scenarios=200; from_month=12"
        );
        assert_eq!(
            with_leg.manifest_summary(),
            format!("{}; par_shift_bp=10", plain.manifest_summary())
        );
    }

    #[test]
    fn krd_immunization_config_round_trips_defaults_and_validates() {
        let mut cfg = config_with_classes();
        let krd_cfg = KrdImmunizationConfig {
            candidates: vec![
                KrdCandidate {
                    tenor_months: 24,
                    class: Some("direct_lending".into()),
                    min_weight: None,
                    max_weight: Some(0.5),
                },
                KrdCandidate {
                    tenor_months: 120,
                    class: None,
                    min_weight: Some(0.2),
                    max_weight: None,
                },
            ],
            key_rate: Some(KeyRateConfig::ad_single_pass(10.0)),
            yield_weight: 0.0,
            regularization: 1e-10,
            tenor_weights: BTreeMap::from([(24, 1.0), (120, 2.0)]),
            max_rating_weights: BTreeMap::from([("2".into(), 0.4)]),
            max_class_weights: BTreeMap::from([("direct_lending".into(), 0.3)]),
            max_single_class_weight: Some(0.6),
            min_liquid_weight: Some(0.5),
            max_illiquid_weight: Some(0.4),
            min_net_yield: Some(0.04),
            max_krd_age_months: Some(12),
            allow_partial_coverage: false,
        };
        cfg.dynamic = Some(DynamicStrategyConfig {
            rules: vec![],
            duration_targeting: None,
            krd_immunization: Some(krd_cfg),
        });
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());

        // Minimal TOML verifies defaults (yield_weight=0, max_krd_age_months=12, allow_partial_coverage=false).
        let minimal: KrdImmunizationConfig =
            toml::from_str("[[candidates]]\ntenor_months = 60\n").unwrap();
        assert_eq!(minimal.yield_weight, 0.0);
        assert_eq!(minimal.max_krd_age_months, Some(12));
        assert!(!minimal.allow_partial_coverage);
        assert_eq!(minimal.regularization, 1e-10);

        // Full TOML + JSON round-trips.
        assert_eq!(
            cfg,
            toml::from_str::<ReinvestmentConfig>(&toml::to_string(&cfg).unwrap()).unwrap()
        );
        assert_eq!(
            cfg,
            serde_json::from_str::<ReinvestmentConfig>(&serde_json::to_string(&cfg).unwrap())
                .unwrap()
        );

        // deny_unknown_fields at both config and candidate levels.
        assert!(
            toml::from_str::<KrdImmunizationConfig>("bogus = 1\n[[candidates]]\ntenor_months = 60")
                .is_err()
        );
        assert!(toml::from_str::<KrdCandidate>("tenor_months = 60\nunknown = 1").is_err());

        // Mutual exclusivity with duration_targeting (REQ-401).
        let mut both = cfg.clone();
        both.dynamic.as_mut().unwrap().duration_targeting = dynamic_with_rule().duration_targeting;
        assert!(
            both.validate()
                .unwrap_err()
                .iter()
                .any(|e| e.contains("mutually exclusive"))
        );

        // Negative validation cases (REQ-403).
        let krd = cfg
            .dynamic
            .as_mut()
            .unwrap()
            .krd_immunization
            .as_mut()
            .unwrap();
        krd.candidates.push(KrdCandidate {
            tenor_months: 24,
            class: Some("direct_lending".into()),
            min_weight: Some(0.8),
            max_weight: Some(0.4),
        });
        krd.candidates.push(KrdCandidate {
            tenor_months: 0,
            class: Some("nonexistent".into()),
            min_weight: None,
            max_weight: None,
        });
        krd.yield_weight = -0.5;
        krd.regularization = 0.0;
        krd.max_class_weights.insert("ghost".into(), 1.5);
        krd.tenor_weights.insert(60, 0.0);
        krd.min_liquid_weight = Some(1.2);
        let errs = cfg.validate().unwrap_err();
        for needle in [
            "duplicate candidate",
            "tenor_months must be > 0",
            "nonexistent",
            "min_weight (0.8) > max_weight (0.4)",
            "yield_weight",
            "regularization",
            "ghost",
            "tenor_weights[60]",
            "min_liquid_weight",
        ] {
            assert!(
                errs.iter().any(|e| e.contains(needle)),
                "missing '{needle}' in {errs:?}"
            );
        }
    }

    #[test]
    fn krd_optimization_block_summary_tracks_alternating_transitions() {
        let opt_ev = |month: u32, age: u32, dv01: f64| KrdOptimizationEvent::Optimized {
            month,
            krd_as_of_month: 1,
            krd_age_months: age,
            source: LiabilityKrdSource::UlAdSinglePass,
            pre_l2_mismatch: 1.0,
            post_l2_mismatch: 0.1,
            pre_dv01_mismatch: 100.0,
            post_dv01_mismatch: dv01,
            residual_dv01_by_tenor: vec![],
            unmatched_liability_tenors: vec![],
            expected_net_yield: 0.05,
            binding_constraints: vec![],
            partial_coverage_ratio: None,
        };
        let summary = krd_optimization_block_summary(&[
            KrdOptimizationEvent::PreFirstFiring {
                month: 1,
                fallback_source: "default".into(),
            },
            opt_ev(2, 1, 10.0),
            KrdOptimizationEvent::Fallback {
                month: 3,
                reason: KrdFallbackReason::Infeasible {
                    detail: "floor".into(),
                },
                fallback_source: "default".into(),
            },
            opt_ev(4, 3, 20.0),
        ]);
        assert_eq!(summary.pre_firing_months, 1);
        assert_eq!(summary.optimized_months, 2);
        assert_eq!(summary.fallback_months, 1);
        assert_eq!(summary.transition_count, 3);
        assert_eq!(summary.max_krd_age_months_observed, 3);
        assert!((summary.mean_post_dv01_mismatch - 15.0).abs() < 1e-12);
        assert_eq!(summary.fallback_reasons.get("infeasible"), Some(&1));
        assert_eq!(summary.sources_used, vec!["ul_ad_single_pass"]);
    }

    #[test]
    fn cash_flow_structure_and_nested_prepayment_reject_unknown_fields() {
        // Passing amortizing structure parses cleanly in both TOML and JSON.
        let ok: CashFlowStructure = toml::from_str(
            r#"
            kind = "amortizing"
            ramp_months = 24
            max_cdr = 0.35
            "#,
        )
        .expect("valid amortizing structure");
        assert!(matches!(
            ok,
            CashFlowStructure::Amortizing {
                ramp_months: Some(24),
                ..
            }
        ));

        // Misspelled amortization field fails loudly and names both the bad field
        // and expected fields (#630 CFG-02).
        let err = toml::from_str::<CashFlowStructure>(
            r#"
            kind = "amortizing"
            ramp_month = 24
            "#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown field `ramp_month`"), "got: {err}");
        assert!(err.contains("`ramp_months`"), "got: {err}");

        // Misspelled field inside nested `prepayment` also fails loudly.
        let prep_err = serde_json::from_str::<CashFlowStructure>(
            r#"{"kind":"amortizing","prepayment":{"psa_speed":100.0,"refi_sensitivity":1.0,"max_cpr":0.6,"burnout_rate":0.5,"refi_rate_tenor":120,"psa_speeds":150.0}}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            prep_err.contains("unknown field `psa_speeds`"),
            "got: {prep_err}"
        );

        // Unit and floating variants reject extra keys too.
        assert!(
            serde_json::from_str::<CashFlowStructure>(r#"{"kind":"bullet","extra":1}"#).is_err()
        );
        assert!(
            serde_json::from_str::<CashFlowStructure>(
                r#"{"kind":"floating","reset_interval_months":3,"reset_months":3}"#
            )
            .is_err()
        );
    }
}
