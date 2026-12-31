//! Stochastic credit-spread / rating-migration scenario generation
//! (esg-stochastic-credit S5).
//!
//! **Self-contained pure math** — this module has **no `insurance-core`
//! dependency** (it lives in the pure-calc layer; `insurance-core` is only a
//! dev-dependency of this crate). It therefore defines its own credit-quality
//! scale ([`CreditRating`]) and spread representation, independent of
//! `insurance-core::alm::credit_spread::{GradedCreditSpreads, NaicRating}`.
//! Bridging the two is a later integration concern.
//!
//! # Models
//!
//! - **Excess-Return Decomposition** ([`ExcessReturnConfig`] → [`CreditSpreadPath`]):
//!   a CIR-style mean-reverting, positivity-preserving OAS process, with each
//!   month's credit excess return decomposed into
//!   `carry − spread_duration·ΔOAS − default_loss`. Drives `GeneratedMonth.credit_spread`
//!   when set on [`super::ScenarioConfig::credit`] (flight-to-quality via `rate_beta`).
//! - **Reduced-form rating migration** ([`RatingMigrationConfig`] →
//!   [`MigrationScenario`] via [`simulate_migration`]): a continuous-time Markov
//!   rating generator `Q`, monthly `P = exp(Q·dt)`, modulated by a stochastic
//!   credit-cycle factor ([`CreditCycleConfig`], OU + jumps) that scales downgrade
//!   intensities (downgrade clustering); `Default` is absorbing. Security-level and
//!   standalone (not embedded in `GeneratedMonth`).
//!
//! [`CreditPreset`] bundles both models for a documented calibration
//! (`data/scenarios/credit_2025.toml`).
//!
//! All credit randomness is deterministic per `(seed, scenario_index)`, drawn from
//! a `ChaCha12Rng` via [`scenario_rng`] using [`STREAM_CREDIT`] / [`STREAM_MIGRATION`],
//! disjoint from the rate and S4 idiosyncratic streams.
//!
//! # Limitations (ASOP-56)
//!
//! Real-world (P-measure) only — no risk-neutral / CDS-implied jump compensator
//! (`Measure::RiskNeutral` in `scenario::riskneutral` covers GBM equity only).
//! Only the OAS diffusion is rate-correlated; rating
//! migration is coupled across names only through the shared credit-cycle
//! modulator (no name-level copula). The shipped preset's calibration is
//! illustrative, not fitted to a specific market history.

use nalgebra::SMatrix;
use rand::RngExt;
use rand_chacha::ChaCha12Rng;
use rand_distr::{Distribution, Poisson, StandardNormal};
use serde::{Deserialize, Serialize};

use super::{STREAM_CREDIT, STREAM_MIGRATION, ScenarioError, scenario_rng};

/// Ordered credit-quality scale (highest → lowest) with an absorbing `Default`.
///
/// `Ord` is the **quality order**: `Aaa < Aa < … < Caa < Default`, so a *greater*
/// value is a *worse* credit. Seven non-default classes mirror the common
/// letter buckets; `Default` is the absorbing state used by the migration model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditRating {
    /// Highest quality.
    Aaa,
    Aa,
    A,
    Baa,
    Ba,
    B,
    /// Lowest non-default quality.
    Caa,
    /// Absorbing default state.
    Default,
}

impl CreditRating {
    /// All states in quality order (index 0 = `Aaa` … index 7 = `Default`).
    pub const ALL: [CreditRating; 8] = [
        CreditRating::Aaa,
        CreditRating::Aa,
        CreditRating::A,
        CreditRating::Baa,
        CreditRating::Ba,
        CreditRating::B,
        CreditRating::Caa,
        CreditRating::Default,
    ];

    /// Row/column index in the migration generator matrix (quality order).
    #[inline]
    pub const fn as_index(self) -> usize {
        self as usize
    }

    /// Inverse of [`as_index`](Self::as_index); `None` if out of range.
    pub fn from_index(i: usize) -> Option<CreditRating> {
        Self::ALL.get(i).copied()
    }

    /// Whether this is the absorbing default state.
    pub fn is_default(self) -> bool {
        matches!(self, CreditRating::Default)
    }
}

// ── Model A: Excess-Return Decomposition ─────────────────────────────

/// Configuration for the excess-return / stochastic-OAS model.
///
/// The OAS follows a CIR-style mean-reverting, non-negative process; the monthly
/// credit excess return decomposes into carry, spread mark-to-market, and a
/// default/frictional loss. Parameters are annualized where a rate is implied.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExcessReturnConfig {
    /// Mean-reversion speed `κ` (annual); the reversion timescale is ≈ `1/κ` years.
    pub kappa: f64,
    /// Long-run OAS `θ` (the process reverts to this).
    pub theta: f64,
    /// OAS volatility `σ`.
    pub sigma: f64,
    /// Initial OAS at month 0.
    pub oas0: f64,
    /// Spread duration (years) used for the mark-to-market term.
    pub spread_duration: f64,
    /// Default/frictional loss as a fraction `c ∈ [0, 1]` of the trailing carry.
    pub loss_fraction: f64,
    /// Flight-to-quality loading on the rate level shock, `∈ [-1, 1]` (used by the
    /// integration seam; a negative value widens spreads as rates fall). Ignored
    /// by the standalone generator, which draws an independent innovation.
    pub rate_beta: f64,
}

impl ExcessReturnConfig {
    /// Validate the configuration (esg-stochastic-credit REQ-010).
    pub fn validate(&self) -> Result<(), ScenarioError> {
        for (name, v) in [
            ("kappa", self.kappa),
            ("theta", self.theta),
            ("sigma", self.sigma),
            ("oas0", self.oas0),
            ("spread_duration", self.spread_duration),
            ("loss_fraction", self.loss_fraction),
            ("rate_beta", self.rate_beta),
        ] {
            if !v.is_finite() {
                return Err(ScenarioError::InvalidParameters(format!(
                    "ExcessReturnConfig.{name} must be finite (got {v})"
                )));
            }
        }
        if self.kappa < 0.0
            || self.theta < 0.0
            || self.sigma < 0.0
            || self.oas0 < 0.0
            || self.spread_duration < 0.0
        {
            return Err(ScenarioError::InvalidParameters(
                "ExcessReturnConfig kappa/theta/sigma/oas0/spread_duration must be non-negative"
                    .to_string(),
            ));
        }
        if !(0.0..=1.0).contains(&self.loss_fraction) {
            return Err(ScenarioError::InvalidParameters(format!(
                "ExcessReturnConfig.loss_fraction must be in [0, 1] (got {})",
                self.loss_fraction
            )));
        }
        if self.rate_beta.abs() > 1.0 {
            return Err(ScenarioError::InvalidParameters(format!(
                "ExcessReturnConfig.rate_beta must be in [-1, 1] (got {})",
                self.rate_beta
            )));
        }
        Ok(())
    }

    /// One monthly OAS step + excess-return decomposition (esg-stochastic-credit
    /// REQ-011/012). `eps` is the standardized OAS innovation; `dt` the year
    /// fraction (1/12). The CIR `√OAS` diffusion + the `max(0, …)` floor keep OAS
    /// non-negative.
    pub(crate) fn step(&self, oas_prev: f64, eps: f64, dt: f64) -> CreditMonth {
        let drift = self.kappa * (self.theta - oas_prev) * dt;
        let diffusion = self.sigma * (oas_prev * dt).max(0.0).sqrt() * eps;
        let oas = (oas_prev + drift + diffusion).max(0.0);
        let d_oas = oas - oas_prev;
        let carry = oas_prev * dt;
        let price_return = self.spread_duration * d_oas;
        let default_loss = self.loss_fraction * oas_prev * dt;
        let excess_return = carry - price_return - default_loss;
        CreditMonth {
            oas,
            carry,
            price_return,
            default_loss,
            excess_return,
        }
    }
}

/// One month of the excess-return decomposition. The identity
/// `excess_return == carry − price_return − default_loss` holds exactly.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct CreditMonth {
    /// End-of-month OAS (non-negative).
    pub oas: f64,
    /// Spread income earned over the month (`OAS_{t-1}·dt`).
    pub carry: f64,
    /// Mark-to-market from the spread change (`spread_duration·ΔOAS`); positive
    /// when spreads widened (a loss).
    pub price_return: f64,
    /// Default/frictional loss over the month (`loss_fraction·OAS_{t-1}·dt`).
    pub default_loss: f64,
    /// Net credit excess return (`carry − price_return − default_loss`).
    pub excess_return: f64,
}

/// A generated credit excess-return path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreditSpreadPath {
    /// One entry per projected month.
    pub months: Vec<CreditMonth>,
}

/// Selects the credit model that drives the per-month `credit_spread` when set on
/// [`super::ScenarioConfig::credit`] (esg-stochastic-credit REQ-020). Only the
/// excess-return (stochastic-OAS) model is embedded here; the rating-migration
/// model is a standalone generator (it is security-level, not a single spread).
/// Externally tagged — in TOML a `[credit.excess_return]` sub-table.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditModelConfig {
    /// Drive `credit_spread` from the stochastic-OAS excess-return model.
    ExcessReturn(ExcessReturnConfig),
}

impl CreditModelConfig {
    /// Validate the selected model's configuration.
    pub fn validate(&self) -> Result<(), ScenarioError> {
        match self {
            CreditModelConfig::ExcessReturn(c) => c.validate(),
        }
    }

    /// The excess-return config backing this model.
    pub(crate) fn excess_return(&self) -> &ExcessReturnConfig {
        match self {
            CreditModelConfig::ExcessReturn(c) => c,
        }
    }
}

/// Generate a standalone credit excess-return path of length `months`
/// (esg-stochastic-credit REQ-013). The OAS innovation is drawn from the credit
/// RNG seeded deterministically from `(seed, STREAM_CREDIT, index)` via
/// [`scenario_rng`]. The caller is responsible for [`ExcessReturnConfig::validate`].
pub fn generate_credit_path(
    cfg: &ExcessReturnConfig,
    seed: u64,
    index: u32,
    months: u32,
) -> CreditSpreadPath {
    let mut rng = scenario_rng(seed, STREAM_CREDIT, index);
    let dt: f64 = 1.0 / 12.0;
    let mut oas = cfg.oas0;
    let mut out = Vec::with_capacity(months as usize);
    for _ in 0..months {
        let eps: f64 = StandardNormal.sample(&mut rng);
        let m = cfg.step(oas, eps, dt);
        oas = m.oas;
        out.push(m);
    }
    CreditSpreadPath { months: out }
}

// ── Model B: Reduced-form rating migration ───────────────────────────

/// Stochastic credit-cycle modulator (OU + compound-Poisson jumps). It scales
/// the **downgrade** intensities of the rating generator each month; positive
/// jumps spike downgrade/default rates, producing downgrade clustering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreditCycleConfig {
    /// Mean-reversion speed `κ_m` (annual) of the modulator (reverts to 0).
    pub kappa_m: f64,
    /// Modulator diffusion volatility `σ_m`.
    pub sigma_m: f64,
    /// Annual jump intensity `λ ≥ 0` (expected modulator jumps per year).
    pub jump_intensity: f64,
    /// Mean jump size (positive ⇒ downgrade spikes).
    pub jump_mean: f64,
    /// Jump-size volatility `≥ 0`.
    pub jump_vol: f64,
}

impl CreditCycleConfig {
    fn validate(&self) -> Result<(), ScenarioError> {
        for (name, v) in [
            ("kappa_m", self.kappa_m),
            ("sigma_m", self.sigma_m),
            ("jump_intensity", self.jump_intensity),
            ("jump_mean", self.jump_mean),
            ("jump_vol", self.jump_vol),
        ] {
            if !v.is_finite() {
                return Err(ScenarioError::InvalidParameters(format!(
                    "CreditCycleConfig.{name} must be finite (got {v})"
                )));
            }
        }
        if self.kappa_m < 0.0
            || self.sigma_m < 0.0
            || self.jump_intensity < 0.0
            || self.jump_vol < 0.0
        {
            return Err(ScenarioError::InvalidParameters(
                "CreditCycleConfig kappa_m/sigma_m/jump_intensity/jump_vol must be non-negative"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Advance the modulator one month on `rng` (OU step + compound-Poisson jumps)
    /// using precomputed `sqrt_dt` and hoisted `jump_poisson`.
    fn step_precomputed(
        &self,
        m_prev: f64,
        dt: f64,
        sqrt_dt: f64,
        jump_poisson: Option<&Poisson<f64>>,
        rng: &mut ChaCha12Rng,
    ) -> f64 {
        let eta: f64 = StandardNormal.sample(rng);
        let mut m = (1.0 - self.kappa_m * dt) * m_prev + self.sigma_m * sqrt_dt * eta;
        if let Some(pois) = jump_poisson {
            let n = pois.sample(rng) as u64;
            for _ in 0..n {
                let s: f64 = StandardNormal.sample(rng);
                m += self.jump_mean + self.jump_vol * s;
            }
        }
        m
    }
}

/// Configuration for the reduced-form rating-migration model
/// (esg-stochastic-credit REQ-030). The generator matrix `Q` is `8×8` over the
/// [`CreditRating`] states (quality order; `Default` absorbing). A monthly
/// transition matrix `P_t = exp(Q_t·dt)` is formed from the modulated generator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RatingMigrationConfig {
    /// `8×8` annual generator `Q`: off-diagonals ≥ 0, each row sums to 0, the
    /// `Default` (last) row all-zero (absorbing).
    pub generator: Vec<Vec<f64>>,
    /// Stochastic credit-cycle modulator scaling downgrade intensities.
    pub modulator: CreditCycleConfig,
    /// OAS per rating (len 8, in quality order; non-negative, non-decreasing).
    pub rating_spreads: Vec<f64>,
}

impl RatingMigrationConfig {
    /// Number of rating states (incl. `Default`).
    const N: usize = 8; // CreditRating::ALL.len()

    /// Validate the configuration (esg-stochastic-credit REQ-030).
    pub fn validate(&self) -> Result<(), ScenarioError> {
        if self.generator.len() != Self::N {
            return Err(ScenarioError::InvalidParameters(format!(
                "RatingMigrationConfig.generator must be {0}×{0} (got {1} rows)",
                Self::N,
                self.generator.len()
            )));
        }
        for (i, row) in self.generator.iter().enumerate() {
            if row.len() != Self::N {
                return Err(ScenarioError::InvalidParameters(format!(
                    "generator row {i} has {} cols, expected {}",
                    row.len(),
                    Self::N
                )));
            }
            let mut sum = 0.0;
            for (j, &q) in row.iter().enumerate() {
                if !q.is_finite() {
                    return Err(ScenarioError::InvalidParameters(format!(
                        "generator[{i}][{j}] must be finite (got {q})"
                    )));
                }
                if i != j && q < 0.0 {
                    return Err(ScenarioError::InvalidParameters(format!(
                        "generator off-diagonal [{i}][{j}] must be ≥ 0 (got {q})"
                    )));
                }
                sum += q;
            }
            if sum.abs() > 1e-9 {
                return Err(ScenarioError::InvalidParameters(format!(
                    "generator row {i} must sum to 0 (got {sum})"
                )));
            }
        }
        // Default (last) row must be all-zero (absorbing).
        if self.generator[Self::N - 1].iter().any(|&q| q != 0.0) {
            return Err(ScenarioError::InvalidParameters(
                "generator Default row must be all-zero (absorbing)".to_string(),
            ));
        }
        if self.rating_spreads.len() != Self::N {
            return Err(ScenarioError::InvalidParameters(format!(
                "rating_spreads must have {} entries (got {})",
                Self::N,
                self.rating_spreads.len()
            )));
        }
        let mut prev = f64::NEG_INFINITY;
        for (i, &s) in self.rating_spreads.iter().enumerate() {
            if !s.is_finite() || s < 0.0 {
                return Err(ScenarioError::InvalidParameters(format!(
                    "rating_spreads[{i}] must be finite and non-negative (got {s})"
                )));
            }
            if s < prev {
                return Err(ScenarioError::InvalidParameters(format!(
                    "rating_spreads must be non-decreasing (entry {i} = {s} < {prev})"
                )));
            }
            prev = s;
        }
        self.modulator.validate()
    }

    /// OAS for a rating from the configured map.
    pub fn rating_spread(&self, rating: CreditRating) -> f64 {
        self.rating_spreads[rating.as_index()]
    }

    /// Build the modulated annual generator `Q_t`: scale the downgrade
    /// off-diagonals (`j > i`, worse ratings) by `exp(m)` and rebalance each
    /// non-`Default` row's diagonal to keep the row sum 0.
    fn modulated_generator(&self, m: f64) -> SMatrix<f64, 8, 8> {
        let n = Self::N;
        let scale = crate::common::det_math::exp(m);
        let mut q = SMatrix::<f64, 8, 8>::zeros();
        for i in 0..n - 1 {
            let mut offdiag = 0.0;
            for j in 0..n {
                if i == j {
                    continue;
                }
                let mut v = self.generator[i][j];
                if j > i {
                    v *= scale; // downgrade
                }
                q[(i, j)] = v;
                offdiag += v;
            }
            q[(i, i)] = -offdiag;
        }
        q // Default row left as zeros (absorbing)
    }
}

/// One name's rating path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RatingPath {
    /// Rating at month 0.
    pub initial: CreditRating,
    /// Rating at the end of each projected month.
    pub months: Vec<CreditRating>,
}

/// A generated rating-migration scenario (one path per name).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationScenario {
    /// Per-name rating paths, in the order of the `initial` slice.
    pub names: Vec<RatingPath>,
}

/// Matrix exponential `exp(A)` via scaling-and-squaring with a truncated Taylor
/// series on stack-allocated 8×8 matrices (zero heap allocations, early exit
/// when the Taylor term falls below `1e-16`).
fn matrix_exp(a: &SMatrix<f64, 8, 8>) -> SMatrix<f64, 8, 8> {
    let n = RatingMigrationConfig::N;
    // Scale so the max abs row-sum is ≤ 0.5.
    let mut norm = 0.0_f64;
    for i in 0..n {
        let mut row_sum = 0.0_f64;
        for j in 0..n {
            row_sum += a[(i, j)].abs();
        }
        if row_sum > norm {
            norm = row_sum;
        }
    }
    let s: u32 = if norm > 0.5 {
        (norm / 0.5).log2().ceil().max(0.0) as u32
    } else {
        0
    };
    let scaled = a / 2f64.powi(s as i32);
    let mut term = SMatrix::<f64, 8, 8>::identity();
    let mut result = SMatrix::<f64, 8, 8>::identity();
    for k in 1..=18 {
        term = (term * scaled) / (k as f64);
        result += term;
        if term.abs().max() < 1e-16 {
            break;
        }
    }
    for _ in 0..s {
        result = result * result;
    }
    // Renormalize defensively: clamp tiny negatives, make each row sum to 1.
    for i in 0..n {
        let mut sum = 0.0;
        for j in 0..n {
            if result[(i, j)] < 0.0 {
                result[(i, j)] = 0.0;
            }
            sum += result[(i, j)];
        }
        if sum > 0.0 {
            let inv = 1.0 / sum;
            for j in 0..n {
                result[(i, j)] *= inv;
            }
        }
    }
    result
}

/// Simulate per-name rating paths under the reduced-form migration model
/// (esg-stochastic-credit REQ-032). Each month advances the credit-cycle
/// modulator, forms `P_t = exp(Q_t·dt)`, and draws each non-defaulted name's
/// next rating from its row of `P_t` (inverse CDF). `Default` is absorbing. All
/// randomness is deterministic per `(seed, index)` via the credit RNG. The
/// caller is responsible for [`RatingMigrationConfig::validate`].
pub fn simulate_migration(
    cfg: &RatingMigrationConfig,
    initial: &[CreditRating],
    seed: u64,
    index: u32,
    months: u32,
) -> MigrationScenario {
    let mut rng = scenario_rng(seed, STREAM_MIGRATION, index);
    let n = RatingMigrationConfig::N;
    let dt: f64 = 1.0 / 12.0;
    let sqrt_dt = dt.sqrt();
    let jump_poisson = if cfg.modulator.jump_intensity > 0.0 {
        Poisson::new(cfg.modulator.jump_intensity * dt).ok()
    } else {
        None
    };
    let mut m = 0.0_f64;
    let mut current: Vec<CreditRating> = initial.to_vec();
    let mut paths: Vec<Vec<CreditRating>> = (0..initial.len())
        .map(|_| Vec::with_capacity(months as usize))
        .collect();

    for _ in 0..months {
        m = cfg
            .modulator
            .step_precomputed(m, dt, sqrt_dt, jump_poisson.as_ref(), &mut rng);
        let p = matrix_exp(&(cfg.modulated_generator(m) * dt));
        for (name_idx, rating) in current.iter_mut().enumerate() {
            if !rating.is_default() {
                let row = rating.as_index();
                let u: f64 = rng.random();
                let mut cum = 0.0;
                let mut next = *rating;
                for j in 0..n {
                    cum += p[(row, j)];
                    if u <= cum {
                        next = CreditRating::from_index(j).unwrap();
                        break;
                    }
                }
                *rating = next;
            }
            paths[name_idx].push(*rating);
        }
    }

    MigrationScenario {
        names: initial
            .iter()
            .zip(paths)
            .map(|(init, months)| RatingPath {
                initial: *init,
                months,
            })
            .collect(),
    }
}

// ── Preset bundle ────────────────────────────────────────────────────

/// A documented calibration bundling both credit models
/// (esg-stochastic-credit REQ-040). Loaded from `data/scenarios/credit_2025.toml`.
/// Both fields are plain structs (no enums) so the TOML is a flat
/// `[excess_return]` + `[migration]` shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreditPreset {
    /// Excess-return / stochastic-OAS model (Model A).
    pub excess_return: ExcessReturnConfig,
    /// Reduced-form rating-migration model (Model B).
    pub migration: RatingMigrationConfig,
}

impl CreditPreset {
    /// Validate both models.
    pub fn validate(&self) -> Result<(), ScenarioError> {
        self.excess_return.validate()?;
        self.migration.validate()
    }

    /// Load a `CreditPreset` from a TOML file, validating both models.
    pub fn load(path: &std::path::Path) -> Result<CreditPreset, ScenarioError> {
        let content = std::fs::read_to_string(path).map_err(|e| {
            ScenarioError::InvalidParameters(format!("credit preset {path:?}: {e}"))
        })?;
        let preset: CreditPreset = toml::from_str(&content).map_err(|e| {
            ScenarioError::InvalidParameters(format!("credit preset {path:?}: {e}"))
        })?;
        preset.validate()?;
        Ok(preset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ExcessReturnConfig {
        ExcessReturnConfig {
            kappa: 0.25, // ~4-year reversion
            theta: 0.015,
            sigma: 0.04,
            oas0: 0.03,
            spread_duration: 5.0,
            loss_fraction: 0.20,
            rate_beta: -0.3,
        }
    }

    #[test]
    fn rating_ordering_is_quality_order() {
        assert!(CreditRating::Aaa < CreditRating::Baa);
        assert!(CreditRating::Baa < CreditRating::Default);
        assert_eq!(CreditRating::Aaa.as_index(), 0);
        assert_eq!(CreditRating::Default.as_index(), 7);
        assert_eq!(CreditRating::from_index(3), Some(CreditRating::Baa));
        assert!(CreditRating::Default.is_default());
        assert!(!CreditRating::B.is_default());
    }

    #[test]
    fn config_validates() {
        cfg().validate().unwrap();
    }

    #[test]
    fn config_rejects_negative_sigma() {
        let mut c = cfg();
        c.sigma = -0.01;
        assert!(c.validate().is_err());
    }

    #[test]
    fn config_rejects_loss_fraction_out_of_range() {
        let mut c = cfg();
        c.loss_fraction = 1.5;
        assert!(c.validate().is_err());
    }

    #[test]
    fn config_rejects_rate_beta_out_of_range() {
        let mut c = cfg();
        c.rate_beta = -1.5;
        assert!(c.validate().is_err());
    }

    #[test]
    fn oas_stays_non_negative() {
        // Even with a high vol relative to theta, the √OAS diffusion + floor keep
        // OAS ≥ 0 every month.
        let mut c = cfg();
        c.sigma = 0.12;
        let path = generate_credit_path(&c, 7, 0, 12_000);
        assert!(path.months.iter().all(|m| m.oas >= 0.0));
    }

    #[test]
    fn oas_long_run_mean_near_theta() {
        // Start far from theta; the time-average after burn-in reverts to theta.
        let mut c = cfg();
        c.oas0 = 0.08; // well above theta = 0.015
        let path = generate_credit_path(&c, 11, 0, 24_000);
        let burn = 2_400; // ~10 reversion timescales
        let tail = &path.months[burn..];
        let mean = tail.iter().map(|m| m.oas).sum::<f64>() / tail.len() as f64;
        assert!(
            (mean - c.theta).abs() < 0.004,
            "long-run OAS mean {mean} should be ≈ theta {}",
            c.theta
        );
    }

    #[test]
    fn excess_return_decomposition_identity() {
        let path = generate_credit_path(&cfg(), 3, 1, 5_000);
        for m in &path.months {
            let net = m.carry - m.price_return - m.default_loss;
            assert_eq!(net.to_bits(), m.excess_return.to_bits());
        }
    }

    #[test]
    fn credit_path_deterministic() {
        let a = generate_credit_path(&cfg(), 42, 2, 600);
        let b = generate_credit_path(&cfg(), 42, 2, 600);
        assert_eq!(a.months.len(), b.months.len());
        for (x, y) in a.months.iter().zip(b.months.iter()) {
            assert_eq!(x.oas.to_bits(), y.oas.to_bits());
            assert_eq!(x.excess_return.to_bits(), y.excess_return.to_bits());
        }
    }

    // ── Model B: reduced-form rating migration (PR-3) ────────────────

    /// 8×8 annual generator: upgrades to the next-better rating, downgrades to the
    /// next-worse, and a default intensity rising with worse quality.
    fn test_generator() -> Vec<Vec<f64>> {
        let def = [0.0001, 0.0004, 0.001, 0.004, 0.012, 0.05, 0.15, 0.0];
        let mut q = vec![vec![0.0; 8]; 8];
        for i in 0..7 {
            let up = if i > 0 { 0.06 } else { 0.0 };
            let down = if i < 6 { 0.12 } else { 0.0 };
            if i > 0 {
                q[i][i - 1] = up;
            }
            if i < 6 {
                q[i][i + 1] = down;
            }
            q[i][7] += def[i];
            q[i][i] = -(up + down + def[i]);
        }
        q
    }

    fn migration_cfg(with_jumps: bool) -> RatingMigrationConfig {
        RatingMigrationConfig {
            generator: test_generator(),
            modulator: CreditCycleConfig {
                kappa_m: 0.5,
                sigma_m: 0.2,
                jump_intensity: if with_jumps { 1.0 } else { 0.0 },
                jump_mean: 0.8,
                jump_vol: 0.3,
            },
            rating_spreads: vec![0.005, 0.007, 0.010, 0.015, 0.030, 0.060, 0.120, 0.300],
        }
    }

    #[test]
    fn migration_config_validates() {
        migration_cfg(true).validate().unwrap();
        migration_cfg(false).validate().unwrap();
    }

    #[test]
    fn migration_rejects_bad_row_sum() {
        let mut c = migration_cfg(false);
        c.generator[0][0] = 0.0; // breaks the row-sum-0 invariant
        assert!(c.validate().is_err());
    }

    #[test]
    fn migration_rejects_non_monotone_spreads() {
        let mut c = migration_cfg(false);
        c.rating_spreads[3] = 0.001; // below the prior entry
        assert!(c.validate().is_err());
    }

    #[test]
    fn migration_rejects_non_absorbing_default() {
        let mut c = migration_cfg(false);
        c.generator[7][6] = 0.1;
        c.generator[7][7] = -0.1;
        assert!(c.validate().is_err());
    }

    #[test]
    fn transition_matrix_is_row_stochastic() {
        let cfg = migration_cfg(false);
        let p = matrix_exp(&(cfg.modulated_generator(0.4) * (1.0 / 12.0)));
        for i in 0..8 {
            let sum: f64 = (0..8).map(|j| p[(i, j)]).sum();
            assert!((sum - 1.0).abs() < 1e-9, "row {i} sums to {sum}");
            for j in 0..8 {
                assert!(p[(i, j)] >= 0.0);
            }
        }
    }

    #[test]
    fn rating_spread_lookup_monotone() {
        let c = migration_cfg(false);
        let mut prev = f64::NEG_INFINITY;
        for r in CreditRating::ALL {
            let s = c.rating_spread(r);
            assert!(s >= prev);
            prev = s;
        }
    }

    #[test]
    fn migration_default_is_absorbing() {
        // Start all names at B (high default intensity); once any reaches Default,
        // it stays there for the rest of the path.
        let initial = vec![CreditRating::B; 500];
        let scen = simulate_migration(&migration_cfg(true), &initial, 9, 0, 360);
        for path in &scen.names {
            let mut defaulted = false;
            for &r in &path.months {
                if defaulted {
                    assert_eq!(r, CreditRating::Default, "default must be absorbing");
                }
                if r.is_default() {
                    defaulted = true;
                }
            }
        }
    }

    #[test]
    fn migration_quality_ordering() {
        // Lower initial rating ⇒ higher cumulative default frequency.
        let mut initial = vec![CreditRating::A; 2000];
        initial.extend(vec![CreditRating::B; 2000]);
        let scen = simulate_migration(&migration_cfg(false), &initial, 5, 0, 180);
        let defaulted = |paths: &[RatingPath]| -> f64 {
            let d = paths
                .iter()
                .filter(|p| p.months.last().is_some_and(|r| r.is_default()))
                .count();
            d as f64 / paths.len() as f64
        };
        let a_frac = defaulted(&scen.names[..2000]);
        let b_frac = defaulted(&scen.names[2000..]);
        assert!(
            b_frac > a_frac,
            "B default frac {b_frac} should exceed A {a_frac}"
        );
    }

    #[test]
    fn migration_downgrade_clustering() {
        // The credit-cycle jumps make downgrades co-move: the per-month count of
        // downgrades across names has higher variance with jumps than without.
        let initial = vec![CreditRating::Baa; 600];
        let months = 360;
        let monthly_downgrade_var = |with_jumps: bool| -> f64 {
            let scen = simulate_migration(&migration_cfg(with_jumps), &initial, 13, 0, months);
            let counts: Vec<f64> = (0..months as usize)
                .map(|t| {
                    scen.names
                        .iter()
                        .filter(|p| {
                            let cur = p.months[t].as_index();
                            let prev = if t == 0 {
                                p.initial.as_index()
                            } else {
                                p.months[t - 1].as_index()
                            };
                            cur > prev // a downgrade (worse rating) this month
                        })
                        .count() as f64
                })
                .collect();
            let n = counts.len() as f64;
            let mean = counts.iter().sum::<f64>() / n;
            counts.iter().map(|c| (c - mean).powi(2)).sum::<f64>() / n
        };
        let var_jumps = monthly_downgrade_var(true);
        let var_none = monthly_downgrade_var(false);
        assert!(
            var_jumps > var_none,
            "downgrade-count variance with jumps {var_jumps} should exceed without {var_none}"
        );
    }

    #[test]
    fn migration_deterministic() {
        let initial = vec![CreditRating::A, CreditRating::Baa, CreditRating::Ba];
        let a = simulate_migration(&migration_cfg(true), &initial, 77, 1, 240);
        let b = simulate_migration(&migration_cfg(true), &initial, 77, 1, 240);
        for (pa, pb) in a.names.iter().zip(b.names.iter()) {
            assert_eq!(pa.months, pb.months);
        }
    }
}
