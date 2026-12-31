//! Closed-form verification of RIPS's 3-factor CIR engine against the **NAIC
//! GOES** Treasury model (goes-verification, PR-1).
//!
//! The NAIC GOES Treasury model (Conning / GEMS) is a 3-factor *extended-CIR*
//! affine short-rate model — the same family as [`super::cir`]. This module
//! encodes the published GOES Treasury parameters and the GOES closed-form
//! auxiliary functions independently, so the tests cross-check that
//! [`super::cir::CirFactor::bond_price`] reproduces the GOES bond price exactly.
//!
//! # GOES ↔ RIPS correspondence
//!
//! GOES state SDE (real-world): `dXᵢ = (θ + λ⁰ + (λ¹ − κ)X)dt + σ√X dW`.
//! GOES per-factor bond price (risk-neutral; the risk premia `λ` do **not** enter
//! the auxiliary functions): `Pᵢ(τ) = exp(Aᵢ(τ) + Bᵢ(τ)·X)` with
//! `γ = √(κ² + 2σ²)`, `denom = (γ+κ)(e^{γτ}−1) + 2γ`,
//! `Bᵢ(τ) = −2(e^{γτ}−1)/denom`, `Aᵢ(τ) = (2θ/σ²)·ln(2γ·e^{(γ+κ)τ/2}/denom)`.
//!
//! RIPS `CirFactor::bond_price(r, τ) = a·e^{−b·r}` uses the *same* `γ` and `denom`,
//! with `b = 2(e^{γτ}−1)/denom = −Bᵢ` and `ln a = (2κθ_ours/σ²)·ln(2γ·e^{(γ+κ)τ/2}/
//! denom)`. The two coincide **iff** `θ_goes = κ · θ_ours` (equivalently
//! `θ_ours = θ_goes / κ`): GOES drifts as `(θ − κX)` with long-run mean `θ/κ`,
//! whereas RIPS drifts as `κ(θ_ours − X)` with long-run mean `θ_ours`.
//!
//! # What GOES has that the default RIPS path does not
//!
//! - **Risk premia `λ⁰, λ¹`** — the essentially-affine `P↔Q` change of measure
//!   (real-world drift `θ + λ⁰ + (λ¹ − κ)X`; the bond-pricing `A/B` are
//!   risk-neutral). Recorded here, used by the (later) distributional harness.
//! - **A CIR++ deterministic shift `l(s)`** that fits the initial market curve
//!   exactly (goes-verification PR-2).
//! - **The specific Dynamic Generalized Fractional Floor** `m(s)` (below), of
//!   which `FloorMode::DynamicFractional` (`floor = fraction·MRP`) is a simpler
//!   variant.
//!
//! # Constraint
//!
//! GOES scenarios cannot be reproduced path-by-path (Conning's proprietary GEMS
//! RNG). This module verifies the **deterministic closed forms** exactly; a
//! distributional comparison is a separate, gated phase.
//!
//! Parameters are cited to the *NAIC GOES Technical Documentation — GOES
//! Parameters / Interest Rate Model* (Conning, 2025). No Conning scenario output
//! is committed.

use std::path::{Path, PathBuf};

use nalgebra::{Matrix3, Vector3};
use rand_distr::{Distribution, StandardNormal};

use super::{STREAM_MAIN, scenario_rng};

use super::cir::CirFactor;

/// One GOES Treasury factor's published parameters (`dX = (θ + λ⁰ + (λ¹ − κ)X)dt
/// + σ√X dW`). `theta`/`kappa`/`sigma` are the risk-neutral CIR parameters;
/// `lambda0`/`lambda1` are the real-world risk premia.
#[derive(Debug, Clone, Copy)]
pub struct GoesFactor {
    /// `θ` (GOES units; long-run mean is `θ/κ`).
    pub theta: f64,
    /// `κ` mean-reversion speed.
    pub kappa: f64,
    /// `σ` volatility.
    pub sigma: f64,
    /// `λ⁰` additive risk premium (P↔Q).
    pub lambda0: f64,
    /// `λ¹` multiplicative risk premium (P↔Q).
    pub lambda1: f64,
}

impl GoesFactor {
    /// The equivalent RIPS [`CirFactor`] (`θ_ours = θ_goes / κ`), whose
    /// `bond_price` reproduces this factor's GOES bond price.
    pub fn as_cir_factor(&self) -> CirFactor {
        CirFactor {
            kappa: self.kappa,
            theta: self.theta / self.kappa,
            sigma: self.sigma,
        }
    }
}

/// NAIC GOES Treasury model parameters (3 factors). Source: *NAIC GOES Technical
/// Documentation — GOES Parameters* (Conning, 2025).
pub const GOES_TREASURY: [GoesFactor; 3] = [
    GoesFactor {
        theta: 0.470582,
        kappa: 9.761558,
        sigma: 0.025265,
        lambda0: -0.460539,
        lambda1: 9.539335,
    },
    GoesFactor {
        theta: 0.0155,
        kappa: 0.202316,
        sigma: 0.057519,
        lambda0: -0.008826,
        lambda1: 0.075332,
    },
    GoesFactor {
        theta: 0.001267,
        kappa: 0.000017,
        sigma: 0.048504,
        lambda0: 0.003344,
        lambda1: -0.076174,
    },
];

/// GOES Treasury factor correlation matrix (Source: GOES Parameters doc — only
/// factors 2–3 are correlated, at 0.2).
pub const GOES_FACTOR_CORR: [[f64; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.2], [0.0, 0.2, 1.0]];

// ── Dynamic Generalized Fractional Floor parameters (GOES) ───────────
/// GFF threshold `k` below which flooring applies (0.40%).
pub const GFF_K: f64 = 0.004;
/// GFF terminal fraction `m̄` at `s = k` and `s = s_min` (20%).
pub const GFF_M_BAR: f64 = 0.20;
/// GFF `s₀`: spot rate where `m` is minimised / floored rate is 0 (−2.40%).
pub const GFF_S0: f64 = -0.024;
/// GFF `s_min`: spot rate where `m` returns to its maximum (−6.55%).
pub const GFF_S_MIN: f64 = -0.0655;

/// GOES bond-price auxiliary function `B(τ)` (risk-neutral; independent of the
/// RIPS implementation). `< 0` for `τ > 0`, `→ 0` as `τ → 0`.
pub fn goes_b(kappa: f64, sigma: f64, tau: f64) -> f64 {
    if tau <= 0.0 {
        return 0.0;
    }
    let gamma = (kappa * kappa + 2.0 * sigma * sigma).sqrt();
    let e = crate::common::det_math::exp(gamma * tau);
    let denom = (gamma + kappa) * (e - 1.0) + 2.0 * gamma;
    -2.0 * (e - 1.0) / denom
}

/// GOES bond-price auxiliary function `A(τ)` (risk-neutral). `theta_goes` is the
/// GOES `θ` (long-run mean `θ/κ`).
pub fn goes_a(kappa: f64, sigma: f64, theta_goes: f64, tau: f64) -> f64 {
    if tau <= 0.0 {
        return 0.0;
    }
    let gamma = (kappa * kappa + 2.0 * sigma * sigma).sqrt();
    let e = crate::common::det_math::exp(gamma * tau);
    let denom = (gamma + kappa) * (e - 1.0) + 2.0 * gamma;
    let numerator = 2.0 * gamma * crate::common::det_math::exp((gamma + kappa) * tau / 2.0);
    (2.0 * theta_goes / (sigma * sigma)) * crate::common::det_math::ln(numerator / denom)
}

/// Precomputed per-tenor affine coefficients `(A_i, B_i)` for GOES 3-factor
/// shadow yields: `y(τ) = −(1/τ)(Σ Aᵢ + Σ Bᵢ·Xᵢ)`.
///
/// Precomputing once per tenor eliminates per-month `sqrt`/`exp`/`ln` calls
/// while remaining 0-ULP bit-identical to [`goes_yield`].
#[derive(Debug, Clone, Copy)]
pub struct PrecomputedGoesYield {
    tau: f64,
    a: [f64; 3],
    b: [f64; 3],
}

impl PrecomputedGoesYield {
    /// Precompute `(A_i, B_i)` for `factors` at maturity `tau` (years).
    pub fn new(factors: &[GoesFactor; 3], tau: f64) -> Self {
        if tau <= 0.0 {
            return Self {
                tau,
                a: [0.0; 3],
                b: [0.0; 3],
            };
        }
        Self {
            tau,
            a: std::array::from_fn(|i| {
                let f = &factors[i];
                goes_a(f.kappa, f.sigma, f.theta, tau)
            }),
            b: std::array::from_fn(|i| {
                let f = &factors[i];
                goes_b(f.kappa, f.sigma, tau)
            }),
        }
    }

    /// Evaluate the shadow continuously-compounded yield for state vector `x`.
    #[inline]
    pub fn eval(&self, x: &[f64; 3]) -> f64 {
        if self.tau <= 0.0 {
            return x.iter().sum();
        }
        let mut acc = 0.0;
        for ((&ai, &bi), &xi) in self.a.iter().zip(self.b.iter()).zip(x.iter()) {
            acc += ai + bi * xi;
        }
        -acc / self.tau
    }
}

/// GOES 3-factor risk-neutral continuously-compounded yield at tenor `tau`
/// (years) for state vector `x`: `y(τ) = −(1/τ)(Σ Aᵢ + Σ Bᵢ·Xᵢ)`.
pub fn goes_yield(factors: &[GoesFactor; 3], x: &[f64; 3], tau: f64) -> f64 {
    if tau <= 0.0 {
        return x.iter().sum();
    }
    let mut acc = 0.0;
    for (f, &xi) in factors.iter().zip(x.iter()) {
        acc += goes_a(f.kappa, f.sigma, f.theta, tau) + goes_b(f.kappa, f.sigma, tau) * xi;
    }
    -acc / tau
}

/// GOES Dynamic GFF fraction `m(s)` — a V-shape in the shadow spot rate `s`:
/// `m̄` at `s = k` and `s = s_min`, minimum `m₀ = k/(k − s₀)` at `s = s₀`.
/// `m(s) = m₀ + max(min(s,k) − s₀, 0)·R₀ − max(s₀ − max(s, s_min), 0)·R_min`.
pub fn goes_gff(s: f64, k: f64, m_bar: f64, s0: f64, s_min: f64) -> f64 {
    let m0 = k / (k - s0);
    let r0 = (m_bar - m0) / (k - s0);
    // m returns to its maximum `m̄` at s_min (R_min < 0).
    let r_min = (m0 - m_bar) / (s0 - s_min);
    m0 + (s.min(k) - s0).max(0.0) * r0 - (s0 - s.max(s_min)).max(0.0) * r_min
}

/// GOES floored spot rate: when the shadow spot `s` is below the threshold `k`,
/// scale it up to `m(s)·s + (1 − m(s))·k`; otherwise pass through.
pub fn goes_floored_rate(s: f64, k: f64, m_bar: f64, s0: f64, s_min: f64) -> f64 {
    if s >= k {
        return s;
    }
    let m = goes_gff(s, k, m_bar, s0, s_min);
    m * s + (1.0 - m) * k
}

/// Real-world (P) stationary mean of each factor: the fixed point of the GOES
/// drift `θ + λ⁰ + (λ¹ − κ)X = 0`, i.e. `X*ᵢ = (θᵢ + λ⁰ᵢ)/(κᵢ − λ¹ᵢ)`. Anchoring
/// the initial state here makes the time-homogeneous CIR++ shift hold the median
/// curve at the market anchor over all horizons (no long-horizon drift), since the
/// state starts at — and the linear drift keeps `E[X(t)]` at — its fixed point.
/// (goes-verification follow-up: GOES-faithful state fit.)
pub fn goes_stationary_means(factors: &[GoesFactor; 3]) -> [f64; 3] {
    std::array::from_fn(|i| {
        let f = &factors[i];
        ((f.theta + f.lambda0) / (f.kappa - f.lambda1)).max(0.0)
    })
}

// ── Initial-curve fit (goes-verification PR-2) ────────────────────────

/// Parse a GOES Basic/SERT-Data-Set spot-yield column header into its tenor in
/// years, e.g. `"US Treasury 10 Year Yield - Spot"` → `10.0`,
/// `"US Treasury 6 Month Yield - Spot"` → `0.5`. `None` for non-spot columns.
fn parse_spot_tenor(header: &str) -> Option<f64> {
    let h = header.trim();
    let inner = h
        .strip_prefix("US Treasury ")?
        .strip_suffix(" Yield - Spot")?;
    let (n, unit) = inner.rsplit_once(' ')?;
    let n: f64 = n.trim().parse().ok()?;
    match unit.trim() {
        "Month" => Some(n / 12.0),
        "Year" => Some(n),
        _ => None,
    }
}

/// Read the initial (`TIME 0`, scenario 1) continuously-compounded Treasury spot
/// curve from a GOES output CSV (`Basic_Data_Set_…` or `SERT_Scenarios_Set_…`).
/// Returns `(tenor_years, spot_rate)` pairs sorted by tenor, or `None` if the
/// file is absent/unreadable (callers skip the dependent checks). Reads only the
/// header + first data row.
pub fn read_goes_initial_spot_curve(path: &Path) -> Option<Vec<(f64, f64)>> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(path).ok()?;
    let mut lines = BufReader::new(file).lines();
    let header = lines.next()?.ok()?;
    let first = lines.next()?.ok()?; // scenario 1, TIME 0
    let cols: Vec<&str> = header.split(',').collect();
    let vals: Vec<&str> = first.split(',').collect();
    let mut out = Vec::new();
    for (i, h) in cols.iter().enumerate() {
        if let Some(tau) = parse_spot_tenor(h)
            && let Some(v) = vals.get(i).and_then(|s| s.trim().parse::<f64>().ok())
        {
            out.push((tau, v));
        }
    }
    if out.is_empty() {
        return None;
    }
    out.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    Some(out)
}

/// Default local path to the 2026-03-31 SERT output (`$HOME/Downloads`), or the
/// `GOES_SERT_CSV` override. Not committed; read-only, skip-if-absent.
pub fn default_sert_path() -> PathBuf {
    if let Ok(p) = std::env::var("GOES_SERT_CSV") {
        return PathBuf::from(p);
    }
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join("Downloads/SERT_Scenarios_Set_20260331.csv")
}

/// Default local path to the 2026-03-31 Basic Data Set CSV (the real-world set —
/// must be **unzipped** from `Basic_Data_Set_20260331.zip`). `$HOME/Downloads` or
/// the `GOES_BASIC_DATA_SET_CSV` override. Not committed; read-only, skip-if-absent.
pub fn default_basic_data_set_path() -> PathBuf {
    if let Ok(p) = std::env::var("GOES_BASIC_DATA_SET_CSV") {
        return PathBuf::from(p);
    }
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join("Downloads/Basic_Data_Set_20260331.csv")
}

/// Least-squares fit of the 3 initial state variables `Xᵢ(0)` to an observed
/// continuously-compounded spot curve, per the GOES Initial Treasury Yield
/// Fitting Process — a **regression on the yields**: the affine yield is
/// `y(τ) = c(τ) + Σ dᵢ(τ)·Xᵢ` with `c(τ) = −Σ Aᵢ(τ)/τ` and `dᵢ(τ) = −Bᵢ(τ)/τ`, so
/// `y_obs(τ) − c(τ) = Σ dᵢ(τ)·Xᵢ` is solved by ordinary least squares over the
/// tenors (the residual is then closed exactly by the CIR++ deterministic shift
/// `l(s)`). The long end is implicitly weighted by its tenor density. Returns the
/// fitted `[X₁, X₂, X₃]`.
pub fn fit_initial_states(observed: &[(f64, f64)], factors: &[GoesFactor; 3]) -> [f64; 3] {
    let mut ata = Matrix3::<f64>::zeros();
    let mut atb = Vector3::<f64>::zeros();
    for &(tau, y) in observed {
        if tau <= 0.0 {
            continue;
        }
        let inv_tau = 1.0 / tau;
        let d = Vector3::new(
            -goes_b(factors[0].kappa, factors[0].sigma, tau) * inv_tau,
            -goes_b(factors[1].kappa, factors[1].sigma, tau) * inv_tau,
            -goes_b(factors[2].kappa, factors[2].sigma, tau) * inv_tau,
        );
        let c: f64 = -factors
            .iter()
            .map(|f| goes_a(f.kappa, f.sigma, f.theta, tau))
            .sum::<f64>()
            * inv_tau;
        ata += d * d.transpose();
        atb += d * (y - c);
    }
    let x = ata.lu().solve(&atb).unwrap_or_else(Vector3::zeros);
    [x[0], x[1], x[2]]
}

// ── GOES-faithful generation + distributional comparison (PR-3b) ──────

/// Lower-triangular Cholesky factor of a 3×3 correlation matrix.
fn cholesky3(corr: [[f64; 3]; 3]) -> Matrix3<f64> {
    Matrix3::from_fn(|i, j| corr[i][j])
        .cholesky()
        .expect("correlation matrix must be PSD")
        .l()
}

/// Per-(checkpoint, tenor) sampled floored spot rates across scenarios.
pub struct GoesYieldSamples {
    /// Checkpoint horizons in months.
    pub checkpoints: Vec<u32>,
    /// Tenors in months.
    pub tenors: Vec<u32>,
    /// `spots[checkpoint][tenor]` = one floored spot rate per scenario.
    pub spots: Vec<Vec<Vec<f64>>>,
}

/// A distributional summary of a sample.
#[derive(Debug, Clone, Copy)]
pub struct YieldDist {
    pub mean: f64,
    pub p5: f64,
    pub p50: f64,
    pub p95: f64,
}

fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let pos = q * (sorted.len() as f64 - 1.0);
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - lo as f64;
    sorted[lo] + frac * (sorted[hi] - sorted[lo])
}

impl GoesYieldSamples {
    /// Distribution of the floored spot at a checkpoint/tenor index.
    pub fn dist(&self, ci: usize, ti: usize) -> YieldDist {
        let mut v = self.spots[ci][ti].clone();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mean = v.iter().sum::<f64>() / v.len() as f64;
        YieldDist {
            mean,
            p5: quantile(&v, 0.05),
            p50: quantile(&v, 0.50),
            p95: quantile(&v, 0.95),
        }
    }

    fn empty(checkpoints: &[u32], tenors: &[u32]) -> Self {
        GoesYieldSamples {
            checkpoints: checkpoints.to_vec(),
            tenors: tenors.to_vec(),
            spots: vec![vec![Vec::new(); tenors.len()]; checkpoints.len()],
        }
    }
}

/// One GOES real-world Euler step of the 3 factors:
/// `Xᵢ ← max(0, Xᵢ + (θ + λ⁰ + (λ¹ − κ)X)·dt + σ·√(X·dt)·z)`. The risk premia
/// `λ⁰/λ¹` make this the **real-world** (P) drift; bond/yield pricing still uses
/// the risk-neutral `A/B`.
pub(crate) fn step_goes_real_world(
    x: &mut [f64; 3],
    factors: &[GoesFactor; 3],
    dt: f64,
    z: &[f64; 3],
) {
    for i in 0..3 {
        let f = factors[i];
        let drift = f.theta + f.lambda0 + (f.lambda1 - f.kappa) * x[i];
        let diffusion = f.sigma * (x[i].max(0.0) * dt).sqrt() * z[i];
        x[i] = (x[i] + drift * dt + diffusion).max(0.0);
    }
}

/// Generate GOES-faithful Treasury-yield samples: fit the initial state to the
/// market curve, evolve it under the **real-world** drift (risk premia), price
/// each curve with the risk-neutral `A/B` plus the (time-homogeneous) CIR++ shift
/// that anchors the initial curve, and apply the Dynamic GFF floor. Records the
/// floored spot at each `(checkpoint, tenor)` across `num_scenarios`. Deterministic
/// per `seed`. (esg / goes-verification PR-3b)
#[expect(clippy::too_many_arguments)]
pub fn generate_goes_yield_samples(
    market_curve: &[(f64, f64)],
    factors: &[GoesFactor; 3],
    correlation: [[f64; 3]; 3],
    seed: u64,
    num_scenarios: u32,
    months: u32,
    checkpoints: &[u32],
    tenors_months: &[u32],
) -> GoesYieldSamples {
    // Initial state from the curve-shape fit, floored to keep the CIR diffusion
    // real; the shift absorbs the change so t=0 still hits the market curve. This
    // is faithful at t=0 but drifts at long horizons: the floored state sits far
    // from the real-world stationary mean, and a t=0-fixed shift cannot track the
    // reversion (see the verification report). `_anchored` is the corrected fit.
    let x0_raw = fit_initial_states(market_curve, factors);
    let x0 = [x0_raw[0].max(0.0), x0_raw[1].max(0.0), x0_raw[2].max(0.0)];
    generate_goes_yield_samples_from_x0(
        market_curve,
        factors,
        correlation,
        x0,
        seed,
        num_scenarios,
        months,
        checkpoints,
        tenors_months,
    )
}

/// GOES-faithful state-fit variant: identical to [`generate_goes_yield_samples`]
/// except the initial state is **anchored to the real-world stationary means**
/// ([`goes_stationary_means`]) instead of the curve-shape fit. The deterministic
/// CIR++ shift still reproduces the initial curve exactly (t=0 unchanged), but
/// because the state starts at its drift fixed point the median curve stays at the
/// market anchor over all horizons — removing the systematic long-horizon upward
/// drift of the curve-fit path. (goes-verification follow-up.)
#[expect(clippy::too_many_arguments)]
pub fn generate_goes_yield_samples_anchored(
    market_curve: &[(f64, f64)],
    factors: &[GoesFactor; 3],
    correlation: [[f64; 3]; 3],
    seed: u64,
    num_scenarios: u32,
    months: u32,
    checkpoints: &[u32],
    tenors_months: &[u32],
) -> GoesYieldSamples {
    let x0 = goes_stationary_means(factors);
    generate_goes_yield_samples_from_x0(
        market_curve,
        factors,
        correlation,
        x0,
        seed,
        num_scenarios,
        months,
        checkpoints,
        tenors_months,
    )
}

/// Shared core: evolve `num_scenarios` real-world factor paths from a given
/// non-negative initial state `x0`, price each curve risk-neutrally with the
/// time-homogeneous CIR++ shift anchoring the initial market curve, apply the
/// Dynamic GFF floor, and record the floored spot at each `(checkpoint, tenor)`.
#[expect(clippy::too_many_arguments)]
fn generate_goes_yield_samples_from_x0(
    market_curve: &[(f64, f64)],
    factors: &[GoesFactor; 3],
    correlation: [[f64; 3]; 3],
    x0: [f64; 3],
    seed: u64,
    num_scenarios: u32,
    months: u32,
    checkpoints: &[u32],
    tenors_months: &[u32],
) -> GoesYieldSamples {
    let dt = 1.0 / 12.0;
    let l = cholesky3(correlation);
    let tenors_years: Vec<f64> = tenors_months.iter().map(|&m| m as f64 / 12.0).collect();

    // Time-homogeneous per-tenor shift = market − risk-neutral model at t=0.
    let precomputed_yields: Vec<PrecomputedGoesYield> = tenors_years
        .iter()
        .map(|&tau| PrecomputedGoesYield::new(factors, tau))
        .collect();
    let shift: Vec<f64> = tenors_years
        .iter()
        .zip(precomputed_yields.iter())
        .map(|(&tau, py)| {
            crate::interest::interpolate_linear_f64(market_curve, tau).unwrap_or(0.0) - py.eval(&x0)
        })
        .collect();

    let mut out = GoesYieldSamples::empty(checkpoints, tenors_months);
    let max_cp = checkpoints.iter().copied().max().unwrap_or(0).min(months);

    for s in 0..num_scenarios {
        let mut rng = scenario_rng(seed, STREAM_MAIN, s);
        let mut x = x0;
        for m in 0..=max_cp {
            if let Some(ci) = checkpoints.iter().position(|&c| c == m) {
                for (ti, (py, &sh)) in precomputed_yields.iter().zip(shift.iter()).enumerate() {
                    let shadow = py.eval(&x) + sh;
                    let floored = goes_floored_rate(shadow, GFF_K, GFF_M_BAR, GFF_S0, GFF_S_MIN);
                    out.spots[ci][ti].push(floored);
                }
            }
            if m < max_cp {
                let eps: [f64; 3] = std::array::from_fn(|_| StandardNormal.sample(&mut rng));
                let z: [f64; 3] = std::array::from_fn(|i| (0..3).map(|j| l[(i, j)] * eps[j]).sum());
                step_goes_real_world(&mut x, factors, dt, &z);
            }
        }
    }
    out
}

/// Sample the GOES output CSV (`Basic_Data_Set_…`): for the first `max_scen`
/// scenarios, record the floored Treasury spot at each `(checkpoint month,
/// tenor)`. Streams the file (header + rows), stopping after `max_scen`
/// scenarios; `None` if absent. Tenors are taken from the CSV's spot columns.
pub fn read_goes_output_samples(
    path: &Path,
    checkpoints: &[u32],
    max_scen: u32,
) -> Option<GoesYieldSamples> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(path).ok()?;
    let mut lines = BufReader::new(file).lines();
    let header = lines.next()?.ok()?;
    let cols: Vec<&str> = header.split(',').collect();
    let scen_col = cols.iter().position(|c| c.trim() == "Scen")?;
    let time_col = cols.iter().position(|c| c.trim() == "TIME")?;
    let spot_cols: Vec<(usize, u32)> = cols
        .iter()
        .enumerate()
        .filter_map(|(i, h)| parse_spot_tenor(h).map(|t| (i, (t * 12.0).round() as u32)))
        .collect();
    let tenors: Vec<u32> = spot_cols.iter().map(|&(_, t)| t).collect();
    let cp_set: std::collections::HashSet<u32> = checkpoints.iter().copied().collect();

    let mut out = GoesYieldSamples::empty(checkpoints, &tenors);
    for line in lines {
        let Ok(line) = line else { break };
        let v: Vec<&str> = line.split(',').collect();
        let Some(scen) = v.get(scen_col).and_then(|s| s.trim().parse::<u32>().ok()) else {
            continue;
        };
        if scen > max_scen {
            break;
        }
        let Some(time) = v.get(time_col).and_then(|s| s.trim().parse::<u32>().ok()) else {
            continue;
        };
        if !cp_set.contains(&time) {
            continue;
        }
        let ci = checkpoints.iter().position(|&c| c == time).unwrap();
        for (ti, &(col, _)) in spot_cols.iter().enumerate() {
            if let Some(val) = v.get(col).and_then(|s| s.trim().parse::<f64>().ok()) {
                out.spots[ci][ti].push(val);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn as_cir_factor_maps_theta() {
        let f = GOES_TREASURY[0];
        let cir = f.as_cir_factor();
        assert_eq!(cir.kappa, f.kappa);
        assert_eq!(cir.sigma, f.sigma);
        assert!((cir.theta - f.theta / f.kappa).abs() < 1e-15);
        // Long-run mean θ/κ matches between conventions.
        assert!((cir.theta - 0.470582 / 9.761558).abs() < 1e-12);
    }

    #[test]
    fn goes_b_is_negative_and_vanishes_at_zero() {
        let f = GOES_TREASURY[1];
        assert_eq!(goes_b(f.kappa, f.sigma, 0.0), 0.0);
        for &tau in &[1.0, 5.0, 30.0] {
            assert!(goes_b(f.kappa, f.sigma, tau) < 0.0);
        }
    }

    /// The core verification: RIPS `CirFactor::bond_price` reproduces the GOES
    /// per-factor bond price `exp(A + B·X)` exactly, under `θ_ours = θ_goes/κ`.
    #[test]
    fn bond_price_matches_goes_auxiliary_functions() {
        let taus = [0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 30.0];
        let states = [0.0005, 0.005, 0.02, 0.04, 0.06];
        for f in &GOES_TREASURY {
            let cir = f.as_cir_factor();
            for &tau in &taus {
                let a = goes_a(f.kappa, f.sigma, f.theta, tau);
                let b = goes_b(f.kappa, f.sigma, tau);
                for &x in &states {
                    let ours = cir.bond_price(x, tau);
                    let goes = (a + b * x).exp();
                    let rel = (ours - goes).abs() / goes.abs().max(1e-300);
                    assert!(
                        rel < 1e-10,
                        "factor κ={} τ={tau} X={x}: ours {ours} vs GOES {goes} (rel {rel})",
                        f.kappa
                    );
                }
            }
        }
    }

    /// The 3-factor RIPS yield (via `total_bond_price`) equals the GOES closed-form
    /// yield `−1/τ(Σ A + Σ B·X)`.
    #[test]
    fn yield_matches_goes_formula() {
        use crate::scenario::cir::total_bond_price;
        let cir = [
            GOES_TREASURY[0].as_cir_factor(),
            GOES_TREASURY[1].as_cir_factor(),
            GOES_TREASURY[2].as_cir_factor(),
        ];
        let x = [0.02, 0.005, 0.001];
        for &tau in &[1.0, 5.0, 10.0, 30.0] {
            let p = total_bond_price(&cir, &x, tau);
            let ours_yield = -p.ln() / tau;
            let goes = goes_yield(&GOES_TREASURY, &x, tau);
            assert!(
                (ours_yield - goes).abs() < 1e-10,
                "τ={tau}: ours {ours_yield} vs GOES {goes}"
            );
        }
    }

    /// The Dynamic GFF reproduces the documentation's Figure-4 anchor points:
    /// `m(k) = m(s_min) = m̄`, and the minimum `m(s₀) = m₀ = k/(k−s₀) ≈ 0.1429`.
    #[test]
    fn gff_matches_documented_worked_example() {
        let (k, m_bar, s0, s_min) = (GFF_K, GFF_M_BAR, GFF_S0, GFF_S_MIN);
        assert!((goes_gff(k, k, m_bar, s0, s_min) - m_bar).abs() < 1e-9);
        assert!((goes_gff(s_min, k, m_bar, s0, s_min) - m_bar).abs() < 1e-9);
        let m0 = k / (k - s0);
        assert!((goes_gff(s0, k, m_bar, s0, s_min) - m0).abs() < 1e-9);
        assert!((m0 - 0.142857142857).abs() < 1e-9); // ≈ 14.29% (Figure 4: ~14%)
    }

    #[test]
    fn parse_spot_tenor_maps_units() {
        assert_eq!(
            parse_spot_tenor("US Treasury 1 Month Yield - Spot"),
            Some(1.0 / 12.0)
        );
        assert_eq!(
            parse_spot_tenor("US Treasury 6 Month Yield - Spot"),
            Some(0.5)
        );
        assert_eq!(
            parse_spot_tenor("US Treasury 10 Year Yield - Spot"),
            Some(10.0)
        );
        assert_eq!(parse_spot_tenor("US Treasury 30 Year Yield - Coupon"), None);
        assert_eq!(parse_spot_tenor("Large Cap Price"), None);
    }

    /// Fit the 3 initial states to the embedded 2026-03-31 GOES spot curve and
    /// confirm (a) the pure-CIR shadow fit is Figure-1 quality and (b) the CIR++
    /// shift closes the residual to an exact reconstruction. Skips when the local
    /// GOES output file is absent.
    #[test]
    fn initial_curve_fit_reproduces_2026_03_31() {
        let path = default_sert_path();
        let Some(curve) = read_goes_initial_spot_curve(&path) else {
            eprintln!("goes-verify PR-2: {path:?} absent — skipping");
            return;
        };
        assert!(
            curve.len() >= 30,
            "expected the full spot curve, got {}",
            curve.len()
        );

        // Round-trip: the fit recovers known states from a synthetic CIR curve
        // (confirms the fit/yield machinery is self-consistent).
        let x_true = [0.02_f64, 0.04, 0.03];
        let synth: Vec<(f64, f64)> = curve
            .iter()
            .map(|&(tau, _)| (tau, goes_yield(&GOES_TREASURY, &x_true, tau)))
            .collect();
        let x_rt = fit_initial_states(&synth, &GOES_TREASURY);
        for i in 0..3 {
            assert!((x_rt[i] - x_true[i]).abs() < 1e-9, "round-trip state {i}");
        }

        // Fit the shadow states to the real 2026-03-31 spot curve and measure the
        // pure-CIR shadow-fit residual (the deterministic shift l(s) then closes
        // the remainder exactly, by construction — so the *reconstruction* with
        // the shift reproduces the market curve to machine precision).
        let x = fit_initial_states(&curve, &GOES_TREASURY);
        let mut sse = 0.0;
        let mut max_abs = 0.0_f64;
        for &(tau, y_obs) in &curve {
            let r = y_obs - goes_yield(&GOES_TREASURY, &x, tau);
            sse += r * r;
            max_abs = max_abs.max(r.abs());
        }
        let rms_bps = (sse / curve.len() as f64).sqrt() * 1e4;
        eprintln!(
            "goes-verify PR-2: GOES-parameterised 3-factor CIR fits the 2026-03-31 \
             Treasury spot curve to {rms_bps:.1} bps RMS (max {:.1} bps); fitted X = \
             [{:.5}, {:.5}, {:.5}]; the deterministic shift l(s) closes the remainder exactly.",
            max_abs * 1e4,
            x[0],
            x[1],
            x[2]
        );
        // The shadow fit is close but not exact (that is what the shift is for);
        // a loose sanity bound flags a gross fit/parameter failure.
        assert!(
            rms_bps < 100.0 && max_abs * 1e4 < 200.0,
            "shadow-fit RMS {rms_bps:.1} bps / max {:.1} bps unexpectedly large",
            max_abs * 1e4
        );
    }

    // ── GOES-faithful generation (PR-3b) ─────────────────────────────

    fn flat_market_curve(rate: f64) -> Vec<(f64, f64)> {
        let mut c = vec![(1.0 / 12.0, rate), (0.25, rate), (0.5, rate)];
        c.extend((1..=30).map(|y| (y as f64, rate)));
        c
    }

    fn goes_tenor_months() -> Vec<u32> {
        let mut t = vec![1u32, 3, 6];
        t.extend((1..=30).map(|y| y * 12));
        t
    }

    /// At t=0 the GOES-faithful path reproduces the market curve (the shift makes
    /// the fit exact; rates are above the GFF threshold so no flooring bites).
    #[test]
    fn goes_faithful_t0_reproduces_market() {
        let market = flat_market_curve(0.04);
        let tenors = goes_tenor_months();
        let s = generate_goes_yield_samples(
            &market,
            &GOES_TREASURY,
            GOES_FACTOR_CORR,
            1,    // seed
            1,    // num_scenarios
            12,   // months
            &[0], // checkpoints
            &tenors,
        );
        for (ti, &tm) in tenors.iter().enumerate() {
            let y = s.spots[0][ti][0];
            assert!(
                (y - 0.04).abs() < 1e-9,
                "t=0 tenor {tm}mo: {y} should equal market 0.04"
            );
        }
    }

    #[test]
    fn stationary_means_are_drift_fixed_points() {
        let x = goes_stationary_means(&GOES_TREASURY);
        for (i, f) in GOES_TREASURY.iter().enumerate() {
            // drift at X* must vanish: θ + λ⁰ + (λ¹ − κ)X* = 0.
            let drift = f.theta + f.lambda0 + (f.lambda1 - f.kappa) * x[i];
            assert!(drift.abs() < 1e-12, "factor {i} drift at X* = {drift}");
            assert!(x[i] >= 0.0, "factor {i} X* = {} must be non-negative", x[i]);
        }
    }

    /// The GOES-faithful fix: anchoring the initial state to the real-world
    /// stationary means holds the **median** curve at the market anchor over long
    /// horizons, whereas the curve-fit start drifts up. Both keep t=0 exact.
    #[test]
    fn anchored_fit_removes_long_horizon_median_drift() {
        // A sloped synthetic curve (3% → 5%) so the curve-fit state lands away
        // from the stationary means (which is what drives the drift).
        let mut market = vec![(1.0 / 12.0, 0.030), (0.25, 0.031), (0.5, 0.032)];
        market.extend((1..=30).map(|y| (y as f64, 0.030 + 0.020 * (y as f64 / 30.0))));
        let tenors = [120u32, 360]; // 10y, 30y
        let checkpoints = [0u32, 360]; // t=0 and 30y horizon
        let (n, months, seed) = (3000u32, 360u32, 7u64);

        let fit = generate_goes_yield_samples(
            &market,
            &GOES_TREASURY,
            GOES_FACTOR_CORR,
            seed,
            n,
            months,
            &checkpoints,
            &tenors,
        );
        let anch = generate_goes_yield_samples_anchored(
            &market,
            &GOES_TREASURY,
            GOES_FACTOR_CORR,
            seed,
            n,
            months,
            &checkpoints,
            &tenors,
        );

        // `ti` indexes both `tenors` and the 2-D `dist(horizon, ti)` accessor.
        #[expect(clippy::needless_range_loop)]
        for ti in 0..tenors.len() {
            // t=0 is exact for both (single deterministic point).
            let m0 = market
                .iter()
                .find(|(t, _)| (*t - tenors[ti] as f64 / 12.0).abs() < 1e-9);
            let target = m0.map(|p| p.1).unwrap();
            assert!(
                (anch.dist(0, ti).p50 - target).abs() < 1e-6,
                "anchored t=0 not exact"
            );
            assert!(
                (fit.dist(0, ti).p50 - target).abs() < 1e-6,
                "curve-fit t=0 not exact"
            );

            // 30y-horizon median: anchored stays near the anchor; curve-fit drifts up.
            let anch_drift = anch.dist(1, ti).p50 - target;
            let fit_drift = fit.dist(1, ti).p50 - target;
            assert!(
                anch_drift.abs() < 0.01,
                "anchored 30y drift at tenor {}mo = {:+.4} should be < 100 bps",
                tenors[ti],
                anch_drift
            );
            assert!(
                fit_drift > anch_drift.abs() + 0.005,
                "curve-fit drift {:+.4} should materially exceed anchored {:+.4} at tenor {}mo",
                fit_drift,
                anch_drift,
                tenors[ti]
            );
        }
    }

    #[test]
    fn goes_faithful_deterministic() {
        let market = flat_market_curve(0.04);
        let tenors = goes_tenor_months();
        let cps = [0u32, 60, 360];
        let r#gen = || {
            generate_goes_yield_samples(
                &market,
                &GOES_TREASURY,
                GOES_FACTOR_CORR,
                7,
                50,
                360,
                &cps,
                &tenors,
            )
        };
        let (a, b) = (r#gen(), r#gen());
        for ci in 0..cps.len() {
            for ti in 0..tenors.len() {
                assert_eq!(a.spots[ci][ti], b.spots[ci][ti]);
            }
        }
    }

    /// Generated yields are finite, bounded below by the GFF floor, and develop a
    /// non-degenerate distribution at future horizons.
    #[test]
    fn goes_faithful_rates_sane_and_dispersed() {
        let market = flat_market_curve(0.04);
        let tenors = goes_tenor_months();
        let cps = [0u32, 120, 360];
        let s = generate_goes_yield_samples(
            &market,
            &GOES_TREASURY,
            GOES_FACTOR_CORR,
            11,
            2000,
            360,
            &cps,
            &tenors,
        );
        for spot_cp in &s.spots[..cps.len()] {
            for spot_tenor in &spot_cp[..tenors.len()] {
                for &y in spot_tenor {
                    assert!(y.is_finite() && y > -0.02, "spot {y} out of sane range");
                }
            }
        }
        // t=0 is degenerate (deterministic); a 30y horizon has real spread.
        let d0 = s.dist(0, 0);
        let d_future = s.dist(2, 12); // checkpoint 360mo, ~10y tenor
        assert!((d0.p95 - d0.p5).abs() < 1e-9, "t=0 should be degenerate");
        assert!(
            d_future.p95 - d_future.p5 > 0.005,
            "future horizon should disperse"
        );
    }

    /// Distributional comparison vs the real 2026-03-31 GOES Basic Data Set.
    ///
    /// The GOES-faithful RIPS generator (real-world λ-drift + risk-neutral A/B
    /// pricing + CIR++ shift + Dynamic GFF), initialised from the embedded market
    /// curve, is compared *distributionally* (per tenor × horizon) to a sample of
    /// the GOES output. This is NOT a path match (no Conning GEMS RNG).
    ///
    /// **What this verifies (asserted):** the t=0 distribution reproduces the
    /// actual market curve exactly (the fit + shift + pricing chain end-to-end on
    /// real data), and near-term (≤ 1y horizon) medians agree to within ~60 bps.
    ///
    /// **Known divergence (reported, not asserted):** a systematic upward drift
    /// that grows with horizon and tenor (up to ~300 bps at 30y × 30y). GOES's
    /// long-end median is ~flat; ours climbs because the factors mean-revert (under
    /// the real-world λ-drift) to a level whose long end exceeds the anchored
    /// curve, while the fixed shift can't track it — amplified by the unconstrained
    /// initial-state fit landing `X₃` negative (floored to 0, then drifting up).
    /// Closing it needs a GOES-faithful state fit (non-negativity + mean-anchoring),
    /// out of scope here; the full table is printed for the record.
    ///
    /// Skips when the local files are absent. Reads a sample of the (10.3 GB) Basic
    /// Data Set, stopping after `GOES_BDS_MAX_SCEN` scenarios (default 500).
    #[test]
    fn goes_distribution_vs_basic_data_set() {
        let sert = default_sert_path();
        let bds = default_basic_data_set_path();
        let (Some(market), true) = (read_goes_initial_spot_curve(&sert), bds.is_file()) else {
            eprintln!(
                "goes-verify PR-3b: market curve or Basic Data Set absent \
                 (unzip Basic_Data_Set_20260331.zip) — skipping"
            );
            return;
        };
        let max_scen: u32 = std::env::var("GOES_BDS_MAX_SCEN")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(500);
        let checkpoints = [0u32, 12, 60, 120, 360]; // t0, 1y, 5y, 10y, 30y (months)
        let tenors = goes_tenor_months();

        let ours = generate_goes_yield_samples(
            &market,
            &GOES_TREASURY,
            GOES_FACTOR_CORR,
            20260331,
            2000,
            360,
            &checkpoints,
            &tenors,
        );
        let Some(goes) = read_goes_output_samples(&bds, &checkpoints, max_scen) else {
            eprintln!("goes-verify PR-3b: Basic Data Set unreadable — skipping");
            return;
        };

        // Key tenors to report/compare: 1y (12mo), 10y (120mo), 30y (360mo).
        let key = [12u32, 120, 360];
        let ti_of = |tm: u32| tenors.iter().position(|&t| t == tm).unwrap();
        let goes_ti_of = |tm: u32| goes.tenors.iter().position(|&t| t == tm).unwrap();

        eprintln!(
            "goes-verify PR-3b: yield distribution — RIPS GOES-faithful (2000 scen) vs GOES \
             Basic Data Set (first {max_scen} scen). p50 [p5,p95], %"
        );
        eprintln!(
            "  horizon  tenor      RIPS p50 [p5, p95]        GOES p50 [p5, p95]    Δp50(bps)"
        );
        let mut t0_max = 0.0_f64;
        let mut near_max = 0.0_f64;
        for (ci, &cp) in checkpoints.iter().enumerate() {
            for &tm in &key {
                let o = ours.dist(ci, ti_of(tm));
                let g = goes.dist(ci, goes_ti_of(tm));
                let dp50 = (o.p50 - g.p50).abs() * 1e4;
                if cp == 0 {
                    t0_max = t0_max.max(dp50);
                } else if cp <= 12 {
                    near_max = near_max.max(dp50);
                }
                eprintln!(
                    "  {:>4}mo  {:>3}mo   {:6.2} [{:6.2},{:6.2}]    {:6.2} [{:6.2},{:6.2}]   {:7.1}",
                    cp,
                    tm,
                    o.p50 * 100.0,
                    o.p5 * 100.0,
                    o.p95 * 100.0,
                    g.p50 * 100.0,
                    g.p5 * 100.0,
                    g.p95 * 100.0,
                    dp50
                );
            }
        }
        // Assert only what genuinely holds; the long-horizon drift above is a
        // documented finding, deliberately NOT asserted away (see the doc comment).
        assert!(
            t0_max < 1.0,
            "t=0 distribution must reproduce the market curve (got {t0_max:.1} bps)"
        );
        assert!(
            near_max < 60.0,
            "near-term (≤1y) median agreement expected within ~60 bps (got {near_max:.1})"
        );
    }

    /// Floored rate hits the documented anchors: `rate(s₀) = 0`, `rate(k) = k`
    /// (continuous at the threshold), `rate(s_min) = m̄·s_min + (1−m̄)·k`.
    #[test]
    fn floored_rate_matches_anchors() {
        let (k, m_bar, s0, s_min) = (GFF_K, GFF_M_BAR, GFF_S0, GFF_S_MIN);
        assert!(goes_floored_rate(s0, k, m_bar, s0, s_min).abs() < 1e-9); // rate(s₀)=0
        // At/above threshold: pass-through.
        assert_eq!(goes_floored_rate(k, k, m_bar, s0, s_min), k);
        assert_eq!(goes_floored_rate(0.02, k, m_bar, s0, s_min), 0.02);
        // rate(s_min) = m̄·s_min + (1−m̄)·k.
        let expected = m_bar * s_min + (1.0 - m_bar) * k;
        assert!((goes_floored_rate(s_min, k, m_bar, s0, s_min) - expected).abs() < 1e-12);
        // Flooring lifts a low shadow rate upward (s < floored < k).
        let s = -0.03;
        let floored = goes_floored_rate(s, k, m_bar, s0, s_min);
        assert!(s < floored && floored < k);
    }
}
