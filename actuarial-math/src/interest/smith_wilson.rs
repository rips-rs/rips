//! Smith-Wilson yield-curve extrapolation to an Ultimate Forward Rate (UFR).
//!
//! Spec: `spec/esg-curve-construction/` (roadmap S1). This is the regulatory
//! (Solvency-II / EIOPA-style) long-end extrapolation that the plain
//! [`SpotCurve`](super::curve::SpotCurve) — log-linear interpolation with *flat*
//! extrapolation — cannot produce.
//!
//! Given observed liquid zero-coupon rates up to a **Last Liquid Point (LLP)**,
//! Smith-Wilson fits those points *exactly* and grades the instantaneous forward
//! rate smoothly to a macroeconomically-set UFR over a configured convergence
//! period. The result is sampled into an ordinary [`SpotCurve`] so every existing
//! curve consumer (the spot-rate-discount modes, and downstream specs S2/S3) works
//! unchanged once it holds the curve.
//!
//! # Method (continuous-time form)
//!
//! Let `ufr_c = ln(1 + ufr)` be the continuous UFR intensity. For observed
//! instruments at maturities `u_1..u_N` (years) with zero-coupon prices
//! `p_j = (1 + r_j)^(-u_j)`:
//!
//! ```text
//! P(t)   = e^{-ufr_c·t} + Σ_j ζ_j · W(t, u_j)
//! W(t,u) = e^{-ufr_c·(t+u)} · [ α·min(t,u)
//!                               − 0.5·e^{-α·max(t,u)}·(e^{α·min(t,u)} − e^{-α·min(t,u)}) ]
//! ```
//!
//! The calibration vector `ζ` solves `W·ζ = p − μ` exactly, where `μ_j =
//! e^{-ufr_c·u_j}` and `W` is the symmetric N×N kernel matrix `W(u_i, u_j)`. The
//! spot rate at any tenor is `r(t) = P(t)^(-1/t) − 1` (annual effective).
//!
//! `α` (the convergence-speed parameter) is either configured or derived
//! (EIOPA-style) as the smallest value bringing the forward to within a tolerance
//! of the UFR by `LLP + convergence_period`.
//!
//! # Limitations (ASOP-56 model validation)
//!
//! - **Input sensitivity.** The extrapolated long end depends on the choice of
//!   `ufr`, `LLP`, and convergence period — these are *assumptions*, not market
//!   data, and dominate the curve past the LLP.
//! - **Not a term-structure model.** Smith-Wilson is curve *construction*
//!   (interpolation + extrapolation), not an arbitrage-free dynamic model.
//! - **Not rate-floored.** A negative `ufr` or negative observed rates are
//!   admitted; the resulting discount factors exceed 1 at negative rates, which is
//!   correct (a negative-rate zero-coupon bond trades above par).

use serde::{Deserialize, Serialize};

use super::curve::SpotCurve;
use crate::error::{ActuarialError, ActuarialResult};

/// Configuration for Smith-Wilson extrapolation.
///
/// `ufr` is the annual-effective Ultimate Forward Rate. `alpha = None` derives the
/// convergence-speed parameter to meet the forward-convergence tolerance at
/// `last_liquid_point_months + convergence_period_months` (REQ-006).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SmithWilsonConfig {
    /// Ultimate Forward Rate, annual effective (may be negative; not floored).
    pub ufr: f64,
    /// Last Liquid Point — the longest tenor with reliable market data.
    pub last_liquid_point_months: u32,
    /// Months from the LLP over which the forward grades to the UFR.
    pub convergence_period_months: u32,
    /// Convergence-speed parameter. `None` ⇒ derived by bisection (REQ-006).
    pub alpha: Option<f64>,
}

/// Tolerance (on the continuous forward intensity) for UFR convergence at the
/// convergence point. EIOPA uses 1 basis point.
const FORWARD_CONVERGENCE_TOL: f64 = 1e-4;
/// Bisection bracket for `alpha` derivation.
const ALPHA_MIN: f64 = 0.05;
const ALPHA_MAX: f64 = 1.0;

/// A Smith-Wilson-extrapolated curve: the sampled [`SpotCurve`] plus the resolved
/// `alpha` and the inputs needed for an audit label.
#[derive(Debug, Clone)]
pub struct SmithWilsonCurve {
    curve: SpotCurve,
    resolved_alpha: f64,
    ufr: f64,
    last_liquid_point_months: u32,
}

impl SmithWilsonCurve {
    /// The sampled zero-coupon curve, for discounting and downstream consumers.
    pub fn spot_curve(&self) -> &SpotCurve {
        &self.curve
    }

    /// Consume the wrapper, returning the owned [`SpotCurve`].
    pub fn into_spot_curve(self) -> SpotCurve {
        self.curve
    }

    /// The `alpha` actually used (configured or derived) — for audit.
    pub fn resolved_alpha(&self) -> f64 {
        self.resolved_alpha
    }

    /// Audit label, parallel to `DiscountSpec::mode_label`.
    pub fn mode_label(&self) -> String {
        format!(
            "smith_wilson(ufr={:.4}, llp={}mo, alpha={:.4})",
            self.ufr, self.last_liquid_point_months, self.resolved_alpha
        )
    }
}

/// Fit observed liquid zero rates and extrapolate to the UFR (REQ-002).
///
/// `observed` is `(tenor_months, annual_effective_zero_rate)`; nodes are sorted
/// internally. Returns a [`SmithWilsonCurve`] whose [`SpotCurve`] reproduces each
/// observed zero-coupon price to within solver precision (REQ-003) and whose
/// instantaneous forward converges to `ufr` by the convergence point (REQ-004).
///
/// An empty `observed` yields an empty curve (no time value), mirroring
/// [`SpotCurve`]'s empty-curve behavior.
///
/// # Errors
///
/// Duplicate maturities in `observed` are a config error (previously they were
/// silently deduplicated first-wins, hiding conflicting rates), and a singular
/// Wilson kernel is surfaced as an error instead of a panic. See
/// spec/numerical-hardening/ REQ-202.
pub fn fit_smith_wilson(
    observed: &[(u32, f64)],
    cfg: &SmithWilsonConfig,
) -> ActuarialResult<SmithWilsonCurve> {
    let mut obs = observed.to_vec();
    obs.sort_by_key(|&(t, _)| t);
    if let Some(dup) = obs.array_windows().find(|[a, b]| a.0 == b.0) {
        return Err(ActuarialError::Validation(format!(
            "duplicate maturity {} months in Smith-Wilson observed curve \
             (rates {} and {}); each tenor may appear once",
            dup[0].0, dup[0].1, dup[1].1
        )));
    }

    let ufr_c = crate::common::det_math::ln(1.0 + cfg.ufr);

    if obs.is_empty() {
        return Ok(SmithWilsonCurve {
            curve: SpotCurve::new(vec![]),
            resolved_alpha: cfg.alpha.unwrap_or(ALPHA_MIN),
            ufr: cfg.ufr,
            last_liquid_point_months: cfg.last_liquid_point_months,
        });
    }

    // Observed maturities (years), zero-coupon prices, and the UFR baseline μ.
    let u: Vec<f64> = obs.iter().map(|&(m, _)| m as f64 / 12.0).collect();
    let p: Vec<f64> = obs
        .iter()
        .map(|&(m, r)| crate::common::det_math::pow(1.0 + r, -(m as f64) / 12.0))
        .collect();
    let mu: Vec<f64> = u
        .iter()
        .map(|&uj| crate::common::det_math::exp(-ufr_c * uj))
        .collect();

    // Resolve alpha (configured or derived), then solve ζ once at that alpha.
    let conv_point_years =
        (cfg.last_liquid_point_months + cfg.convergence_period_months) as f64 / 12.0;
    let alpha = match cfg.alpha {
        Some(a) => a,
        None => derive_alpha(
            &u,
            &p,
            &mu,
            ufr_c,
            conv_point_years,
            FORWARD_CONVERGENCE_TOL,
        )?,
    };
    let zeta = solve_zeta(&u, &p, &mu, ufr_c, alpha)?;

    // Sample the fitted price function into a SpotCurve. Observed tenors are
    // included as nodes so REQ-003 (exact price reproduction) holds at those tenors.
    let longest = obs.last().unwrap().0;
    let horizon = (cfg.last_liquid_point_months + cfg.convergence_period_months)
        .max(longest)
        .saturating_add(120);
    let tenors = sample_tenors(&obs, horizon);

    let nodes: Vec<(u32, f64)> = tenors
        .into_iter()
        .map(|m| {
            let t = m as f64 / 12.0;
            let price = sw_price(t, &u, &zeta, ufr_c, alpha);
            (m, crate::common::det_math::pow(price, -1.0 / t) - 1.0)
        })
        .collect();

    Ok(SmithWilsonCurve {
        curve: SpotCurve::new(nodes),
        resolved_alpha: alpha,
        ufr: cfg.ufr,
        last_liquid_point_months: cfg.last_liquid_point_months,
    })
}

/// Wilson kernel `W(t, u)` (continuous-time form), `t`/`u` in years (REQ-005).
fn wilson_kernel(t: f64, u: f64, ufr_c: f64, alpha: f64) -> f64 {
    let (mn, mx) = if t < u { (t, u) } else { (u, t) };
    crate::common::det_math::exp(-ufr_c * (t + u))
        * (alpha * mn
            - 0.5
                * crate::common::det_math::exp(-alpha * mx)
                * (crate::common::det_math::exp(alpha * mn)
                    - crate::common::det_math::exp(-alpha * mn)))
}

/// Solve `W·ζ = p − μ` for the calibration vector `ζ` at a given `alpha`.
///
/// Errors (instead of panicking) if the Wilson kernel matrix is singular — a
/// data condition (degenerate maturities), not a programming error. See
/// spec/numerical-hardening/ REQ-202.
fn solve_zeta(
    u: &[f64],
    p: &[f64],
    mu: &[f64],
    ufr_c: f64,
    alpha: f64,
) -> ActuarialResult<Vec<f64>> {
    let n = u.len();
    let w: Vec<Vec<f64>> = (0..n)
        .map(|i| {
            (0..n)
                .map(|j| wilson_kernel(u[i], u[j], ufr_c, alpha))
                .collect()
        })
        .collect();
    let b: Vec<f64> = (0..n).map(|j| p[j] - mu[j]).collect();
    solve_linear_system(w, b).ok_or_else(|| {
        ActuarialError::Validation(
            "Smith-Wilson kernel matrix is singular; check the observed curve \
             for degenerate (coincident or near-coincident) maturities"
                .to_string(),
        )
    })
}

/// Fitted zero-coupon price `P(t)` at tenor `t` years.
fn sw_price(t: f64, u: &[f64], zeta: &[f64], ufr_c: f64, alpha: f64) -> f64 {
    let base = crate::common::det_math::exp(-ufr_c * t);
    let kernel_sum: f64 = u
        .iter()
        .zip(zeta)
        .map(|(&uj, &zj)| zj * wilson_kernel(t, uj, ufr_c, alpha))
        .sum();
    base + kernel_sum
}

/// Continuous instantaneous forward `f(t) = −P'(t)/P(t)` via central difference.
fn forward_rate(t: f64, u: &[f64], zeta: &[f64], ufr_c: f64, alpha: f64) -> f64 {
    let h = 1e-3; // years
    let p_up = crate::common::det_math::ln(sw_price(t + h, u, zeta, ufr_c, alpha));
    let p_dn = crate::common::det_math::ln(sw_price(t - h, u, zeta, ufr_c, alpha));
    -(p_up - p_dn) / (2.0 * h)
}

/// Derive the smallest `alpha ∈ [ALPHA_MIN, ALPHA_MAX]` whose forward is within
/// `tol` of the UFR at the convergence point (EIOPA convergence rule, REQ-006).
/// The forward→UFR gap decreases as `alpha` grows, so this bisects the threshold;
/// if even `ALPHA_MAX` misses `tol`, it returns `ALPHA_MAX` (documented clamp).
fn derive_alpha(
    u: &[f64],
    p: &[f64],
    mu: &[f64],
    ufr_c: f64,
    conv_point_years: f64,
    tol: f64,
) -> ActuarialResult<f64> {
    let gap = |alpha: f64| -> ActuarialResult<f64> {
        let zeta = solve_zeta(u, p, mu, ufr_c, alpha)?;
        Ok((forward_rate(conv_point_years, u, &zeta, ufr_c, alpha) - ufr_c).abs())
    };
    if gap(ALPHA_MIN)? <= tol {
        return Ok(ALPHA_MIN);
    }
    if gap(ALPHA_MAX)? > tol {
        return Ok(ALPHA_MAX);
    }
    let (mut lo, mut hi) = (ALPHA_MIN, ALPHA_MAX);
    for _ in 0..100 {
        let mid = lo.midpoint(hi);
        if mid == lo || mid == hi || (hi - lo) <= 1e-12 {
            break;
        }
        if gap(mid)? <= tol {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    Ok(hi)
}

/// Tenor grid (months) for sampling: the observed tenors (so exact-fit nodes are
/// present) unioned with `1,3,6` and an annual grid out to `horizon`.
fn sample_tenors(obs: &[(u32, f64)], horizon: u32) -> Vec<u32> {
    let mut set: Vec<u32> = obs.iter().map(|&(m, _)| m).collect();
    set.extend([1, 3, 6]);
    let mut m = 12;
    while m <= horizon {
        set.push(m);
        m += 12;
    }
    set.sort_unstable();
    set.dedup();
    set
}

/// Solve `A·x = b` by Gaussian elimination with partial pivoting (T-001).
/// `a` is row-major N×N; returns `None` if `A` is singular. Dependency-free —
/// the kernel system is small (N = liquid-tenor count, ~10–20).
fn solve_linear_system(mut a: Vec<Vec<f64>>, mut b: Vec<f64>) -> Option<Vec<f64>> {
    let n = b.len();
    for col in 0..n {
        // Partial pivot: largest-magnitude entry in/below the diagonal.
        let mut piv = col;
        for r in (col + 1)..n {
            if a[r][col].abs() > a[piv][col].abs() {
                piv = r;
            }
        }
        if a[piv][col].abs() < 1e-300 {
            return None;
        }
        a.swap(col, piv);
        b.swap(col, piv);
        let diag = a[col][col];
        // Pivot row is fixed while eliminating this column; clone once (N is tiny)
        // so the target row can be borrowed mutably alongside it.
        let pivot_row = a[col].clone();
        let pivot_b = b[col];
        for r in (col + 1)..n {
            let factor = a[r][col] / diag;
            if factor != 0.0 {
                for (c, &pv) in pivot_row.iter().enumerate().skip(col) {
                    a[r][c] -= factor * pv;
                }
                b[r] -= factor * pivot_b;
            }
        }
    }
    // Back-substitution.
    let mut x = vec![0.0; n];
    for i in (0..n).rev() {
        let mut s = b[i];
        for c in (i + 1)..n {
            s -= a[i][c] * x[c];
        }
        x[i] = s / a[i][i];
    }
    Some(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A representative liquid curve: upward-sloping zeros out to 20y (the LLP).
    fn observed() -> Vec<(u32, f64)> {
        vec![
            (12, 0.020),
            (24, 0.024),
            (36, 0.027),
            (60, 0.030),
            (84, 0.032),
            (120, 0.034),
            (180, 0.035),
            (240, 0.036),
        ]
    }

    fn cfg(alpha: Option<f64>) -> SmithWilsonConfig {
        SmithWilsonConfig {
            ufr: 0.036,
            last_liquid_point_months: 240,
            convergence_period_months: 480, // converge by 60y
            alpha,
        }
    }

    /// REQ-202 (spec/numerical-hardening): duplicate maturities are a config
    /// error (not a silent first-wins dedup, not a panic).
    #[test]
    fn duplicate_maturities_error_without_panic() {
        let mut obs = observed();
        obs.push((60, 0.031)); // 60 months already present with rate 0.030
        let err = fit_smith_wilson(&obs, &cfg(Some(0.1))).expect_err("duplicate must error");
        let msg = err.to_string();
        assert!(msg.contains("duplicate maturity 60"), "message: {msg}");
    }

    // ---- T-001: linear solver ----

    #[test]
    fn solver_recovers_known_solution() {
        // A·x = b with known x = [1, -2, 3].
        let a = vec![
            vec![2.0, 1.0, -1.0],
            vec![-3.0, -1.0, 2.0],
            vec![-2.0, 1.0, 2.0],
        ];
        let x_true = [1.0, -2.0, 3.0];
        let b: Vec<f64> = (0..3)
            .map(|i| (0..3).map(|j| a[i][j] * x_true[j]).sum())
            .collect();
        let x = solve_linear_system(a, b).unwrap();
        for (xi, ti) in x.iter().zip(x_true) {
            assert!((xi - ti).abs() < 1e-10, "got {xi}, want {ti}");
        }
    }

    #[test]
    fn solver_detects_singular() {
        let a = vec![vec![1.0, 2.0], vec![2.0, 4.0]]; // rank 1
        assert!(solve_linear_system(a, vec![1.0, 2.0]).is_none());
    }

    // ---- T-002: kernel ----

    #[test]
    fn kernel_is_symmetric() {
        let (ufr_c, alpha) = (0.036_f64.ln_1p(), 0.1);
        for &(ti, tj) in &[(1.0, 5.0), (2.0, 20.0), (0.5, 30.0)] {
            let wij = wilson_kernel(ti, tj, ufr_c, alpha);
            let wji = wilson_kernel(tj, ti, ufr_c, alpha);
            assert!((wij - wji).abs() < 1e-15, "W({ti},{tj}) != W({tj},{ti})");
        }
    }

    // ---- T-003: exact reproduction at observed tenors (REQ-003) ----

    #[test]
    fn reproduces_observed_zcb_prices_to_1e8() {
        let obs = observed();
        let sw = fit_smith_wilson(&obs, &cfg(Some(0.1))).expect("fit");
        let curve = sw.spot_curve();
        for &(m, r) in &obs {
            let want = (1.0 + r).powf(-(m as f64) / 12.0); // observed ZCB price
            let got = curve.discount_factor(m);
            assert!(
                (got - want).abs() < 1e-8,
                "tenor {m}mo: DF {got} vs observed {want}"
            );
        }
    }

    // ---- T-004: forward → UFR convergence + alpha derivation (REQ-004/006) ----

    #[test]
    fn forward_converges_to_ufr_at_convergence_point() {
        let obs = observed();
        let c = cfg(None); // derive alpha
        let sw = fit_smith_wilson(&obs, &c).expect("fit");

        // Recompute the forward at the convergence point and assert within tol.
        let ufr_c = crate::common::det_math::ln(1.0 + c.ufr);
        let u: Vec<f64> = obs.iter().map(|&(m, _)| m as f64 / 12.0).collect();
        let p: Vec<f64> = obs
            .iter()
            .map(|&(m, r)| crate::common::det_math::pow(1.0 + r, -(m as f64) / 12.0))
            .collect();
        let mu: Vec<f64> = u
            .iter()
            .map(|&uj| crate::common::det_math::exp(-ufr_c * uj))
            .collect();
        let alpha = sw.resolved_alpha();
        let zeta = solve_zeta(&u, &p, &mu, ufr_c, alpha).expect("zeta");
        let conv = (c.last_liquid_point_months + c.convergence_period_months) as f64 / 12.0;
        let fwd = forward_rate(conv, &u, &zeta, ufr_c, alpha);
        assert!(
            (fwd - ufr_c).abs() < FORWARD_CONVERGENCE_TOL,
            "forward {fwd} not within tol of ufr_c {ufr_c} (alpha={alpha})"
        );
    }

    #[test]
    fn derived_alpha_is_smallest_meeting_tolerance() {
        // The EIOPA rule: smallest alpha meeting the tolerance. A meaningfully
        // smaller alpha should MISS the tolerance (otherwise the derivation isn't
        // minimal). Skip if the derived alpha is already at the bracket floor.
        let obs = observed();
        let sw = fit_smith_wilson(&obs, &cfg(None)).expect("fit");
        let alpha = sw.resolved_alpha();
        assert!((ALPHA_MIN..=ALPHA_MAX).contains(&alpha));

        if alpha > ALPHA_MIN + 0.02 {
            let ufr_c = crate::common::det_math::ln(1.0 + 0.036_f64);
            let u: Vec<f64> = obs.iter().map(|&(m, _)| m as f64 / 12.0).collect();
            let p: Vec<f64> = obs
                .iter()
                .map(|&(m, r)| crate::common::det_math::pow(1.0 + r, -(m as f64) / 12.0))
                .collect();
            let mu: Vec<f64> = u
                .iter()
                .map(|&uj| crate::common::det_math::exp(-ufr_c * uj))
                .collect();
            let conv = (240 + 480) as f64 / 12.0;
            let smaller = alpha - 0.02;
            let zeta = solve_zeta(&u, &p, &mu, ufr_c, smaller).expect("zeta");
            let gap = (forward_rate(conv, &u, &zeta, ufr_c, smaller) - ufr_c).abs();
            assert!(
                gap > FORWARD_CONVERGENCE_TOL,
                "alpha {smaller} (below derived {alpha}) unexpectedly met tol (gap {gap})"
            );
        }
    }

    #[test]
    fn configured_alpha_is_used_verbatim() {
        let sw = fit_smith_wilson(&observed(), &cfg(Some(0.137))).expect("fit");
        assert_eq!(sw.resolved_alpha(), 0.137);
    }

    // ---- T-005: mode label, determinism, negative rates (REQ-007) ----

    #[test]
    fn mode_label_format() {
        let sw = fit_smith_wilson(&observed(), &cfg(Some(0.1))).expect("fit");
        assert_eq!(
            sw.mode_label(),
            "smith_wilson(ufr=0.0360, llp=240mo, alpha=0.1000)"
        );
    }

    #[test]
    fn fit_is_deterministic() {
        let a = fit_smith_wilson(&observed(), &cfg(None)).expect("fit");
        let b = fit_smith_wilson(&observed(), &cfg(None)).expect("fit");
        assert_eq!(a.resolved_alpha(), b.resolved_alpha());
        assert_eq!(a.spot_curve().nodes(), b.spot_curve().nodes());
    }

    #[test]
    fn negative_ufr_and_rates_produce_discount_factor_above_one() {
        // Negative UFR and negative observed rates — not floored (REQ-007).
        let obs = vec![(12, -0.005), (60, -0.003), (120, -0.001), (240, 0.001)];
        let c = SmithWilsonConfig {
            ufr: -0.002,
            last_liquid_point_months: 240,
            convergence_period_months: 480,
            alpha: Some(0.1),
        };
        let sw = fit_smith_wilson(&obs, &c).expect("fit");
        let curve = sw.spot_curve();
        // A negative-rate zero-coupon bond trades above par: DF > 1.
        assert!(
            curve.discount_factor(60) > 1.0,
            "DF(60) = {} should exceed 1 at negative rates",
            curve.discount_factor(60)
        );
        // Exact reproduction still holds at observed tenors.
        for &(m, r) in &obs {
            let want = (1.0 + r).powf(-(m as f64) / 12.0);
            assert!((curve.discount_factor(m) - want).abs() < 1e-8, "tenor {m}");
        }
    }
}
