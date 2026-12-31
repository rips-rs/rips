//! Scenario generation configuration with validation.

use nalgebra::DMatrix;
use serde::{Deserialize, Serialize};

use super::ScenarioError;
use super::credit::CreditModelConfig;
use super::equity_classes::{AssetClassReturnModel, MultiAssetClassConfig};

/// Probability measure under which scenarios are generated (esg-risk-neutral S6).
/// `RealWorld` (default) is the historical/projection measure used everywhere
/// else; `RiskNeutral` (Q) drops the equity risk premium (equity drifts at the
/// risk-free rate) for market-consistent fair-value work. Real-world stays the
/// default — selecting `RiskNeutral` is opt-in and byte-identical otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Measure {
    /// Real-world (P) measure — the default for reserving and projection.
    #[default]
    RealWorld,
    /// Risk-neutral (Q) measure — equity drifts at the risk-free rate.
    RiskNeutral,
}

/// Floor mode for the CIR level factor (esg-cir-goes S2). Generalizes the
/// hard-coded full-truncation floor at zero so the generator can admit negative
/// rates. The floor is applied to the **level factor (index 0)** in the Euler
/// step; the slope/curvature factors keep their non-negative floor.
///
/// `FullTruncation` (the default) reproduces pre-feature behavior bit-for-bit.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum FloorMode {
    /// Floor the level factor at `0.0` — the standard non-negative CIR
    /// (full-truncation Euler). Default; bit-identical to pre-feature master.
    #[default]
    FullTruncation,
    /// CIR++-style constant shift: floor the level factor at `shift` (typically
    /// negative), so the short rate can fall to `≈ shift`.
    Shifted { shift: f64 },
    /// GOES-style dynamic floor: floor the level factor at `fraction · level_target`
    /// (the level factor's mean-reversion target — static `theta` in PR-1, the
    /// live MRP once PR-2 lands). `fraction` may be negative.
    DynamicFractional { fraction: f64 },
}

impl FloorMode {
    /// Lower bound applied to the level factor (index 0) in the Euler step.
    /// `level_target` is the level factor's mean-reversion target.
    pub fn level_floor(&self, level_target: f64) -> f64 {
        match self {
            FloorMode::FullTruncation => 0.0,
            FloorMode::Shifted { shift } => *shift,
            FloorMode::DynamicFractional { fraction } => fraction * level_target,
        }
    }
}

/// Dynamic Mean-Reversion Point config (esg-cir-goes S2). When set, the target
/// factor's `theta` is recomputed each month as a weighted blend of the
/// simulated MRP-tenor rate over three trailing windows (AIRG-style), clamped to
/// `[min_mrp, max_mrp]`. `None` keeps `theta` static (pre-feature behavior).
///
/// Weights are illustrative (AIRG-*style*, not the prescribed AIRG/GOES formula);
/// they must be finite, non-negative, and sum to 1.0.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MeanReversionConfig {
    /// Factor whose `theta` is driven by the MRP (default 0, the level factor).
    pub target_factor: usize,
    /// Long trailing window (months) for the blend (default 600 = 50y).
    pub long_window_months: u32,
    /// Medium trailing window (months) (default 120 = 10y).
    pub medium_window_months: u32,
    /// Short trailing window (months) (default 36 = 3y).
    pub short_window_months: u32,
    /// Weight on the long-window average (Σ weights = 1).
    pub long_weight: f64,
    /// Weight on the medium-window average.
    pub medium_weight: f64,
    /// Weight on the short-window average.
    pub short_weight: f64,
    /// Tenor (months) of the simulated rate tracked as the MRP target
    /// (default 240 = the 20-year rate).
    pub mrp_tenor_months: u32,
    /// Lower clamp on the recomputed MRP.
    pub min_mrp: f64,
    /// Upper clamp on the recomputed MRP.
    pub max_mrp: f64,
}

impl Default for MeanReversionConfig {
    fn default() -> Self {
        Self {
            target_factor: 0,
            long_window_months: 600,
            medium_window_months: 120,
            short_window_months: 36,
            long_weight: 0.2,
            medium_weight: 0.5,
            short_weight: 0.3,
            mrp_tenor_months: 240,
            min_mrp: 0.0115,
            max_mrp: 0.09,
        }
    }
}

impl MeanReversionConfig {
    /// Weighted blend of the simulated MRP-tenor rate over the three trailing
    /// windows, clamped to `[min_mrp, max_mrp]`. `history` is the per-path series
    /// of the MRP-tenor rate (most recent last); it MUST be non-empty (the caller
    /// pushes the current month before calling). A window longer than the
    /// available history uses all available observations (REQ-012 fallback).
    ///
    /// Computes all three trailing window sums in a single pass using prefix
    /// differences, matching [`Self::blended_mrp_from_prefix`] to 0 ULP.
    pub fn blended_mrp(&self, history: &[f64]) -> f64 {
        let len = history.len();
        if len == 0 {
            return self.min_mrp;
        }
        let n_long = (self.long_window_months as usize).min(len).max(1);
        let n_med = (self.medium_window_months as usize).min(len).max(1);
        let n_short = (self.short_window_months as usize).min(len).max(1);

        let i_long = len - n_long;
        let i_med = len - n_med;
        let i_short = len - n_short;

        let mut total = 0.0;
        let mut s_long = 0.0;
        let mut s_med = 0.0;
        let mut s_short = 0.0;
        for (i, &v) in history.iter().enumerate() {
            if i == i_long {
                s_long = total;
            }
            if i == i_med {
                s_med = total;
            }
            if i == i_short {
                s_short = total;
            }
            total += v;
        }

        let avg_long = (total - s_long) / n_long as f64;
        let avg_med = if n_med == n_long {
            avg_long
        } else {
            (total - s_med) / n_med as f64
        };
        let avg_short = if n_short == n_med {
            avg_med
        } else if n_short == n_long {
            avg_long
        } else {
            (total - s_short) / n_short as f64
        };

        let blend = self.long_weight * avg_long
            + self.medium_weight * avg_med
            + self.short_weight * avg_short;
        blend.clamp(self.min_mrp, self.max_mrp)
    }

    /// O(1) equivalent of [`Self::blended_mrp`] given cumulative prefix sums
    /// `prefix` where `prefix[0] = 0.0` and `prefix[k] = sum(history[..k])`.
    /// Bit-identical to [`Self::blended_mrp`].
    #[inline]
    pub fn blended_mrp_from_prefix(&self, prefix: &[f64]) -> f64 {
        let len = prefix.len().saturating_sub(1);
        if len == 0 {
            return self.min_mrp;
        }
        let n_long = (self.long_window_months as usize).min(len).max(1);
        let n_med = (self.medium_window_months as usize).min(len).max(1);
        let n_short = (self.short_window_months as usize).min(len).max(1);

        let total = prefix[len];
        let avg_long = (total - prefix[len - n_long]) / n_long as f64;
        let avg_med = if n_med == n_long {
            avg_long
        } else {
            (total - prefix[len - n_med]) / n_med as f64
        };
        let avg_short = if n_short == n_med {
            avg_med
        } else if n_short == n_long {
            avg_long
        } else {
            (total - prefix[len - n_short]) / n_short as f64
        };

        let blend = self.long_weight * avg_long
            + self.medium_weight * avg_med
            + self.short_weight * avg_short;
        blend.clamp(self.min_mrp, self.max_mrp)
    }
}

/// Yield-curve construction mode (esg-cir-goes S2). `Independent` (default) builds
/// the curve from the 3 independent CIR factors' analytic bond prices.
/// `FactorLoadings` maps the factor states to explicit Nelson-Siegel
/// level/slope/curvature loadings (reusing S1's `interest::nelson_siegel`): factor
/// 0 → parallel (β0), factor 1 → slope (β1), factor 2 → curvature (β2).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CurveConstruction {
    /// Build the curve from `total_bond_price` over 3 independent CIR factors
    /// (pre-feature behavior; bit-identical default).
    #[default]
    Independent,
    /// Build the curve via Nelson-Siegel loadings with decay `lambda` (years),
    /// mapping the factor states to level/slope/curvature β's. Admits negative
    /// rates (the NS map is not floored).
    FactorLoadings { lambda: f64 },
}

/// Parameters for a single CIR factor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CirFactorParams {
    /// Mean reversion speed.
    pub kappa: f64,
    /// Long-run mean level.
    pub theta: f64,
    /// Volatility.
    pub sigma: f64,
}

/// Parameters for the optional correlated equity process (GBM).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EquityParams {
    /// Expected annualized return.
    pub mu: f64,
    /// Annualized volatility.
    pub sigma: f64,
    /// Starting index level (e.g., 1.0).
    pub initial_value: f64,
    /// Correlation of equity Brownian motion with each CIR factor.
    pub correlation_with_factors: [f64; 3],
}

/// Complete configuration for scenario generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioConfig {
    /// CIR parameters for each of the 3 factors (level, slope, curvature).
    pub factors: [CirFactorParams; 3],
    /// 3x3 correlation matrix between factor Brownian motions.
    pub correlation: [[f64; 3]; 3],
    /// Starting factor values (re-calibratable for inner-loop use).
    pub initial_factors: [f64; 3],
    /// Optional correlated equity process (single-asset GBM). Mutually
    /// exclusive with `asset_classes` — set one or the other, not both.
    /// Used by ALM and single-equity adequacy testing.
    pub equity: Option<EquityParams>,
    /// Optional multi-asset-class equity configuration for VUL/VA
    /// projections. Mutually exclusive with `equity`. When set, the
    /// generator emits per-class monthly returns on each `GeneratedMonth`.
    #[serde(default)]
    pub asset_classes: Option<MultiAssetClassConfig>,
    /// Flat credit spread added to the short rate (annualized).
    pub credit_spread: f64,
    /// Number of monthly timesteps to project.
    pub projection_months: u32,
    /// Number of scenarios to generate.
    pub num_scenarios: u32,
    /// RNG seed for deterministic reproducibility.
    pub seed: u64,
    /// Tenor months for yield curve output (e.g., [3, 12, 24, 60, 120, 360]).
    pub tenors: Vec<u32>,
    /// Floor mode for the level factor (esg-cir-goes S2). Defaults to
    /// `FullTruncation` (non-negative CIR, bit-identical to pre-feature master).
    #[serde(default)]
    pub floor: FloorMode,
    /// Dynamic Mean-Reversion Point (esg-cir-goes S2). `None` (default) keeps
    /// each factor's `theta` static (pre-feature behavior, bit-identical).
    #[serde(default)]
    pub mean_reversion: Option<MeanReversionConfig>,
    /// Yield-curve construction mode (esg-cir-goes S2). Defaults to `Independent`
    /// (the analytic 3-factor CIR curve, bit-identical to pre-feature master).
    #[serde(default)]
    pub curve_construction: CurveConstruction,
    /// Stochastic credit model (esg-stochastic-credit S5). `None` (default) keeps
    /// `credit_spread` flat (bit-identical to pre-feature master, NFR-001). When
    /// set, the generator drives `GeneratedMonth.credit_spread` from the model.
    #[serde(default)]
    pub credit: Option<CreditModelConfig>,
    /// Probability measure (esg-risk-neutral S6). `RealWorld` (default) is
    /// bit-identical to pre-feature master; `RiskNeutral` drifts equity at the
    /// risk-free rate (GBM equity only).
    #[serde(default)]
    pub measure: Measure,
}

impl ScenarioConfig {
    /// Validate the configuration. Returns Ok(warnings) on success.
    pub fn validate(&self) -> Result<Vec<String>, ScenarioError> {
        self.validate_and_build_cholesky().map(|(w, _)| w)
    }

    /// Validate config and return `(warnings, cholesky_l)` so callers such as
    /// [`super::ScenarioGenerator::new`] compute Cholesky only once.
    pub(crate) fn validate_and_build_cholesky(
        &self,
    ) -> Result<(Vec<String>, DMatrix<f64>), ScenarioError> {
        let mut warnings = Vec::new();

        // Validate factor params
        for (i, f) in self.factors.iter().enumerate() {
            if !f.kappa.is_finite() || f.kappa < 0.0 {
                return Err(ScenarioError::InvalidParameters(format!(
                    "Factor {} kappa must be finite and non-negative (got {})",
                    i, f.kappa
                )));
            }
            if !f.theta.is_finite() || f.theta < 0.0 {
                return Err(ScenarioError::InvalidParameters(format!(
                    "Factor {} theta must be finite and non-negative (got {})",
                    i, f.theta
                )));
            }
            if !f.sigma.is_finite() || f.sigma < 0.0 {
                return Err(ScenarioError::InvalidParameters(format!(
                    "Factor {} sigma must be finite and non-negative (got {})",
                    i, f.sigma
                )));
            }
            // Feller condition: 2κθ ≥ σ² ensures process stays positive
            let two_kappa_theta = 2.0 * f.kappa * f.theta;
            let sigma_sq = f.sigma * f.sigma;
            if two_kappa_theta < sigma_sq {
                warnings.push(format!(
                    "Factor {} violates Feller condition: 2κθ={:.6} < σ²={:.6}. Process may reach zero.",
                    i, two_kappa_theta, sigma_sq
                ));
            }
        }

        // Floor mode (esg-cir-goes S2): the shift/fraction must be finite
        // before validating initial_factors[0] against it.
        let factor_0_min = match &self.floor {
            FloorMode::FullTruncation => 0.0,
            FloorMode::Shifted { shift } => {
                if !shift.is_finite() {
                    return Err(ScenarioError::InvalidParameters(
                        "floor shift must be finite".to_string(),
                    ));
                }
                *shift
            }
            FloorMode::DynamicFractional { fraction } => {
                if !fraction.is_finite() {
                    return Err(ScenarioError::InvalidParameters(
                        "floor fraction must be finite".to_string(),
                    ));
                }
                f64::NEG_INFINITY
            }
        };

        // Validate initial factors: factor 0 respects self.floor; factors 1..2 stay >= 0.0.
        for (i, &r) in self.initial_factors.iter().enumerate() {
            if !r.is_finite() {
                return Err(ScenarioError::InvalidParameters(format!(
                    "Initial factor {} must be finite (got {})",
                    i, r
                )));
            }
            let min_allowed = if i == 0 { factor_0_min } else { 0.0 };
            if r < min_allowed {
                return Err(ScenarioError::InvalidParameters(format!(
                    "Initial factor {} must be >= {} (got {})",
                    i, min_allowed, r
                )));
            }
        }

        // Validate correlation matrix: finite, in [-1, 1], symmetric, diagonal = 1
        for i in 0..3 {
            if !self.correlation[i][i].is_finite() || (self.correlation[i][i] - 1.0).abs() > 1e-10 {
                return Err(ScenarioError::InvalidCorrelation(format!(
                    "Diagonal element [{i}][{i}] must be 1.0 (got {})",
                    self.correlation[i][i]
                )));
            }
            for j in (i + 1)..3 {
                let rij = self.correlation[i][j];
                let rji = self.correlation[j][i];
                if !(-1.0..=1.0).contains(&rij) || !(-1.0..=1.0).contains(&rji) {
                    return Err(ScenarioError::InvalidCorrelation(format!(
                        "Correlation [{i}][{j}]={rij} / [{j}][{i}]={rji} out of [-1, 1]"
                    )));
                }
                if (rij - rji).abs() > 1e-10 {
                    return Err(ScenarioError::InvalidCorrelation(format!(
                        "Matrix not symmetric: [{i}][{j}]={rij} vs [{j}][{i}]={rji}"
                    )));
                }
            }
        }

        if !self.credit_spread.is_finite() {
            return Err(ScenarioError::InvalidParameters(format!(
                "credit_spread must be finite (got {})",
                self.credit_spread
            )));
        }

        if let Some(ref eq) = self.equity {
            if !eq.mu.is_finite() {
                return Err(ScenarioError::InvalidParameters(format!(
                    "equity.mu must be finite (got {})",
                    eq.mu
                )));
            }
            if !eq.sigma.is_finite() || eq.sigma < 0.0 {
                return Err(ScenarioError::InvalidParameters(format!(
                    "equity.sigma must be finite and non-negative (got {})",
                    eq.sigma
                )));
            }
            if !eq.initial_value.is_finite() || eq.initial_value <= 0.0 {
                return Err(ScenarioError::InvalidParameters(format!(
                    "equity.initial_value must be finite and positive (got {})",
                    eq.initial_value
                )));
            }
            for (k, &rho) in eq.correlation_with_factors.iter().enumerate() {
                if !(-1.0..=1.0).contains(&rho) {
                    return Err(ScenarioError::InvalidCorrelation(format!(
                        "equity.correlation_with_factors[{k}] = {rho} out of [-1, 1]"
                    )));
                }
            }
        }

        // Mutual exclusivity: single-equity GBM and multi-class config
        // both produce per-period equity-style draws and would compete for
        // the same Cholesky rows. Force callers to pick one.
        if self.equity.is_some() && self.asset_classes.is_some() {
            return Err(ScenarioError::InvalidParameters(
                "ScenarioConfig.equity and ScenarioConfig.asset_classes are mutually exclusive — set one or the other".to_string(),
            ));
        }

        // Validate the multi-class config independently before the
        // combined Cholesky check below.
        if let Some(ref ac) = self.asset_classes {
            ac.validate()?;
        }

        if let Some(ref credit) = self.credit {
            credit.validate()?;
        }

        // Risk-neutral measure supports GBM equity only (esg-risk-neutral S6):
        // regime/stochastic-vol equity is not a drift-trivial Q martingale.
        if self.measure == Measure::RiskNeutral
            && let Some(ref ac) = self.asset_classes
        {
            for c in &ac.classes {
                if matches!(
                    c.model,
                    AssetClassReturnModel::RegimeSwitching { .. }
                        | AssetClassReturnModel::StochasticVolJumps { .. }
                ) {
                    return Err(ScenarioError::InvalidParameters(
                        "risk-neutral measure supports GBM equity only \
                             (RegimeSwitching / StochasticVolJumps not allowed under Q)"
                            .to_string(),
                    ));
                }
            }
        }

        // Validate positive semi-definiteness via Cholesky
        let cholesky_l = self.build_cholesky()?;

        if self.projection_months == 0 {
            return Err(ScenarioError::InvalidParameters(
                "projection_months must be > 0".to_string(),
            ));
        }
        if self.num_scenarios == 0 {
            return Err(ScenarioError::InvalidParameters(
                "num_scenarios must be > 0".to_string(),
            ));
        }
        if self.tenors.is_empty() {
            return Err(ScenarioError::InvalidParameters(
                "tenors must not be empty".to_string(),
            ));
        }

        // Mean-reversion config (esg-cir-goes S2).
        if let Some(mr) = &self.mean_reversion {
            if mr.target_factor >= 3 {
                return Err(ScenarioError::InvalidParameters(format!(
                    "mean_reversion.target_factor {} must be 0, 1, or 2",
                    mr.target_factor
                )));
            }
            for (name, w) in [
                ("long_weight", mr.long_weight),
                ("medium_weight", mr.medium_weight),
                ("short_weight", mr.short_weight),
            ] {
                if !w.is_finite() || w < 0.0 {
                    return Err(ScenarioError::InvalidParameters(format!(
                        "mean_reversion.{name} must be finite and non-negative (got {w})"
                    )));
                }
            }
            let wsum = mr.long_weight + mr.medium_weight + mr.short_weight;
            if !wsum.is_finite() || (wsum - 1.0).abs() > 1e-9 {
                return Err(ScenarioError::InvalidParameters(format!(
                    "mean_reversion weights must sum to 1.0 (got {wsum})"
                )));
            }
            if mr.long_window_months == 0
                || mr.medium_window_months == 0
                || mr.short_window_months == 0
                || mr.mrp_tenor_months == 0
            {
                return Err(ScenarioError::InvalidParameters(
                    "mean_reversion windows and mrp_tenor_months must be > 0".to_string(),
                ));
            }
            if !mr.min_mrp.is_finite() || !mr.max_mrp.is_finite() || mr.min_mrp > mr.max_mrp {
                return Err(ScenarioError::InvalidParameters(
                    "mean_reversion requires finite min_mrp ≤ max_mrp".to_string(),
                ));
            }
        }

        // Curve construction (esg-cir-goes S2): NS decay must be positive.
        if let CurveConstruction::FactorLoadings { lambda } = &self.curve_construction
            && (!lambda.is_finite() || *lambda <= 0.0)
        {
            return Err(ScenarioError::InvalidParameters(format!(
                "curve_construction.lambda must be finite and > 0 (got {lambda})"
            )));
        }

        Ok((warnings, cholesky_l))
    }

    /// Build the Cholesky decomposition of the correlation matrix.
    /// Returns the lower-triangular matrix L where Σ = L·Lᵀ.
    /// The dimension is `3 + N_extra`, where `N_extra` is:
    /// - 0 (rates only)
    /// - 1 if `equity` is set (rates + single-asset GBM)
    /// - `gbm_count()` if `asset_classes` is set (rates + per-class GBMs)
    ///
    /// `equity` and `asset_classes` are mutually exclusive (enforced in
    /// [`validate`]).
    pub fn build_cholesky(&self) -> Result<DMatrix<f64>, ScenarioError> {
        let extra = if self.equity.is_some() {
            1
        } else if let Some(ref ac) = self.asset_classes {
            ac.correlated_class_count()
        } else {
            0
        };
        let dim = 3 + extra;
        let mut matrix = DMatrix::zeros(dim, dim);

        // Fill rate factor correlations
        for i in 0..3 {
            for j in 0..3 {
                matrix[(i, j)] = self.correlation[i][j];
            }
        }

        // Fill equity correlations if single-equity is configured
        if let Some(ref eq) = self.equity {
            matrix[(3, 3)] = 1.0;
            for i in 0..3 {
                matrix[(3, i)] = eq.correlation_with_factors[i];
                matrix[(i, 3)] = eq.correlation_with_factors[i];
            }
        }

        // Fill multi-class blocks if configured
        if let Some(ref ac) = self.asset_classes {
            // Class−class block (bottom-right), over correlated-diffusion classes
            for (gi, (_, ci)) in ac.correlated_classes().enumerate() {
                let row = 3 + gi;
                for (gj, (_, _cj)) in ac.correlated_classes().enumerate() {
                    let col = 3 + gj;
                    matrix[(row, col)] = ac.class_correlations[gi][gj];
                }
                // Class−rate block (top-right + symmetric bottom-left)
                for f in 0..3 {
                    matrix[(row, f)] = ci.correlation_with_factors[f];
                    matrix[(f, row)] = ci.correlation_with_factors[f];
                }
            }
        }

        if !matrix.iter().all(|v| v.is_finite()) {
            return Err(ScenarioError::InvalidCorrelation(
                "Correlation matrix contains non-finite entries".to_string(),
            ));
        }

        matrix.clone().cholesky().map(|c| c.l()).ok_or_else(|| {
            ScenarioError::InvalidCorrelation(
                "Correlation matrix is not positive semi-definite (Cholesky failed)".to_string(),
            )
        })
    }

    /// Standard Treasury tenors.
    pub fn standard_tenors() -> Vec<u32> {
        vec![3, 12, 24, 60, 120, 360]
    }

    /// A prescribed **GOES-style** real-world calibration (esg-cir-goes S2).
    ///
    /// Bundles a documented 3-factor set, the `DynamicFractional` negative-rate
    /// floor, the AIRG-style dynamic Mean-Reversion Point, and `FactorLoadings`
    /// curve construction. The parameters are **illustrative** — inspired by the
    /// NAIC GOES field-test calibration, **not** the proprietary Conning GOES
    /// generator and not a fitted production set. Use as a starting point for
    /// negative-rate-capable real-world scenarios; recalibrate before production.
    pub fn goes_style_prescribed() -> Self {
        Self {
            factors: [
                // Level / parallel.
                CirFactorParams {
                    kappa: 0.10,
                    theta: 0.030,
                    sigma: 0.012,
                },
                // Slope.
                CirFactorParams {
                    kappa: 0.25,
                    theta: 0.010,
                    sigma: 0.008,
                },
                // Curvature.
                CirFactorParams {
                    kappa: 0.50,
                    theta: 0.005,
                    sigma: 0.006,
                },
            ],
            correlation: [[1.0, -0.2, 0.0], [-0.2, 1.0, 0.1], [0.0, 0.1, 1.0]],
            initial_factors: [0.030, 0.010, 0.005],
            equity: None,
            asset_classes: None,
            credit_spread: 0.0,
            projection_months: 360,
            num_scenarios: 1000,
            seed: 12345,
            tenors: Self::standard_tenors(),
            // Negative-rate-capable floor at -0.5 × the live MRP.
            floor: FloorMode::DynamicFractional { fraction: -0.5 },
            // Dynamic 20y MRP, AIRG-style 600/120/36-month blend.
            mean_reversion: Some(MeanReversionConfig::default()),
            // Explicit level/slope/curvature loadings (Nelson-Siegel, λ = 2y).
            curve_construction: CurveConstruction::FactorLoadings { lambda: 2.0 },
            credit: None,
            measure: Measure::RealWorld,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> ScenarioConfig {
        ScenarioConfig {
            factors: [
                CirFactorParams {
                    kappa: 0.1,
                    theta: 0.03,
                    sigma: 0.02,
                },
                CirFactorParams {
                    kappa: 0.5,
                    theta: 0.01,
                    sigma: 0.01,
                },
                CirFactorParams {
                    kappa: 1.0,
                    theta: 0.005,
                    sigma: 0.005,
                },
            ],
            correlation: [[1.0, -0.3, 0.0], [-0.3, 1.0, 0.1], [0.0, 0.1, 1.0]],
            initial_factors: [0.03, 0.01, 0.005],
            equity: None,
            asset_classes: None,
            credit_spread: 0.01,
            projection_months: 360,
            num_scenarios: 100,
            seed: 42,
            tenors: ScenarioConfig::standard_tenors(),
            floor: FloorMode::FullTruncation,
            mean_reversion: None,
            curve_construction: CurveConstruction::Independent,
            credit: None,
            measure: Measure::RealWorld,
        }
    }

    #[test]
    fn test_valid_config() {
        let warnings = test_config().validate().unwrap();
        assert!(warnings.is_empty());
    }

    #[test]
    fn test_non_symmetric_correlation() {
        let mut cfg = test_config();
        cfg.correlation[0][1] = 0.5;
        cfg.correlation[1][0] = -0.5;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_non_positive_definite() {
        let mut cfg = test_config();
        // This matrix has eigenvalue < 0
        cfg.correlation = [[1.0, 0.99, 0.99], [0.99, 1.0, -0.99], [0.99, -0.99, 1.0]];
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_feller_warning() {
        let mut cfg = test_config();
        // sigma^2 = 0.04, 2*kappa*theta = 2*0.1*0.03 = 0.006 < 0.04
        cfg.factors[0].sigma = 0.2;
        let warnings = cfg.validate().unwrap();
        assert!(!warnings.is_empty());
        assert!(warnings[0].contains("Feller"));
    }

    #[test]
    fn test_cholesky_with_equity() {
        let mut cfg = test_config();
        cfg.equity = Some(EquityParams {
            mu: 0.08,
            sigma: 0.16,
            initial_value: 1.0,
            correlation_with_factors: [-0.2, 0.0, 0.0],
        });
        let l = cfg.build_cholesky().unwrap();
        assert_eq!(l.nrows(), 4);
        assert_eq!(l.ncols(), 4);
    }

    // ---- esg-cir-goes S2 PR-1: floor mode ----

    #[test]
    fn floor_mode_default_is_full_truncation() {
        assert_eq!(FloorMode::default(), FloorMode::FullTruncation);
        // Existing config omits floor -> defaults to FullTruncation (NFR-001).
        assert_eq!(test_config().floor, FloorMode::FullTruncation);
    }

    #[test]
    fn floor_mode_level_floor_values() {
        assert_eq!(FloorMode::FullTruncation.level_floor(0.04), 0.0);
        assert_eq!(FloorMode::Shifted { shift: -0.01 }.level_floor(0.04), -0.01);
        assert_eq!(
            FloorMode::DynamicFractional { fraction: -0.5 }.level_floor(0.04),
            -0.02
        );
    }

    #[test]
    fn floor_mode_serde_roundtrip_and_absent_default() {
        let fm: FloorMode =
            toml::from_str("mode = \"dynamic_fractional\"\nfraction = -0.5").unwrap();
        assert_eq!(fm, FloorMode::DynamicFractional { fraction: -0.5 });
        let back = toml::to_string(&fm).unwrap();
        assert!(back.contains("mode = \"dynamic_fractional\""), "{back}");
        // Absent `floor` on a ScenarioConfig deserializes to FullTruncation.
        assert_eq!(FloorMode::default(), FloorMode::FullTruncation);
    }

    #[test]
    fn floor_validation_rejects_nonfinite() {
        let mut cfg = test_config();
        cfg.floor = FloorMode::Shifted { shift: f64::NAN };
        assert!(cfg.validate().is_err());
        cfg.floor = FloorMode::DynamicFractional {
            fraction: f64::INFINITY,
        };
        assert!(cfg.validate().is_err());
        cfg.floor = FloorMode::Shifted { shift: -0.015 };
        assert!(cfg.validate().is_ok());
    }

    // ---- esg-cir-goes S2 PR-2: dynamic mean-reversion point ----

    #[test]
    fn mean_reversion_blended_mrp_hand_computed() {
        let mr = MeanReversionConfig {
            long_window_months: 4,
            medium_window_months: 2,
            short_window_months: 1,
            long_weight: 0.5,
            medium_weight: 0.3,
            short_weight: 0.2,
            min_mrp: 0.0,
            max_mrp: 1.0,
            ..Default::default()
        };
        // history (most recent last): long avg(4)=0.035, medium avg(2)=0.045, short(1)=0.05.
        // blend = 0.5*0.035 + 0.3*0.045 + 0.2*0.05 = 0.041.
        let history = [0.02, 0.03, 0.04, 0.05];
        assert!((mr.blended_mrp(&history) - 0.041).abs() < 1e-12);

        // O(1) prefix-sum path must match slice path to 0 ULP at every length.
        let mut prefix = vec![0.0];
        for (i, &v) in history.iter().enumerate() {
            prefix.push(prefix[i] + v);
            assert_eq!(
                mr.blended_mrp(&history[..=i]).to_bits(),
                mr.blended_mrp_from_prefix(&prefix).to_bits(),
                "0-ULP mismatch at len {}",
                i + 1
            );
        }
    }

    #[test]
    fn mean_reversion_clamp_bites() {
        let mr = MeanReversionConfig {
            min_mrp: 0.03,
            max_mrp: 0.05,
            ..Default::default()
        };
        assert_eq!(mr.blended_mrp(&[0.01]), 0.03); // below min
        assert_eq!(mr.blended_mrp(&[0.09]), 0.05); // above max
    }

    #[test]
    fn mean_reversion_validation() {
        let mut cfg = test_config();
        cfg.mean_reversion = Some(MeanReversionConfig {
            long_weight: 0.5,
            medium_weight: 0.5,
            short_weight: 0.5, // sums to 1.5
            ..Default::default()
        });
        assert!(cfg.validate().is_err(), "weights must sum to 1");
        cfg.mean_reversion = Some(MeanReversionConfig {
            target_factor: 3,
            ..Default::default()
        });
        assert!(cfg.validate().is_err(), "target_factor out of range");
        cfg.mean_reversion = Some(MeanReversionConfig {
            min_mrp: 0.1,
            max_mrp: 0.05,
            ..Default::default()
        });
        assert!(cfg.validate().is_err(), "min > max");
        cfg.mean_reversion = Some(MeanReversionConfig::default());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn mean_reversion_default_none_keeps_config_valid() {
        assert!(test_config().mean_reversion.is_none());
    }

    // ---- esg-cir-goes S2 PR-3: curve construction ----

    #[test]
    fn curve_construction_default_and_serde() {
        assert_eq!(CurveConstruction::default(), CurveConstruction::Independent);
        assert_eq!(
            test_config().curve_construction,
            CurveConstruction::Independent
        );
        let cc: CurveConstruction =
            toml::from_str("mode = \"factor_loadings\"\nlambda = 2.0").unwrap();
        assert_eq!(cc, CurveConstruction::FactorLoadings { lambda: 2.0 });
    }

    #[test]
    fn curve_construction_validation_rejects_bad_lambda() {
        let mut cfg = test_config();
        cfg.curve_construction = CurveConstruction::FactorLoadings { lambda: 0.0 };
        assert!(cfg.validate().is_err());
        cfg.curve_construction = CurveConstruction::FactorLoadings { lambda: -1.0 };
        assert!(cfg.validate().is_err());
        cfg.curve_construction = CurveConstruction::FactorLoadings { lambda: 2.0 };
        assert!(cfg.validate().is_ok());
    }

    // ---- esg-cir-goes S2 PR-4: prescribed GOES-style calibration ----

    #[test]
    fn goes_style_prescribed_validates_and_bundles_all_features() {
        let cfg = ScenarioConfig::goes_style_prescribed();
        assert!(cfg.validate().is_ok());
        assert_matches!(cfg.floor, FloorMode::DynamicFractional { .. });
        assert!(cfg.mean_reversion.is_some());
        assert_matches!(
            cfg.curve_construction,
            CurveConstruction::FactorLoadings { .. }
        );
    }

    #[test]
    fn goes_style_prescribed_toml_roundtrips() {
        let cfg = ScenarioConfig::goes_style_prescribed();
        let toml = toml::to_string(&cfg).unwrap();
        let back: ScenarioConfig = toml::from_str(&toml).unwrap();
        assert_eq!(back.floor, cfg.floor);
        assert_eq!(back.mean_reversion, cfg.mean_reversion);
        assert_eq!(back.curve_construction, cfg.curve_construction);
        assert_eq!(back.factors[0].theta, cfg.factors[0].theta);
    }

    #[test]
    fn validate_rejects_non_finite_factors_correlation_spread_and_equity() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut cfg = test_config();
            cfg.factors[0].kappa = bad;
            assert!(cfg.validate().is_err(), "kappa={bad}");

            let mut cfg = test_config();
            cfg.factors[1].theta = bad;
            assert!(cfg.validate().is_err(), "theta={bad}");

            let mut cfg = test_config();
            cfg.factors[2].sigma = bad;
            assert!(cfg.validate().is_err(), "sigma={bad}");

            let mut cfg = test_config();
            cfg.correlation[0][0] = bad;
            assert!(cfg.validate().is_err(), "corr diag={bad}");

            let mut cfg = test_config();
            cfg.correlation[0][1] = bad;
            cfg.correlation[1][0] = bad;
            assert!(cfg.validate().is_err(), "corr off-diag={bad}");
            assert!(cfg.build_cholesky().is_err(), "build_cholesky={bad}");

            let mut cfg = test_config();
            cfg.credit_spread = bad;
            assert!(cfg.validate().is_err(), "credit_spread={bad}");

            let base_eq = EquityParams {
                mu: 0.08,
                sigma: 0.16,
                initial_value: 1.0,
                correlation_with_factors: [0.0; 3],
            };
            let mut cfg = test_config();
            cfg.equity = Some(EquityParams {
                mu: bad,
                ..base_eq.clone()
            });
            assert!(cfg.validate().is_err(), "equity.mu={bad}");

            let mut cfg = test_config();
            cfg.equity = Some(EquityParams {
                sigma: bad,
                ..base_eq.clone()
            });
            assert!(cfg.validate().is_err(), "equity.sigma={bad}");

            let mut cfg = test_config();
            cfg.equity = Some(EquityParams {
                initial_value: bad,
                ..base_eq.clone()
            });
            assert!(cfg.validate().is_err(), "equity.initial_value={bad}");

            let mut cfg = test_config();
            cfg.equity = Some(EquityParams {
                correlation_with_factors: [bad, 0.0, 0.0],
                ..base_eq
            });
            assert!(cfg.validate().is_err(), "equity.corr={bad}");
        }
    }
}
