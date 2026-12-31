//! Multi-asset-class equity scenarios for VUL (and VA) projections.
//!
//! Extends the single-equity GBM in [`super::equity`] to a multi-class
//! configuration where each `AssetClass` has its own return model and a
//! correlation structure with the 3 CIR rate factors and with every other
//! correlated-diffusion class. This is the input shape needed by
//! [`crate::scenario::VulReturnAssumption::Scenario`], which
//! consumes a per-class monthly return series.
//!
//! # Return models ([`AssetClassReturnModel`])
//!
//! - **`Gbm`** — constant-vol geometric Brownian motion.
//! - **`RateDerived`** — short-rate accrual or constant-maturity bond return,
//!   read off the rate path (no extra Brownian draw).
//! - **`RegimeSwitching`** — 2-state regime-switching log-normal (RSLN-2, Hardy):
//!   low/high-vol regimes with monthly transition probabilities. (esg-equity-regimes S4)
//! - **`StochasticVolJumps`** — Bates/GEMS-style mean-reverting log-volatility
//!   AR(1) plus compound-Poisson jumps. (esg-equity-regimes S4)
//!
//! # Correlation layout
//!
//! The combined correlation matrix used by [`super::ScenarioConfig::build_cholesky`]
//! is `(3 + C) × (3 + C)`, where `C` is the number of **correlated-diffusion**
//! classes ([`MultiAssetClassConfig::correlated_class_count`]) — `Gbm`,
//! `RegimeSwitching`, and `StochasticVolJumps` (each consumes one correlated
//! normal); `RateDerived` consumes none.
//!
//! ```text
//!         ┌─────────────────┬───────────────────────────┐
//!         │  rate factors   │  correlated-diffusion      │
//!         │      3×3        │       3×C                  │
//!         ├─────────────────┼───────────────────────────┤
//!         │   class−rate    │       class-class          │
//!         │      C×3        │       C×C                  │
//!         └─────────────────┴───────────────────────────┘
//! ```
//!
//! Top-left is `ScenarioConfig.correlation`. Bottom-right is
//! [`MultiAssetClassConfig::class_correlations`] (sized `C×C`, in declaration
//! order over the correlated classes). The off-diagonal `class−rate` block is
//! built from each class's [`AssetClassSpec::correlation_with_factors`].
//!
//! # Modeling notes & limitations (ASOP-56; esg-equity-regimes S4)
//!
//! - **Only the diffusion component is rate-correlated.** For `RegimeSwitching`
//!   and `StochasticVolJumps`, the within-regime / diffusion Brownian shock is the
//!   rate-correlated normal, but the **regime transitions, volatility shocks, and
//!   jumps are idiosyncratic** (drawn from a separate per-scenario stream). This is
//!   a deliberate simplification, not a defect.
//! - **Real-world (P-measure) only for non-GBM models.** `StochasticVolJumps`
//!   carries no risk-neutral jump compensator; `Measure::RiskNeutral`
//!   (`super::riskneutral`, esg-risk-neutral S6) supports `Gbm` only.
//! - **Calibration is the user's responsibility.** The shipped preset
//!   (`data/scenarios/equity_regimes_2025.toml`) is illustrative. The
//!   `StochasticVolJumps` log-vol is a stationary AR(1) (`vol_persistence < 1`);
//!   extreme `vol_of_vol` / `vol_persistence` can produce very large volatility
//!   excursions, so keep `vol_of_vol` modest for well-behaved paths.

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::ScenarioError;
use crate::scenario::AssetClass;
use crate::scenario::VulReturnAssumption;
pub use crate::scenario::vul_returns::ScenarioReturnSeries;

/// Per-class return model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AssetClassReturnModel {
    /// Geometric Brownian motion: `dS/S = μ dt + σ dW`.
    /// Drift `mu` and vol `sigma` are annualized.
    Gbm { mu: f64, sigma: f64 },
    /// Return derived from the rate path; no extra Brownian motion draws.
    RateDerived { kind: RateDerivedKind },
    /// Two-state regime-switching log-normal (RSLN-2, Hardy). Each regime is
    /// a log-normal with its own annualized `(mu, sigma)`; the regime evolves
    /// as a Markov chain with monthly transition probabilities. The within-
    /// regime diffusion shock is the rate-correlated normal (so
    /// `correlation_with_factors` governs its correlation to the rate factors,
    /// exactly as for `Gbm`); the regime transition uses an idiosyncratic draw.
    /// (esg-equity-regimes S4)
    RegimeSwitching {
        /// Annualized drift in the low-vol regime.
        mu_low: f64,
        /// Annualized volatility in the low-vol regime.
        sigma_low: f64,
        /// Annualized drift in the high-vol regime.
        mu_high: f64,
        /// Annualized volatility in the high-vol regime.
        sigma_high: f64,
        /// Per-month probability of transitioning Low → High.
        p_low_to_high: f64,
        /// Per-month probability of transitioning High → Low.
        p_high_to_low: f64,
        /// Regime at month 0 (default `Low`).
        #[serde(default)]
        initial_regime: Regime,
    },
    /// Stochastic-volatility-with-jumps (Bates / GEMS-style). A mean-reverting
    /// log-volatility AR(1) drives the diffusion; a compound-Poisson process
    /// adds discrete jumps. The diffusion shock is the rate-correlated normal
    /// (so `correlation_with_factors` governs its correlation to the rate
    /// factors, exactly as for `Gbm`); the vol shock and jump draws are
    /// idiosyncratic. Real-world (P-measure) — no jump compensator.
    /// (esg-equity-regimes S4)
    StochasticVolJumps {
        /// Annualized drift.
        mu: f64,
        /// Long-run annualized volatility (also the initial volatility σ₀).
        sigma_bar: f64,
        /// Monthly AR(1) persistence of log-volatility, `φ ∈ [0, 1)`.
        vol_persistence: f64,
        /// Vol-of-vol `ξ ≥ 0` (shock scale on log-volatility).
        vol_of_vol: f64,
        /// Annual jump intensity `λ ≥ 0` (expected jumps per year).
        jump_intensity: f64,
        /// Mean log-jump size.
        jump_mean: f64,
        /// Log-jump-size volatility `σ_J ≥ 0`.
        jump_vol: f64,
    },
}

impl AssetClassReturnModel {
    /// Whether this model consumes one normal from the Cholesky-correlated
    /// draw vector (and thus occupies a diffusion slot). `Gbm`,
    /// `RegimeSwitching`, and `StochasticVolJumps` do; `RateDerived` reads only
    /// the rate path. (esg-equity-regimes S4)
    pub(crate) fn consumes_correlated_draw(&self) -> bool {
        matches!(
            self,
            AssetClassReturnModel::Gbm { .. }
                | AssetClassReturnModel::RegimeSwitching { .. }
                | AssetClassReturnModel::StochasticVolJumps { .. }
        )
    }
}

/// Volatility regime for [`AssetClassReturnModel::RegimeSwitching`].
/// (esg-equity-regimes S4)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Regime {
    /// Low-volatility regime (the default initial state).
    #[default]
    Low,
    /// High-volatility regime.
    High,
}

/// Variants of rate-derived class returns.
///
/// All variants use the per-month yield curve produced by the CIR generator
/// (no extra correlation modeling — the rate factors already supply all
/// stochasticity for these classes).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RateDerivedKind {
    /// Monthly accrual at the short rate. Models MoneyMarket / stable
    /// value funds. `r_month = (1 + short_rate)^(1/12) - 1`.
    ShortRate,
    /// Constant-maturity total return for a bond with the given Macaulay
    /// duration (years). Each month:
    ///
    /// ```text
    /// r_month ≈ y_prev · dt − duration · Δy
    /// ```
    ///
    /// where `y_prev` is the par yield at the closest available tenor at
    /// the start of the month, `Δy = y_current − y_prev`, and `dt = 1/12`.
    /// Slice 2 snaps to the nearest declared tenor; declare a tenor at
    /// `years × 12` for best fidelity.
    Duration { years: f64 },
}

/// One asset class in a multi-class scenario configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetClassSpec {
    /// Which asset class this entry represents.
    pub class: AssetClass,
    /// Return model.
    pub model: AssetClassReturnModel,
    /// Correlation of this class's Brownian motion with each of the
    /// 3 CIR rate factors (level/slope/curvature). Each entry must be
    /// in `[-1, 1]`. Used only for `Gbm`.
    pub correlation_with_factors: [f64; 3],
    /// Initial index level (default 1.0). Cosmetic — does not affect
    /// per-period returns.
    #[serde(default = "default_initial_value")]
    pub initial_value: f64,
}

fn default_initial_value() -> f64 {
    1.0
}

/// Multi-asset-class scenario configuration.
///
/// Mutually exclusive with [`super::config::EquityParams`] on the parent
/// [`super::ScenarioConfig`] — set one or the other, not both.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultiAssetClassConfig {
    /// Asset classes, in fixed order. Each class may appear at most once.
    pub classes: Vec<AssetClassSpec>,
    /// Symmetric correlation matrix among the GBM classes, in the same
    /// order as `classes` (skipping any non-GBM entries — Slice 1 has
    /// none, so this is a full N×N where N = `classes.len()`).
    /// Diagonal must be 1.0; entries must be in `[-1, 1]`.
    pub class_correlations: Vec<Vec<f64>>,
}

impl MultiAssetClassConfig {
    /// Number of GBM-typed classes. Retained for GBM-specific tests; the
    /// Cholesky dimension is driven by [`correlated_class_count`] instead.
    ///
    /// [`correlated_class_count`]: Self::correlated_class_count
    pub fn gbm_count(&self) -> usize {
        self.classes
            .iter()
            .filter(|c| matches!(c.model, AssetClassReturnModel::Gbm { .. }))
            .count()
    }

    /// Number of classes that consume a correlated diffusion normal (`Gbm` +
    /// `RegimeSwitching`) — the dimension this config contributes to the
    /// combined Cholesky matrix. For an all-GBM config this equals
    /// [`gbm_count`](Self::gbm_count), so existing scenarios are unchanged
    /// (NFR-001). (esg-equity-regimes S4)
    pub fn correlated_class_count(&self) -> usize {
        self.classes
            .iter()
            .filter(|c| c.model.consumes_correlated_draw())
            .count()
    }

    /// Iterate over correlated-diffusion classes paired with their position in
    /// `classes`, in declaration order. Their order defines both the Cholesky
    /// row layout and the `class_correlations` indexing. (esg-equity-regimes S4)
    pub fn correlated_classes(&self) -> impl Iterator<Item = (usize, &AssetClassSpec)> {
        self.classes
            .iter()
            .enumerate()
            .filter(|(_, c)| c.model.consumes_correlated_draw())
    }

    /// Validate the configuration.
    pub fn validate(&self) -> Result<(), ScenarioError> {
        if self.classes.is_empty() {
            return Err(ScenarioError::InvalidParameters(
                "MultiAssetClassConfig.classes must be non-empty".to_string(),
            ));
        }

        // Unique classes
        let mut seen: HashMap<AssetClass, ()> = HashMap::new();
        for c in &self.classes {
            if seen.insert(c.class, ()).is_some() {
                return Err(ScenarioError::InvalidParameters(format!(
                    "Asset class {:?} appears more than once",
                    c.class
                )));
            }
        }

        // Per-class validation
        for (i, c) in self.classes.iter().enumerate() {
            // Every correlated-diffusion class declares a correlation with the
            // 3 rate factors; validate the range once here.
            if c.model.consumes_correlated_draw() {
                for (k, &rho) in c.correlation_with_factors.iter().enumerate() {
                    if !(-1.0..=1.0).contains(&rho) {
                        return Err(ScenarioError::InvalidCorrelation(format!(
                            "Class {} ({:?}) correlation_with_factors[{}] = {} out of [-1, 1]",
                            i, c.class, k, rho
                        )));
                    }
                }
            }
            match &c.model {
                AssetClassReturnModel::Gbm { mu, sigma } => {
                    if !mu.is_finite() {
                        return Err(ScenarioError::InvalidParameters(format!(
                            "Class {} ({:?}) mu must be finite (got {})",
                            i, c.class, mu
                        )));
                    }
                    if !sigma.is_finite() || *sigma < 0.0 {
                        return Err(ScenarioError::InvalidParameters(format!(
                            "Class {} ({:?}) sigma must be finite and non-negative (got {})",
                            i, c.class, sigma
                        )));
                    }
                }
                AssetClassReturnModel::RegimeSwitching {
                    mu_low,
                    sigma_low,
                    mu_high,
                    sigma_high,
                    p_low_to_high,
                    p_high_to_low,
                    initial_regime: _,
                } => {
                    for (name, &v) in [
                        ("mu_low", mu_low),
                        ("sigma_low", sigma_low),
                        ("mu_high", mu_high),
                        ("sigma_high", sigma_high),
                        ("p_low_to_high", p_low_to_high),
                        ("p_high_to_low", p_high_to_low),
                    ] {
                        if !v.is_finite() {
                            return Err(ScenarioError::InvalidParameters(format!(
                                "Class {} ({:?}) RegimeSwitching.{} must be finite (got {})",
                                i, c.class, name, v
                            )));
                        }
                    }
                    if *sigma_low < 0.0 || *sigma_high < 0.0 {
                        return Err(ScenarioError::InvalidParameters(format!(
                            "Class {} ({:?}) RegimeSwitching sigmas must be non-negative (got {}, {})",
                            i, c.class, sigma_low, sigma_high
                        )));
                    }
                    for (name, &p) in [
                        ("p_low_to_high", p_low_to_high),
                        ("p_high_to_low", p_high_to_low),
                    ] {
                        if !(0.0..=1.0).contains(&p) {
                            return Err(ScenarioError::InvalidParameters(format!(
                                "Class {} ({:?}) RegimeSwitching.{} must be in [0, 1] (got {})",
                                i, c.class, name, p
                            )));
                        }
                    }
                }
                AssetClassReturnModel::StochasticVolJumps {
                    mu,
                    sigma_bar,
                    vol_persistence,
                    vol_of_vol,
                    jump_intensity,
                    jump_mean,
                    jump_vol,
                } => {
                    for (name, &v) in [
                        ("mu", mu),
                        ("sigma_bar", sigma_bar),
                        ("vol_persistence", vol_persistence),
                        ("vol_of_vol", vol_of_vol),
                        ("jump_intensity", jump_intensity),
                        ("jump_mean", jump_mean),
                        ("jump_vol", jump_vol),
                    ] {
                        if !v.is_finite() {
                            return Err(ScenarioError::InvalidParameters(format!(
                                "Class {} ({:?}) StochasticVolJumps.{} must be finite (got {})",
                                i, c.class, name, v
                            )));
                        }
                    }
                    if *sigma_bar < 0.0
                        || *vol_of_vol < 0.0
                        || *jump_intensity < 0.0
                        || *jump_vol < 0.0
                    {
                        return Err(ScenarioError::InvalidParameters(format!(
                            "Class {} ({:?}) StochasticVolJumps sigma_bar/vol_of_vol/jump_intensity/jump_vol must be non-negative",
                            i, c.class
                        )));
                    }
                    if !(0.0..1.0).contains(vol_persistence) {
                        return Err(ScenarioError::InvalidParameters(format!(
                            "Class {} ({:?}) StochasticVolJumps.vol_persistence must be in [0, 1) (got {})",
                            i, c.class, vol_persistence
                        )));
                    }
                }
                AssetClassReturnModel::RateDerived { kind } => match kind {
                    RateDerivedKind::ShortRate => {}
                    RateDerivedKind::Duration { years } => {
                        if !years.is_finite() || *years <= 0.0 {
                            return Err(ScenarioError::InvalidParameters(format!(
                                "Class {} ({:?}) RateDerived::Duration.years must be finite and > 0 (got {})",
                                i, c.class, years
                            )));
                        }
                    }
                },
            }
            if !c.initial_value.is_finite() || c.initial_value <= 0.0 {
                return Err(ScenarioError::InvalidParameters(format!(
                    "Class {} ({:?}) initial_value must be finite and positive (got {})",
                    i, c.class, c.initial_value
                )));
            }
        }

        // Class-class correlation matrix (over correlated-diffusion classes).
        let n = self.correlated_class_count();
        if self.class_correlations.len() != n {
            return Err(ScenarioError::InvalidCorrelation(format!(
                "class_correlations must be {n}×{n} (got {} rows)",
                self.class_correlations.len()
            )));
        }
        for (i, row) in self.class_correlations.iter().enumerate() {
            if row.len() != n {
                return Err(ScenarioError::InvalidCorrelation(format!(
                    "class_correlations row {i} has {} cols, expected {n}",
                    row.len()
                )));
            }
            if !row[i].is_finite() || (row[i] - 1.0).abs() > 1e-10 {
                return Err(ScenarioError::InvalidCorrelation(format!(
                    "class_correlations[{i}][{i}] must be 1.0 (got {})",
                    row[i]
                )));
            }
            for (j, &rho) in row.iter().enumerate() {
                if !(-1.0..=1.0).contains(&rho) {
                    return Err(ScenarioError::InvalidCorrelation(format!(
                        "class_correlations[{i}][{j}] = {rho} out of [-1, 1]"
                    )));
                }
                let transpose = self.class_correlations[j][i];
                if !transpose.is_finite() || (rho - transpose).abs() > 1e-10 {
                    return Err(ScenarioError::InvalidCorrelation(format!(
                        "class_correlations not symmetric: [{i}][{j}]={rho} vs [{j}][{i}]={transpose}"
                    )));
                }
            }
        }

        Ok(())
    }

    /// Iterate over GBM classes paired with their position in `classes`,
    /// preserving declaration order. Slice 1: every class is GBM.
    pub fn gbm_classes(&self) -> impl Iterator<Item = (usize, &AssetClassSpec)> {
        self.classes
            .iter()
            .enumerate()
            .filter(|(_, c)| matches!(c.model, AssetClassReturnModel::Gbm { .. }))
    }
}

/// Build a [`VulReturnAssumption::Scenario`] from a single generated scenario.
///
/// Tolerant variant: missing classes default to a flat zero return
/// series, and `allocations` is not validated. Use the `_strict` variant
/// when you want errors on misconfiguration.
///
/// `scenario` must have `asset_class_returns` populated for every class in
/// `allocations`. Missing classes default to a flat zero return series.
/// `allocations` must sum to 1.0; the function does not re-validate.
pub fn vul_return_assumption_from_scenario(
    scenario: &super::generator::GeneratedScenario,
    allocations: HashMap<AssetClass, f64>,
) -> VulReturnAssumption {
    let mut return_series: HashMap<AssetClass, Vec<f64>> = HashMap::new();
    for class in allocations.keys() {
        return_series.insert(*class, Vec::with_capacity(scenario.months.len()));
    }
    for m in &scenario.months {
        if let Some(per_class) = &m.asset_class_returns {
            for (class, ret) in per_class {
                if let Some(series) = return_series.get_mut(class) {
                    series.push(*ret);
                }
            }
        }
        // For any class in `allocations` not present in this month's
        // per-class returns, push 0.0 so the series stays aligned.
        for (class, series) in return_series.iter_mut() {
            if series.len() < (m.month + 1) as usize {
                let _ = class;
                series.push(0.0);
            }
        }
    }
    VulReturnAssumption::Scenario {
        allocations,
        return_series,
    }
}

/// Strict variant of [`vul_return_assumption_from_scenario`].
///
/// Validates that:
/// - `allocations` is non-empty,
/// - allocation values are non-negative and sum to within `1e-6` of 1.0,
/// - every class in `allocations` is present in the scenario's per-class
///   returns for every month.
///
/// Returns [`ScenarioError::InvalidParameters`] otherwise. Use this in
/// production wiring (registry binding, projection setup) where silent
/// zero-fill would mask configuration errors.
pub fn vul_return_assumption_from_scenario_strict(
    scenario: &super::generator::GeneratedScenario,
    allocations: HashMap<AssetClass, f64>,
) -> Result<VulReturnAssumption, ScenarioError> {
    if allocations.is_empty() {
        return Err(ScenarioError::InvalidParameters(
            "allocations must be non-empty".to_string(),
        ));
    }
    let mut total = 0.0;
    for (class, &alloc) in &allocations {
        if !alloc.is_finite() || alloc < 0.0 {
            return Err(ScenarioError::InvalidParameters(format!(
                "allocation for {class:?} must be finite and non-negative ({alloc})"
            )));
        }
        total += alloc;
    }
    if !total.is_finite() || (total - 1.0).abs() > 1e-6 {
        return Err(ScenarioError::InvalidParameters(format!(
            "allocations must sum to 1.0 (got {total})"
        )));
    }

    // Every class in allocations must appear in every month's per-class
    // returns. (Slice 2 generators emit all configured classes every
    // month, so a class missing for any month means the scenario was
    // generated against a different MultiAssetClassConfig.)
    for (i, m) in scenario.months.iter().enumerate() {
        let per_class = m.asset_class_returns.as_ref().ok_or_else(|| {
            ScenarioError::InvalidParameters(format!(
                "scenario month {i} has no asset_class_returns; \
                 the scenario was not generated with a MultiAssetClassConfig"
            ))
        })?;
        for class in allocations.keys() {
            if !per_class.iter().any(|(c, _)| c == class) {
                return Err(ScenarioError::InvalidParameters(format!(
                    "allocation class {class:?} is not present in scenario month {i}"
                )));
            }
        }
    }

    Ok(vul_return_assumption_from_scenario(scenario, allocations))
}

/// Extract per-class monthly return series ONCE from `scenario` for sharing
/// across every VUL/VA policy in the scenario via [`Arc<ScenarioReturnSeries>`].
///
/// Validates that every month in `scenario` carries `asset_class_returns` and
/// tracks only classes present in **every** month (matching the strict
/// contract of [`vul_return_assumption_from_scenario_strict`]).
pub fn extract_scenario_return_series(
    scenario: &super::generator::GeneratedScenario,
) -> Result<ScenarioReturnSeries, ScenarioError> {
    let n_months = scenario.months.len();
    let mut series: [Option<Vec<f64>>; AssetClass::COUNT] = std::array::from_fn(|_| None);
    let mut present_in_all: [bool; AssetClass::COUNT] = [false; AssetClass::COUNT];

    for (i, m) in scenario.months.iter().enumerate() {
        let per_class = m.asset_class_returns.as_ref().ok_or_else(|| {
            ScenarioError::InvalidParameters(format!(
                "scenario month {i} has no asset_class_returns; \
                 the scenario was not generated with a MultiAssetClassConfig"
            ))
        })?;
        let mut seen_this_month = [false; AssetClass::COUNT];
        for &(class, ret) in per_class {
            let idx = class.index();
            seen_this_month[idx] = true;
            if i == 0 {
                let mut v = Vec::with_capacity(n_months);
                v.push(ret);
                series[idx] = Some(v);
                present_in_all[idx] = true;
            } else if present_in_all[idx]
                && let Some(ref mut v) = series[idx]
            {
                v.push(ret);
            }
        }
        if i > 0 {
            for idx in 0..AssetClass::COUNT {
                if present_in_all[idx] && !seen_this_month[idx] {
                    present_in_all[idx] = false;
                    series[idx] = None;
                }
            }
        }
    }

    Ok(ScenarioReturnSeries::from_array(series))
}

/// Bind a policy's `allocations` to a pre-extracted [`Arc<ScenarioReturnSeries>`]
/// in O(1) without cloning per-month return vectors.
///
/// Enforces the same validation rules as [`vul_return_assumption_from_scenario_strict`].
pub fn vul_return_assumption_from_shared_series(
    series: &Arc<ScenarioReturnSeries>,
    allocations: HashMap<AssetClass, f64>,
) -> Result<VulReturnAssumption, ScenarioError> {
    vul_return_assumption_from_shared_series_with_offset(series, allocations, 0)
}

/// Bind a seasoned or at-issue policy's `allocations` to a pre-extracted
/// [`Arc<ScenarioReturnSeries>`] in O(1), applying `month_offset`
/// (`start_policy_month.saturating_sub(1)`) so seasoned in-force policies read
/// scenario month 0 on their first projection month without cloning per-policy
/// padded vectors.
pub fn vul_return_assumption_from_shared_series_with_offset(
    series: &Arc<ScenarioReturnSeries>,
    allocations: HashMap<AssetClass, f64>,
    month_offset: u32,
) -> Result<VulReturnAssumption, ScenarioError> {
    if allocations.is_empty() {
        return Err(ScenarioError::InvalidParameters(
            "allocations must be non-empty".to_string(),
        ));
    }
    let mut total = 0.0;
    let mut alloc_array = [0.0_f64; AssetClass::COUNT];
    for (&class, &alloc) in &allocations {
        if !alloc.is_finite() || alloc < 0.0 {
            return Err(ScenarioError::InvalidParameters(format!(
                "allocation for {class:?} is invalid ({alloc})"
            )));
        }
        if series.get(class).is_none() {
            return Err(ScenarioError::InvalidParameters(format!(
                "allocation class {class:?} is not present in scenario return series"
            )));
        }
        total += alloc;
        alloc_array[class.index()] = alloc;
    }
    if !total.is_finite() || (total - 1.0).abs() > 1e-6 {
        return Err(ScenarioError::InvalidParameters(format!(
            "allocations must sum to 1.0 (got {total})"
        )));
    }

    Ok(VulReturnAssumption::SharedScenario {
        allocations,
        alloc_array,
        series: Arc::clone(series),
        month_offset,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_class_config() -> MultiAssetClassConfig {
        MultiAssetClassConfig {
            classes: vec![
                AssetClassSpec {
                    class: AssetClass::Equity,
                    model: AssetClassReturnModel::Gbm {
                        mu: 0.08,
                        sigma: 0.16,
                    },
                    correlation_with_factors: [-0.2, 0.0, 0.0],
                    initial_value: 1.0,
                },
                AssetClassSpec {
                    class: AssetClass::InternationalEquity,
                    model: AssetClassReturnModel::Gbm {
                        mu: 0.07,
                        sigma: 0.18,
                    },
                    correlation_with_factors: [-0.15, 0.0, 0.0],
                    initial_value: 1.0,
                },
            ],
            class_correlations: vec![vec![1.0, 0.7], vec![0.7, 1.0]],
        }
    }

    #[test]
    fn validates_well_formed_two_class_config() {
        two_class_config().validate().unwrap();
    }

    #[test]
    fn rejects_duplicate_class() {
        let mut cfg = two_class_config();
        cfg.classes[1].class = AssetClass::Equity;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_negative_sigma() {
        let mut cfg = two_class_config();
        cfg.classes[0].model = AssetClassReturnModel::Gbm {
            mu: 0.08,
            sigma: -0.01,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_correlation_out_of_range() {
        let mut cfg = two_class_config();
        cfg.classes[0].correlation_with_factors[0] = 1.5;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_wrong_size_class_corr() {
        let mut cfg = two_class_config();
        cfg.class_correlations = vec![vec![1.0]];
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_non_unit_diagonal() {
        let mut cfg = two_class_config();
        cfg.class_correlations[0][0] = 0.99;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_non_symmetric() {
        let mut cfg = two_class_config();
        cfg.class_correlations[0][1] = 0.5;
        cfg.class_correlations[1][0] = 0.6;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn gbm_count_matches_class_count() {
        let cfg = two_class_config();
        assert_eq!(cfg.gbm_count(), 2);
    }

    // ─────────────────────────────────────────────────────────────────
    //  RSLN-2 RegimeSwitching (esg-equity-regimes S4, PR-1)
    // ─────────────────────────────────────────────────────────────────

    fn regime_switching_model() -> AssetClassReturnModel {
        AssetClassReturnModel::RegimeSwitching {
            mu_low: 0.08,
            sigma_low: 0.12,
            mu_high: -0.05,
            sigma_high: 0.30,
            p_low_to_high: 0.05,
            p_high_to_low: 0.20,
            initial_regime: Regime::Low,
        }
    }

    /// One GBM class + one RegimeSwitching class — two correlated-diffusion
    /// classes, so `class_correlations` is 2×2.
    fn gbm_plus_regime_config() -> MultiAssetClassConfig {
        MultiAssetClassConfig {
            classes: vec![
                AssetClassSpec {
                    class: AssetClass::Equity,
                    model: AssetClassReturnModel::Gbm {
                        mu: 0.08,
                        sigma: 0.16,
                    },
                    correlation_with_factors: [-0.2, 0.0, 0.0],
                    initial_value: 1.0,
                },
                AssetClassSpec {
                    class: AssetClass::InternationalEquity,
                    model: regime_switching_model(),
                    correlation_with_factors: [-0.15, 0.0, 0.0],
                    initial_value: 1.0,
                },
            ],
            class_correlations: vec![vec![1.0, 0.5], vec![0.5, 1.0]],
        }
    }

    #[test]
    fn validates_well_formed_regime_switching_config() {
        gbm_plus_regime_config().validate().unwrap();
    }

    #[test]
    fn correlated_class_count_counts_gbm_and_regime() {
        let cfg = gbm_plus_regime_config();
        assert_eq!(cfg.correlated_class_count(), 2);
        assert_eq!(cfg.gbm_count(), 1); // only the GBM class
    }

    #[test]
    fn regime_switching_rejects_negative_sigma() {
        let mut cfg = gbm_plus_regime_config();
        cfg.classes[1].model = AssetClassReturnModel::RegimeSwitching {
            mu_low: 0.08,
            sigma_low: 0.12,
            mu_high: -0.05,
            sigma_high: -0.30,
            p_low_to_high: 0.05,
            p_high_to_low: 0.20,
            initial_regime: Regime::Low,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn regime_switching_rejects_transition_prob_out_of_range() {
        let mut cfg = gbm_plus_regime_config();
        cfg.classes[1].model = AssetClassReturnModel::RegimeSwitching {
            mu_low: 0.08,
            sigma_low: 0.12,
            mu_high: -0.05,
            sigma_high: 0.30,
            p_low_to_high: 1.5,
            p_high_to_low: 0.20,
            initial_regime: Regime::Low,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn regime_switching_rejects_wrong_class_corr_size() {
        // A 2×2 matrix is required (2 correlated-diffusion classes); a 1×1 fails.
        let mut cfg = gbm_plus_regime_config();
        cfg.class_correlations = vec![vec![1.0]];
        assert!(cfg.validate().is_err());
    }

    // ─────────────────────────────────────────────────────────────────
    //  StochasticVolJumps (esg-equity-regimes S4, PR-2)
    // ─────────────────────────────────────────────────────────────────

    fn svjumps_model() -> AssetClassReturnModel {
        AssetClassReturnModel::StochasticVolJumps {
            mu: 0.06,
            sigma_bar: 0.18,
            vol_persistence: 0.90,
            vol_of_vol: 0.30,
            jump_intensity: 1.0,
            jump_mean: -0.05,
            jump_vol: 0.10,
        }
    }

    fn gbm_plus_svjumps_config() -> MultiAssetClassConfig {
        MultiAssetClassConfig {
            classes: vec![
                AssetClassSpec {
                    class: AssetClass::Equity,
                    model: AssetClassReturnModel::Gbm {
                        mu: 0.08,
                        sigma: 0.16,
                    },
                    correlation_with_factors: [-0.2, 0.0, 0.0],
                    initial_value: 1.0,
                },
                AssetClassSpec {
                    class: AssetClass::RealEstate,
                    model: svjumps_model(),
                    correlation_with_factors: [-0.1, 0.0, 0.0],
                    initial_value: 1.0,
                },
            ],
            class_correlations: vec![vec![1.0, 0.4], vec![0.4, 1.0]],
        }
    }

    #[test]
    fn validates_well_formed_svjumps_config() {
        gbm_plus_svjumps_config().validate().unwrap();
    }

    #[test]
    fn svjumps_counts_as_correlated_class() {
        let cfg = gbm_plus_svjumps_config();
        assert_eq!(cfg.correlated_class_count(), 2);
        assert_eq!(cfg.gbm_count(), 1);
    }

    #[test]
    fn svjumps_rejects_negative_sigma_bar() {
        let mut cfg = gbm_plus_svjumps_config();
        cfg.classes[1].model = AssetClassReturnModel::StochasticVolJumps {
            mu: 0.06,
            sigma_bar: -0.18,
            vol_persistence: 0.90,
            vol_of_vol: 0.30,
            jump_intensity: 1.0,
            jump_mean: -0.05,
            jump_vol: 0.10,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn svjumps_rejects_vol_persistence_out_of_range() {
        let mut cfg = gbm_plus_svjumps_config();
        cfg.classes[1].model = AssetClassReturnModel::StochasticVolJumps {
            mu: 0.06,
            sigma_bar: 0.18,
            vol_persistence: 1.0, // must be < 1
            vol_of_vol: 0.30,
            jump_intensity: 1.0,
            jump_mean: -0.05,
            jump_vol: 0.10,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn svjumps_rejects_negative_jump_intensity() {
        let mut cfg = gbm_plus_svjumps_config();
        cfg.classes[1].model = AssetClassReturnModel::StochasticVolJumps {
            mu: 0.06,
            sigma_bar: 0.18,
            vol_persistence: 0.90,
            vol_of_vol: 0.30,
            jump_intensity: -1.0,
            jump_mean: -0.05,
            jump_vol: 0.10,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn regime_initial_defaults_to_low_when_omitted() {
        // `#[serde(default)] initial_regime` → Low when absent from the payload.
        let json = r#"{"RegimeSwitching":{"mu_low":0.08,"sigma_low":0.12,
            "mu_high":-0.05,"sigma_high":0.30,"p_low_to_high":0.05,"p_high_to_low":0.20}}"#;
        let model: AssetClassReturnModel = serde_json::from_str(json).unwrap();
        match model {
            AssetClassReturnModel::RegimeSwitching { initial_regime, .. } => {
                assert_eq!(initial_regime, Regime::Low);
            }
            _ => panic!("expected RegimeSwitching"),
        }
        assert_eq!(Regime::default(), Regime::Low);
    }

    // ─────────────────────────────────────────────────────────────────
    //  Strict bridge variant (Slice 3)
    // ─────────────────────────────────────────────────────────────────

    fn one_month_scenario_with_classes(
        classes: &[AssetClass],
    ) -> crate::scenario::GeneratedScenario {
        use crate::scenario::GeneratedMonth;
        let per_class = classes.iter().map(|c| (*c, 0.01_f64)).collect::<Vec<_>>();
        crate::scenario::GeneratedScenario {
            scenario_index: 0,
            months: vec![GeneratedMonth {
                month: 0,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: vec![(12, 0.04)],
                equity_return: None,
                asset_class_returns: Some(per_class),
                factor_values: [0.0; 3],
                derived: Vec::new(),
            }],
        }
    }

    #[test]
    fn strict_rejects_empty_allocations() {
        let s = one_month_scenario_with_classes(&[AssetClass::Equity]);
        assert!(vul_return_assumption_from_scenario_strict(&s, HashMap::new()).is_err());
    }

    #[test]
    fn strict_rejects_negative_allocation() {
        let s = one_month_scenario_with_classes(&[AssetClass::Equity]);
        let mut alloc = HashMap::new();
        alloc.insert(AssetClass::Equity, -0.1);
        assert!(vul_return_assumption_from_scenario_strict(&s, alloc).is_err());
    }

    #[test]
    fn strict_rejects_allocations_not_summing_to_one() {
        let s = one_month_scenario_with_classes(&[AssetClass::Equity, AssetClass::FixedIncome]);
        let mut alloc = HashMap::new();
        alloc.insert(AssetClass::Equity, 0.6);
        alloc.insert(AssetClass::FixedIncome, 0.3);
        assert!(vul_return_assumption_from_scenario_strict(&s, alloc).is_err());
    }

    #[test]
    fn strict_rejects_allocation_class_missing_from_scenario() {
        let s = one_month_scenario_with_classes(&[AssetClass::Equity]);
        let mut alloc = HashMap::new();
        alloc.insert(AssetClass::FixedIncome, 1.0);
        assert!(vul_return_assumption_from_scenario_strict(&s, alloc).is_err());
    }

    #[test]
    fn strict_rejects_scenario_without_asset_class_returns() {
        use crate::scenario::GeneratedMonth;
        let scenario = crate::scenario::GeneratedScenario {
            scenario_index: 0,
            months: vec![GeneratedMonth {
                month: 0,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: vec![(12, 0.04)],
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.0; 3],
                derived: Vec::new(),
            }],
        };
        let mut alloc = HashMap::new();
        alloc.insert(AssetClass::Equity, 1.0);
        assert!(vul_return_assumption_from_scenario_strict(&scenario, alloc).is_err());
    }

    #[test]
    fn strict_happy_path_returns_scenario_assumption() {
        let s = one_month_scenario_with_classes(&[AssetClass::Equity, AssetClass::FixedIncome]);
        let mut alloc = HashMap::new();
        alloc.insert(AssetClass::Equity, 0.7);
        alloc.insert(AssetClass::FixedIncome, 0.3);
        let assumption = vul_return_assumption_from_scenario_strict(&s, alloc).unwrap();
        match assumption {
            VulReturnAssumption::Scenario {
                allocations,
                return_series,
            } => {
                assert_eq!(allocations.len(), 2);
                assert_eq!(return_series.len(), 2);
                assert_eq!(return_series[&AssetClass::Equity].len(), 1);
                assert_eq!(return_series[&AssetClass::FixedIncome].len(), 1);
            }
            _ => panic!("expected Scenario variant"),
        }
    }

    #[test]
    fn validate_and_strict_reject_non_finite_parameters() {
        let base_cfg = || MultiAssetClassConfig {
            classes: vec![
                AssetClassSpec {
                    class: AssetClass::Equity,
                    model: AssetClassReturnModel::Gbm {
                        mu: 0.08,
                        sigma: 0.16,
                    },
                    initial_value: 1.0,
                    correlation_with_factors: [0.0; 3],
                },
                AssetClassSpec {
                    class: AssetClass::FixedIncome,
                    model: AssetClassReturnModel::RateDerived {
                        kind: RateDerivedKind::Duration { years: 7.0 },
                    },
                    initial_value: 1.0,
                    correlation_with_factors: [0.0; 3],
                },
            ],
            class_correlations: vec![vec![1.0]],
        };
        assert!(base_cfg().validate().is_ok());

        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut c = base_cfg();
            c.classes[0].model = AssetClassReturnModel::Gbm {
                mu: bad,
                sigma: 0.16,
            };
            assert!(c.validate().is_err(), "gbm.mu={bad}");

            let mut c = base_cfg();
            c.classes[0].model = AssetClassReturnModel::Gbm {
                mu: 0.08,
                sigma: bad,
            };
            assert!(c.validate().is_err(), "gbm.sigma={bad}");

            let mut c = base_cfg();
            c.classes[1].model = AssetClassReturnModel::RateDerived {
                kind: RateDerivedKind::Duration { years: bad },
            };
            assert!(c.validate().is_err(), "duration.years={bad}");

            let mut c = base_cfg();
            c.classes[0].initial_value = bad;
            assert!(c.validate().is_err(), "initial_value={bad}");

            let mut c = base_cfg();
            c.class_correlations[0][0] = bad;
            assert!(c.validate().is_err(), "class_correlations diag={bad}");

            let s = one_month_scenario_with_classes(&[AssetClass::Equity]);
            let mut alloc = HashMap::new();
            alloc.insert(AssetClass::Equity, bad);
            assert!(
                vul_return_assumption_from_scenario_strict(&s, alloc).is_err(),
                "strict alloc={bad}"
            );
        }
    }
}
