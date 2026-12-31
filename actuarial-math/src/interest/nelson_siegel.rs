//! Nelson-Siegel and Nelson-Siegel-Svensson parametric yield-curve fitting.
//!
//! Spec: `spec/esg-curve-construction/` (roadmap S1, PR-2). Where Smith-Wilson
//! ([`super::smith_wilson`]) *extrapolates* to a regulatory UFR, NS/NSS *fit* a
//! smooth low-parameter term structure to discrete (possibly noisy) market quotes
//! — reducing the curve to level / slope / curvature factors. Useful for smoothing
//! inputs and as the long-end target for the CIR generator (S2) and prescribed
//! ultimate curves (S3).
//!
//! # Model
//!
//! Nelson-Siegel spot rate at maturity `m` (years), decay `λ`:
//!
//! ```text
//! r(m) = β0 + β1·g1(m) + β2·(g1(m) − e^{−m/λ}),   g1(m) = (1 − e^{−m/λ})/(m/λ)
//! ```
//!
//! `β0` is the level (long-rate asymptote), `β1` the slope (short-minus-long), and
//! `β2` the curvature (medium-term hump). Svensson (NSS) adds a second curvature
//! term `+ β3·(g2(m) − e^{−m/λ2})`, `g2(m) = (1 − e^{−m/λ2})/(m/λ2)`, capturing a
//! second hump.
//!
//! # Calibration
//!
//! [`NelsonSiegel::fit`] / [`NelsonSiegelSvensson::fit`] minimize the sum of
//! squared spot-rate residuals by a small, dependency-free, **deterministic**
//! Nelder-Mead simplex search (no RNG; fixed initial simplex). `λ` is held positive
//! via the reparametrization `λ = e^x` (the optimizer works in `x`), avoiding the
//! known `λ`-collinearity blow-ups. NSS seeds its 6-parameter search from an NS fit.
//!
//! # Limitations (ASOP-56 model validation)
//!
//! - **Not arbitrage-free.** NS/NSS are parametric *fits*, not no-arbitrage term-
//!   structure models; a fitted curve can imply small static-arbitrage violations.
//! - **Non-convex objective.** The fit (especially NSS) has local optima. Results
//!   are **deterministic** given the same inputs and initial simplex (NFR-002), but
//!   callers wanting robustness should prefer NS, or seed NSS from an NS fit (the
//!   default here).

use super::curve::SpotCurve;

/// Nelson-Siegel parameters (level / slope / curvature + decay `λ` in years).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NelsonSiegel {
    pub beta0: f64,
    pub beta1: f64,
    pub beta2: f64,
    pub lambda: f64,
}

/// Nelson-Siegel-Svensson parameters (NS + a second curvature `β3` with its own
/// decay `λ2`). `lambda1` is the NS decay; `lambda2` the second-hump decay.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NelsonSiegelSvensson {
    pub beta0: f64,
    pub beta1: f64,
    pub beta2: f64,
    pub beta3: f64,
    pub lambda1: f64,
    pub lambda2: f64,
}

/// Calibration controls for the Nelder-Mead fitter.
#[derive(Debug, Clone, Copy)]
pub struct FitOpts {
    pub max_iters: usize,
    /// Convergence tolerance on the spread of objective values across the simplex.
    pub tol: f64,
}

impl Default for FitOpts {
    fn default() -> Self {
        Self {
            max_iters: 5000,
            tol: 1e-14,
        }
    }
}

/// The two NS loadings at maturity `m_years` for decay `lambda`:
/// `(g1, g1 − e^{−m/λ})`. At `m = 0` the limit is `(1, 0)`.
pub(crate) fn ns_loadings(m_years: f64, lambda: f64) -> (f64, f64) {
    if m_years <= 0.0 {
        return (1.0, 0.0);
    }
    let x = m_years / lambda;
    let e = crate::common::det_math::exp(-x);
    let g1 = (1.0 - e) / x;
    (g1, g1 - e)
}

impl NelsonSiegel {
    /// Spot rate (annual effective) at `tenor_months` (REQ-010).
    pub fn spot_rate(&self, tenor_months: u32) -> f64 {
        let m = tenor_months as f64 / 12.0;
        if m <= 0.0 {
            return self.beta0 + self.beta1;
        }
        let (g1, l2) = ns_loadings(m, self.lambda);
        self.beta0 + self.beta1 * g1 + self.beta2 * l2
    }

    /// Calibrate to observed `(tenor_months, annual_zero_rate)` by deterministic
    /// Nelder-Mead, minimizing squared spot-rate residuals (REQ-012). `λ = e^x`
    /// keeps the decay positive.
    pub fn fit(observed: &[(u32, f64)], opts: FitOpts) -> Self {
        let (short, long) = short_long_rates(observed);
        // Params: [β0, β1, β2, x] with λ = e^x; initial λ ≈ 2y.
        let x0 = [long, short - long, 0.0, crate::common::det_math::ln(2.0)];
        let step = [0.01, 0.01, 0.01, 0.5];
        let obj = |p: &[f64]| -> f64 {
            let m = NelsonSiegel {
                beta0: p[0],
                beta1: p[1],
                beta2: p[2],
                lambda: crate::common::det_math::exp(p[3]),
            };
            sse(|t| m.spot_rate(t), observed)
        };
        let b = nelder_mead(obj, &x0, &step, &opts);
        NelsonSiegel {
            beta0: b[0],
            beta1: b[1],
            beta2: b[2],
            lambda: crate::common::det_math::exp(b[3]),
        }
    }

    /// Sample the fitted function at `tenors` (months) into a [`SpotCurve`]
    /// (REQ-013). Zero tenors are skipped (no time value).
    pub fn to_spot_curve(&self, tenors: &[u32]) -> SpotCurve {
        SpotCurve::new(
            tenors
                .iter()
                .filter(|&&t| t > 0)
                .map(|&t| (t, self.spot_rate(t)))
                .collect(),
        )
    }

    /// Audit label (REQ-022).
    pub fn mode_label(&self) -> String {
        format!("nelson_siegel(lambda={:.4})", self.lambda)
    }
}

impl NelsonSiegelSvensson {
    /// Spot rate (annual effective) at `tenor_months` (REQ-011).
    pub fn spot_rate(&self, tenor_months: u32) -> f64 {
        let m = tenor_months as f64 / 12.0;
        if m <= 0.0 {
            return self.beta0 + self.beta1;
        }
        let (g1, l2) = ns_loadings(m, self.lambda1);
        let (_g2, l3) = ns_loadings(m, self.lambda2);
        self.beta0 + self.beta1 * g1 + self.beta2 * l2 + self.beta3 * l3
    }

    /// Calibrate by deterministic Nelder-Mead, **seeding from an NS fit** to
    /// tame the heightened non-convexity of the 6-parameter NSS surface
    /// (REQ-012/014). `λ1 = e^{x1}`, `λ2 = e^{x2}`.
    pub fn fit(observed: &[(u32, f64)], opts: FitOpts) -> Self {
        let ns = NelsonSiegel::fit(observed, opts);
        // Seed: NS params, β3 = 0, second decay ≈ 0.5y (distinct from λ1).
        let x0 = [
            ns.beta0,
            ns.beta1,
            ns.beta2,
            0.0,
            crate::common::det_math::ln(ns.lambda),
            crate::common::det_math::ln(0.5),
        ];
        let step = [0.01, 0.01, 0.01, 0.01, 0.3, 0.3];
        let obj = |p: &[f64]| -> f64 {
            let m = NelsonSiegelSvensson {
                beta0: p[0],
                beta1: p[1],
                beta2: p[2],
                beta3: p[3],
                lambda1: crate::common::det_math::exp(p[4]),
                lambda2: crate::common::det_math::exp(p[5]),
            };
            sse(|t| m.spot_rate(t), observed)
        };
        let b = nelder_mead(obj, &x0, &step, &opts);
        NelsonSiegelSvensson {
            beta0: b[0],
            beta1: b[1],
            beta2: b[2],
            beta3: b[3],
            lambda1: crate::common::det_math::exp(b[4]),
            lambda2: crate::common::det_math::exp(b[5]),
        }
    }

    /// Sample the fitted function at `tenors` (months) into a [`SpotCurve`]
    /// (REQ-013). Zero tenors are skipped.
    pub fn to_spot_curve(&self, tenors: &[u32]) -> SpotCurve {
        SpotCurve::new(
            tenors
                .iter()
                .filter(|&&t| t > 0)
                .map(|&t| (t, self.spot_rate(t)))
                .collect(),
        )
    }

    /// Audit label (REQ-022).
    pub fn mode_label(&self) -> String {
        format!(
            "nelson_siegel_svensson(lambda1={:.4}, lambda2={:.4})",
            self.lambda1, self.lambda2
        )
    }
}

// ---- calibration helpers ----

/// Shortest- and longest-tenor observed rates (for the NS initial guess).
fn short_long_rates(observed: &[(u32, f64)]) -> (f64, f64) {
    let short = observed
        .iter()
        .min_by_key(|&&(t, _)| t)
        .map(|&(_, r)| r)
        .unwrap_or(0.03);
    let long = observed
        .iter()
        .max_by_key(|&&(t, _)| t)
        .map(|&(_, r)| r)
        .unwrap_or(0.03);
    (short, long)
}

/// Sum of squared spot-rate residuals of `model` against `observed`.
fn sse<F: Fn(u32) -> f64>(model: F, observed: &[(u32, f64)]) -> f64 {
    observed
        .iter()
        .map(|&(t, r)| {
            let d = model(t) - r;
            d * d
        })
        .sum()
}

/// Dependency-free deterministic Nelder-Mead simplex minimizer (T-011).
///
/// Builds an `n+1`-vertex simplex from `x0` perturbed by `step` along each axis;
/// uses the standard reflection/expansion/contraction/shrink coefficients. Pure
/// and RNG-free, so the result is reproducible for the same inputs (NFR-002).
/// Non-finite objective values are treated as `+∞` so the search never chases a
/// blown-up vertex.
fn nelder_mead<F: Fn(&[f64]) -> f64>(f: F, x0: &[f64], step: &[f64], opts: &FitOpts) -> Vec<f64> {
    let safe = |x: &[f64]| -> f64 {
        let v = f(x);
        if v.is_finite() { v } else { f64::MAX }
    };
    let n = x0.len();
    let (alpha, gamma, rho, sigma) = (1.0, 2.0, 0.5, 0.5);

    let mut simplex: Vec<(f64, Vec<f64>)> = Vec::with_capacity(n + 1);
    let v0 = x0.to_vec();
    simplex.push((safe(&v0), v0));
    for i in 0..n {
        let mut v = x0.to_vec();
        v[i] += step[i];
        let fv = safe(&v);
        simplex.push((fv, v));
    }

    let mut centroid = vec![0.0; n];
    let mut xr = vec![0.0; n];
    let mut xe = vec![0.0; n];
    let mut xc = vec![0.0; n];

    for _ in 0..opts.max_iters {
        // Order vertices best→worst in-place (zero vertex clones).
        simplex.sort_by(|a, b| a.0.total_cmp(&b.0));

        if (simplex[n].0 - simplex[0].0).abs() <= opts.tol {
            break;
        }

        // Centroid of all but the worst vertex.
        centroid.fill(0.0);
        for (_, v) in &simplex[..n] {
            for (c, &vj) in centroid.iter_mut().zip(v.iter()) {
                *c += vj;
            }
        }
        for cj in &mut centroid {
            *cj /= n as f64;
        }

        // Reflection.
        for j in 0..n {
            xr[j] = centroid[j] + alpha * (centroid[j] - simplex[n].1[j]);
        }
        let fr = safe(&xr);

        if fr < simplex[0].0 {
            // Expansion.
            for j in 0..n {
                xe[j] = centroid[j] + gamma * (xr[j] - centroid[j]);
            }
            let fe = safe(&xe);
            if fe < fr {
                simplex[n].1.copy_from_slice(&xe);
                simplex[n].0 = fe;
            } else {
                simplex[n].1.copy_from_slice(&xr);
                simplex[n].0 = fr;
            }
        } else if fr < simplex[n - 1].0 {
            simplex[n].1.copy_from_slice(&xr);
            simplex[n].0 = fr;
        } else {
            // Contraction toward the centroid.
            for j in 0..n {
                xc[j] = centroid[j] + rho * (simplex[n].1[j] - centroid[j]);
            }
            let fc = safe(&xc);
            if fc < simplex[n].0 {
                simplex[n].1.copy_from_slice(&xc);
                simplex[n].0 = fc;
            } else {
                // Shrink all vertices toward the best vertex (row 0).
                for i in 1..=n {
                    let [best_v, row] = simplex
                        .get_disjoint_mut([0, i])
                        .expect("indices 0 and i>=1 are disjoint and in bounds");
                    for (j, &bj) in best_v.1.iter().enumerate() {
                        row.1[j] = bj + sigma * (row.1[j] - bj);
                    }
                    row.0 = safe(&row.1);
                }
            }
        }
    }

    // Best vertex.
    let mut best = 0;
    for i in 1..=n {
        if simplex[i].0 < simplex[best].0 {
            best = i;
        }
    }
    simplex[best].1.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- T-010: evaluation ----

    #[test]
    fn ns_spot_rate_matches_closed_form() {
        let ns = NelsonSiegel {
            beta0: 0.04,
            beta1: -0.02,
            beta2: 0.01,
            lambda: 2.0,
        };
        // At m = 0: r = β0 + β1.
        assert!((ns.spot_rate(0) - 0.02).abs() < 1e-12);
        // At m = 24mo (2y): hand-compute g1, loadings.
        let m = 2.0_f64;
        let x = m / 2.0;
        let e = crate::common::det_math::exp(-x);
        let g1 = (1.0 - e) / x;
        let want = 0.04 - 0.02 * g1 + 0.01 * (g1 - e);
        assert!(
            (ns.spot_rate(24) - want).abs() < 1e-12,
            "got {}",
            ns.spot_rate(24)
        );
        // Long-end asymptote → β0.
        assert!((ns.spot_rate(1200) - 0.04).abs() < 2e-3);
    }

    #[test]
    fn nss_reduces_to_ns_when_beta3_zero() {
        let ns = NelsonSiegel {
            beta0: 0.04,
            beta1: -0.02,
            beta2: 0.01,
            lambda: 2.0,
        };
        let nss = NelsonSiegelSvensson {
            beta0: 0.04,
            beta1: -0.02,
            beta2: 0.01,
            beta3: 0.0,
            lambda1: 2.0,
            lambda2: 0.5,
        };
        for t in [3_u32, 12, 60, 120, 360] {
            assert!(
                (ns.spot_rate(t) - nss.spot_rate(t)).abs() < 1e-12,
                "tenor {t}"
            );
        }
    }

    // ---- T-011: Nelder-Mead ----

    #[test]
    fn nelder_mead_minimizes_convex_quadratic() {
        // f(x,y) = (x-3)^2 + (y-5)^2, minimum at (3,5).
        let f = |p: &[f64]| (p[0] - 3.0).powi(2) + (p[1] - 5.0).powi(2);
        let min = nelder_mead(f, &[0.0, 0.0], &[1.0, 1.0], &FitOpts::default());
        assert!((min[0] - 3.0).abs() < 1e-6, "x = {}", min[0]);
        assert!((min[1] - 5.0).abs() < 1e-6, "y = {}", min[1]);
    }

    // ---- T-012: fit / recover / determinism ----

    /// Sample a known model at a standard tenor set (noise-free).
    fn sample(model: impl Fn(u32) -> f64) -> Vec<(u32, f64)> {
        [3_u32, 6, 12, 24, 36, 60, 84, 120, 240, 360]
            .iter()
            .map(|&t| (t, model(t)))
            .collect()
    }

    #[test]
    fn ns_generate_then_fit_recovers_curve() {
        let truth = NelsonSiegel {
            beta0: 0.045,
            beta1: -0.02,
            beta2: 0.018,
            lambda: 1.8,
        };
        let obs = sample(|t| truth.spot_rate(t));
        let fit = NelsonSiegel::fit(&obs, FitOpts::default());
        // Functional recovery: fitted curve matches truth across tenors.
        for t in [1_u32, 18, 48, 150, 480] {
            assert!(
                (fit.spot_rate(t) - truth.spot_rate(t)).abs() < 1e-4,
                "tenor {t}: fit {} vs truth {}",
                fit.spot_rate(t),
                truth.spot_rate(t)
            );
        }
    }

    #[test]
    fn ns_fit_is_deterministic() {
        let obs = sample(|t| {
            let truth = NelsonSiegel {
                beta0: 0.045,
                beta1: -0.02,
                beta2: 0.018,
                lambda: 1.8,
            };
            truth.spot_rate(t)
        });
        let a = NelsonSiegel::fit(&obs, FitOpts::default());
        let b = NelsonSiegel::fit(&obs, FitOpts::default());
        assert_eq!(a, b);
    }

    #[test]
    fn ns_fit_low_residual_on_noisy_curve() {
        let truth = NelsonSiegel {
            beta0: 0.04,
            beta1: -0.015,
            beta2: 0.02,
            lambda: 2.5,
        };
        // Deterministic small perturbation (no RNG): alternating ±2bp.
        let obs: Vec<(u32, f64)> = sample(|t| truth.spot_rate(t))
            .into_iter()
            .enumerate()
            .map(|(i, (t, r))| (t, r + if i % 2 == 0 { 0.0002 } else { -0.0002 }))
            .collect();
        let fit = NelsonSiegel::fit(&obs, FitOpts::default());
        let resid = sse(|t| fit.spot_rate(t), &obs);
        // 10 points, ~2bp noise → SSE on the order of 10·(2e-4)^2 = 4e-7.
        assert!(resid < 1e-6, "residual {resid} too high");
    }

    // ---- T-013: NSS seeding + labels ----

    #[test]
    fn nss_fits_multi_hump_at_least_as_well_as_ns() {
        // A two-hump curve NS cannot capture but NSS can.
        let truth = NelsonSiegelSvensson {
            beta0: 0.045,
            beta1: -0.025,
            beta2: 0.03,
            beta3: -0.02,
            lambda1: 3.0,
            lambda2: 0.4,
        };
        let obs = sample(|t| truth.spot_rate(t));
        let ns = NelsonSiegel::fit(&obs, FitOpts::default());
        let nss = NelsonSiegelSvensson::fit(&obs, FitOpts::default());
        let ns_resid = sse(|t| ns.spot_rate(t), &obs);
        let nss_resid = sse(|t| nss.spot_rate(t), &obs);
        // NSS ⊇ NS, seeded from the NS fit → must fit at least as well.
        assert!(
            nss_resid <= ns_resid + 1e-12,
            "NSS residual {nss_resid} should not exceed NS residual {ns_resid}"
        );
        // And it should fit the two-hump truth tightly.
        assert!(
            nss_resid < 1e-6,
            "NSS residual {nss_resid} too high on multi-hump"
        );
    }

    #[test]
    fn to_spot_curve_samples_fitted_function() {
        let ns = NelsonSiegel {
            beta0: 0.04,
            beta1: -0.02,
            beta2: 0.01,
            lambda: 2.0,
        };
        let curve = ns.to_spot_curve(&[0, 12, 60, 120]);
        // Zero tenor skipped; others match spot_rate.
        assert_eq!(curve.nodes().len(), 3);
        for &(t, r) in curve.nodes() {
            assert!((r - ns.spot_rate(t)).abs() < 1e-12, "tenor {t}");
        }
    }

    #[test]
    fn mode_labels() {
        let ns = NelsonSiegel {
            beta0: 0.04,
            beta1: -0.02,
            beta2: 0.01,
            lambda: 1.8,
        };
        assert_eq!(ns.mode_label(), "nelson_siegel(lambda=1.8000)");
        let nss = NelsonSiegelSvensson {
            beta0: 0.04,
            beta1: -0.02,
            beta2: 0.01,
            beta3: 0.0,
            lambda1: 1.8,
            lambda2: 0.5,
        };
        assert_eq!(
            nss.mode_label(),
            "nelson_siegel_svensson(lambda1=1.8000, lambda2=0.5000)"
        );
    }
}
