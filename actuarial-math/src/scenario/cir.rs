//! 3-factor Cox-Ingersoll-Ross interest rate model.
//!
//! Each factor follows: dr = κ(θ - r)dt + σ√r dW
//!
//! The 3 factors represent level, slope, and curvature of the yield curve.
//! Analytic zero-coupon bond prices enable yield curve construction at
//! each timestep without numerical PDE solving.

use super::config::CirFactorParams;

/// A single CIR factor with its parameters.
#[derive(Debug, Clone)]
pub struct CirFactor {
    pub kappa: f64,
    pub theta: f64,
    pub sigma: f64,
}

impl From<&CirFactorParams> for CirFactor {
    fn from(p: &CirFactorParams) -> Self {
        Self {
            kappa: p.kappa,
            theta: p.theta,
            sigma: p.sigma,
        }
    }
}

impl CirFactor {
    /// Full truncation Euler step for one monthly timestep (non-negative CIR).
    ///
    /// `r` is the current factor value, `dt` is the timestep (1/12 for monthly),
    /// `z` is a standard normal draw (already correlated via Cholesky).
    pub fn step(&self, r: f64, dt: f64, z: f64) -> f64 {
        self.step_floored(r, dt, z, 0.0)
    }

    /// Euler step with a configurable lower floor (esg-cir-goes S2).
    ///
    /// Generalizes the full-truncation step: the factor is reflected at `floor`
    /// rather than `0.0`, and the diffusion uses the reflected excess
    /// `(r − floor)^+`. A negative `floor` admits negative factor values
    /// (negative rates). `step_floored(r, dt, z, 0.0)` is bit-for-bit identical
    /// to the standard non-negative [`step`](Self::step) (REQ-002/005).
    pub fn step_floored(&self, r: f64, dt: f64, z: f64, floor: f64) -> f64 {
        let excess = (r - floor).max(0.0);
        let drift = self.kappa * (self.theta - (floor + excess)) * dt;
        let diffusion = self.sigma * (excess * dt).sqrt() * z;
        (r + drift + diffusion).max(floor)
    }

    /// Analytic CIR zero-coupon bond price P(τ) = A(τ) · exp(-B(τ) · r).
    ///
    /// `r` is the current factor value, `tau` is time to maturity in years.
    pub fn bond_price(&self, r: f64, tau: f64) -> f64 {
        if tau <= 0.0 {
            return 1.0;
        }
        if self.sigma.abs() < 1e-15 {
            // Pure deterministic mean reversion — discount at theta
            return crate::common::det_math::exp(-self.theta * tau);
        }

        let kappa = self.kappa;
        let theta = self.theta;
        let sigma = self.sigma;
        let sigma_sq = sigma * sigma;

        let gamma = (kappa * kappa + 2.0 * sigma_sq).sqrt();
        let exp_gamma_tau = crate::common::det_math::exp(gamma * tau);

        let denom = (gamma + kappa) * (exp_gamma_tau - 1.0) + 2.0 * gamma;

        let b = 2.0 * (exp_gamma_tau - 1.0) / denom;

        let exponent = 2.0 * kappa * theta / sigma_sq;
        let numerator = 2.0 * gamma * crate::common::det_math::exp((kappa + gamma) * tau / 2.0);
        let a = crate::common::det_math::pow(numerator / denom, exponent);

        a * crate::common::det_math::exp(-b * r)
    }

    /// Continuously compounded zero rate for this factor at tenor τ (years).
    pub fn zero_rate(&self, r: f64, tau: f64) -> f64 {
        if tau <= 0.0 {
            return r;
        }
        let p = self.bond_price(r, tau);
        if p <= 0.0 {
            return r; // fallback
        }
        -crate::common::det_math::ln(p) / tau
    }
}

/// Precomputed tenor-specific affine constants for one CIR factor.
///
/// Mirrors [`CirFactor::bond_price`] with the exact same IEEE-754 operations so
/// static factors evaluate `a * (-b * r).exp()` and the dynamic MRP target
/// factor evaluates `base.powf((two_k * theta_q) / sigma_sq) * (-b * r).exp()`
/// with 0-ULP drift (preserving the `sigma.abs() < 1e-15` deterministic branch).
#[derive(Debug, Clone, Copy)]
pub enum PrecomputedFactorBond {
    /// `tau <= 0.0` -> `1.0`.
    ZeroTenor,
    /// `sigma.abs() < 1e-15` with static `theta` -> `(-theta * tau).exp()`.
    DeterministicStatic { price: f64 },
    /// `sigma.abs() < 1e-15` with dynamic `theta` (MRP target factor) -> `(-theta_q * tau).exp()`.
    DeterministicDynamic { tau: f64 },
    /// `sigma.abs() >= 1e-15` with static `theta` -> `a * (-b * r).exp()`.
    AffineStatic { a: f64, b: f64 },
    /// `sigma.abs() >= 1e-15` with dynamic `theta` (MRP target factor) ->
    /// `base.powf((two_k * theta_q) / sigma_sq) * (-b * r).exp()`.
    AffineDynamic {
        base: f64,
        b: f64,
        two_k: f64,
        sigma_sq: f64,
    },
}

impl PrecomputedFactorBond {
    /// Build precomputed constants for `factor` at `tau` years.
    pub fn new(factor: &CirFactor, tau: f64, is_dynamic_theta: bool) -> Self {
        if tau <= 0.0 {
            return Self::ZeroTenor;
        }
        if factor.sigma.abs() < 1e-15 {
            return if is_dynamic_theta {
                Self::DeterministicDynamic { tau }
            } else {
                Self::DeterministicStatic {
                    price: crate::common::det_math::exp(-factor.theta * tau),
                }
            };
        }

        let kappa = factor.kappa;
        let theta = factor.theta;
        let sigma = factor.sigma;
        let sigma_sq = sigma * sigma;

        let gamma = (kappa * kappa + 2.0 * sigma_sq).sqrt();
        let exp_gamma_tau = crate::common::det_math::exp(gamma * tau);
        let denom = (gamma + kappa) * (exp_gamma_tau - 1.0) + 2.0 * gamma;
        let b = 2.0 * (exp_gamma_tau - 1.0) / denom;
        let numerator = 2.0 * gamma * crate::common::det_math::exp((kappa + gamma) * tau / 2.0);

        if is_dynamic_theta {
            Self::AffineDynamic {
                base: numerator / denom,
                b,
                two_k: 2.0 * kappa,
                sigma_sq,
            }
        } else {
            let exponent = 2.0 * kappa * theta / sigma_sq;
            let a = crate::common::det_math::pow(numerator / denom, exponent);
            Self::AffineStatic { a, b }
        }
    }

    /// Evaluate zero-coupon bond price `P_i(tau)` at factor state `r` and live `theta_q`.
    #[inline]
    pub fn eval(self, r: f64, theta_q: f64) -> f64 {
        match self {
            Self::ZeroTenor => 1.0,
            Self::DeterministicStatic { price } => price,
            Self::DeterministicDynamic { tau } => crate::common::det_math::exp(-theta_q * tau),
            Self::AffineStatic { a, b } => a * crate::common::det_math::exp(-b * r),
            Self::AffineDynamic {
                base,
                b,
                two_k,
                sigma_sq,
            } => {
                let exponent = (two_k * theta_q) / sigma_sq;
                let a = crate::common::det_math::pow(base, exponent);
                a * crate::common::det_math::exp(-b * r)
            }
        }
    }
}

/// Precomputed 3-factor CIR curve entry for one tenor.
#[derive(Debug, Clone, Copy)]
pub struct PrecomputedTenorCurvePoint {
    pub tenor_months: u32,
    pub tau_years: f64,
    pub factor_bonds: [PrecomputedFactorBond; 3],
}

/// Precompute tenor curve constants across `tenors` for `CurveConstruction::Independent`.
///
/// `dynamic_factor` identifies `mr.target_factor` when dynamic MRP is active so
/// that factor retains live `theta_q` evaluation while static factors fold `a(tau)`.
pub fn precompute_yield_curve_table(
    factors: &[CirFactor; 3],
    tenors: &[u32],
    dynamic_factor: Option<usize>,
) -> Vec<PrecomputedTenorCurvePoint> {
    tenors
        .iter()
        .map(|&tenor_months| {
            let tau_years = tenor_months as f64 / 12.0;
            PrecomputedTenorCurvePoint {
                tenor_months,
                tau_years,
                factor_bonds: [
                    PrecomputedFactorBond::new(&factors[0], tau_years, dynamic_factor == Some(0)),
                    PrecomputedFactorBond::new(&factors[1], tau_years, dynamic_factor == Some(1)),
                    PrecomputedFactorBond::new(&factors[2], tau_years, dynamic_factor == Some(2)),
                ],
            }
        })
        .collect()
}

/// Build a yield curve using [`precompute_yield_curve_table`] entries (0-ULP
/// identical to [`build_yield_curve`]).
pub fn build_yield_curve_precomputed(
    table: &[PrecomputedTenorCurvePoint],
    factors: &[CirFactor; 3],
    r: &[f64; 3],
) -> Vec<(u32, f64)> {
    table
        .iter()
        .map(|pt| {
            let p = pt.factor_bonds[0].eval(r[0], factors[0].theta)
                * pt.factor_bonds[1].eval(r[1], factors[1].theta)
                * pt.factor_bonds[2].eval(r[2], factors[2].theta);
            let annual_rate = if pt.tau_years > 0.0 && p > 0.0 {
                let y = -crate::common::det_math::ln(p) / pt.tau_years; // continuously compounded
                crate::common::det_math::exp(y) - 1.0 // convert to annual effective
            } else {
                r[0] + r[1] + r[2] // fallback to short rate
            };
            (pt.tenor_months, annual_rate)
        })
        .collect()
}

/// Compute the total zero-coupon bond price from all 3 independent CIR factors.
pub fn total_bond_price(factors: &[CirFactor; 3], r: &[f64; 3], tau_years: f64) -> f64 {
    factors[0].bond_price(r[0], tau_years)
        * factors[1].bond_price(r[1], tau_years)
        * factors[2].bond_price(r[2], tau_years)
}

/// Build a yield curve from the 3-factor CIR state at given tenors.
///
/// Returns `(tenor_months, annualized_rate)` pairs suitable for
/// `YieldCurve::new()`.
pub fn build_yield_curve(
    factors: &[CirFactor; 3],
    r: &[f64; 3],
    tenors: &[u32],
) -> Vec<(u32, f64)> {
    tenors
        .iter()
        .map(|&tenor_months| {
            let tau_years = tenor_months as f64 / 12.0;
            let p = total_bond_price(factors, r, tau_years);
            let annual_rate = if tau_years > 0.0 && p > 0.0 {
                let y = -crate::common::det_math::ln(p) / tau_years; // continuously compounded
                crate::common::det_math::exp(y) - 1.0 // convert to annual effective
            } else {
                r[0] + r[1] + r[2] // fallback to short rate
            };
            (tenor_months, annual_rate)
        })
        .collect()
}

/// Precomputed Nelson-Siegel factor loadings for one tenor (`FactorLoadings`
/// curve construction). Depends only on `(tenor_months, lambda)`, eliminating
/// `exp()` per tenor per month per scenario with 0-ULP drift.
#[derive(Debug, Clone, Copy)]
pub struct PrecomputedLoadedTenor {
    pub tenor_months: u32,
    pub l1: f64,
    pub l2: f64,
}

/// Precompute Nelson-Siegel loadings across `tenors` for `CurveConstruction::FactorLoadings`.
pub fn precompute_loaded_curve_table(tenors: &[u32], lambda: f64) -> Vec<PrecomputedLoadedTenor> {
    tenors
        .iter()
        .map(|&tenor_months| {
            let m = tenor_months as f64 / 12.0;
            let (l1, l2) = if m <= 0.0 {
                (1.0, 0.0)
            } else {
                crate::interest::nelson_siegel::ns_loadings(m, lambda)
            };
            PrecomputedLoadedTenor {
                tenor_months,
                l1,
                l2,
            }
        })
        .collect()
}

/// Build a yield curve via precomputed Nelson-Siegel factor loadings (0-ULP
/// identical to [`build_yield_curve_loaded`]).
pub fn build_yield_curve_loaded_precomputed(
    table: &[PrecomputedLoadedTenor],
    r: &[f64; 3],
) -> Vec<(u32, f64)> {
    table
        .iter()
        .map(|pt| {
            let rate = if pt.tenor_months == 0 {
                r[0] + r[1]
            } else {
                r[0] + r[1] * pt.l1 + r[2] * pt.l2
            };
            (pt.tenor_months, rate)
        })
        .collect()
}

/// Build a yield curve via explicit Nelson-Siegel factor loadings (esg-cir-goes
/// S2). Maps the 3 factor states to NS level/slope/curvature β's and evaluates
/// the NS spot function (reusing S1's `interest::nelson_siegel`) with decay
/// `lambda` (years): factor 0 → parallel (β0), factor 1 → slope (β1), factor 2 →
/// curvature (β2). Unlike the analytic CIR curve this admits negative rates.
pub fn build_yield_curve_loaded(r: &[f64; 3], tenors: &[u32], lambda: f64) -> Vec<(u32, f64)> {
    let ns = crate::interest::nelson_siegel::NelsonSiegel {
        beta0: r[0],
        beta1: r[1],
        beta2: r[2],
        lambda,
    };
    tenors.iter().map(|&t| (t, ns.spot_rate(t))).collect()
}

/// Short rate under the factor-loading (NS) curve map: the NS spot at tenor 0,
/// i.e. `β0 + β1` (level + slope; curvature has zero loading at the short end).
/// Note the deliberate semantic shift from [`annualized_short_rate`] (which sums
/// all three factors and applies the continuous→effective conversion).
pub fn short_rate_loaded(r: &[f64; 3]) -> f64 {
    r[0] + r[1]
}

/// Instantaneous short rate from the 3 factors.
pub fn short_rate(r: &[f64; 3]) -> f64 {
    r[0] + r[1] + r[2]
}

/// Annualized short rate from the 3 factors.
pub fn annualized_short_rate(r: &[f64; 3]) -> f64 {
    let continuous = short_rate(r);
    crate::common::det_math::exp(continuous) - 1.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_factor() -> CirFactor {
        CirFactor {
            kappa: 0.5,
            theta: 0.05,
            sigma: 0.1,
        }
    }

    #[test]
    fn test_bond_price_at_zero_tenor() {
        let f = test_factor();
        assert!((f.bond_price(0.05, 0.0) - 1.0).abs() < 1e-10);
    }

    #[test]
    fn test_bond_price_positive() {
        let f = test_factor();
        for tau in [0.25, 1.0, 5.0, 10.0, 30.0] {
            let p = f.bond_price(0.05, tau);
            assert!(p > 0.0, "Bond price must be positive at tau={}", tau);
            assert!(
                p < 1.0,
                "Bond price must be < 1 for positive rates at tau={}",
                tau
            );
        }
    }

    #[test]
    fn test_zero_rate_positive() {
        let f = test_factor();
        for tau in [0.25, 1.0, 5.0, 10.0, 30.0] {
            let y = f.zero_rate(0.05, tau);
            assert!(y > 0.0, "Zero rate must be positive at tau={}", tau);
        }
    }

    #[test]
    fn test_step_drift_toward_theta() {
        let f = CirFactor {
            kappa: 1.0,
            theta: 0.05,
            sigma: 0.0, // no randomness
        };
        let dt = 1.0 / 12.0;
        let mut r = 0.10; // above theta
        for _ in 0..120 {
            r = f.step(r, dt, 0.0);
        }
        assert!(
            (r - 0.05).abs() < 0.001,
            "Should revert to theta=0.05, got {}",
            r
        );
    }

    #[test]
    fn test_step_non_negative() {
        let f = CirFactor {
            kappa: 0.1,
            theta: 0.01,
            sigma: 0.2, // high vol relative to level
        };
        let dt = 1.0 / 12.0;
        let mut r = 0.001; // very low
        // Large negative shock
        r = f.step(r, dt, -5.0);
        assert!(r >= 0.0, "Factor must be non-negative, got {}", r);
    }

    #[test]
    fn test_build_yield_curve() {
        let factors = [
            CirFactor {
                kappa: 0.1,
                theta: 0.03,
                sigma: 0.02,
            },
            CirFactor {
                kappa: 0.5,
                theta: 0.01,
                sigma: 0.01,
            },
            CirFactor {
                kappa: 1.0,
                theta: 0.005,
                sigma: 0.005,
            },
        ];
        let r = [0.03, 0.01, 0.005];
        let tenors = vec![3, 12, 24, 60, 120, 360];
        let curve = build_yield_curve(&factors, &r, &tenors);

        assert_eq!(curve.len(), 6);
        for (tenor, rate) in &curve {
            assert!(
                *rate > 0.0,
                "Rate must be positive at tenor {} months",
                tenor
            );
            assert!(
                *rate < 0.20,
                "Rate {} at tenor {} months seems unreasonable",
                rate,
                tenor
            );
        }
    }

    #[test]
    fn test_short_rate() {
        let r = [0.03, 0.01, 0.005];
        assert!((short_rate(&r) - 0.045).abs() < 1e-10);
    }

    // ---- esg-cir-goes S2 PR-1: dynamic floor ----

    #[test]
    fn step_floored_zero_matches_step_bit_for_bit() {
        // REQ-002/005: step_floored(., 0.0) is identical to the standard step.
        let f = test_factor();
        let dt = 1.0 / 12.0;
        for &r in &[-0.01_f64, 0.0, 0.001, 0.03, 0.1] {
            for &z in &[-3.0_f64, -0.5, 0.0, 1.0, 2.5] {
                assert_eq!(
                    f.step_floored(r, dt, z, 0.0),
                    f.step(r, dt, z),
                    "mismatch at r={r}, z={z}"
                );
            }
        }
    }

    #[test]
    fn step_floored_admits_negative_and_respects_floor() {
        // A negative floor lets the factor go below zero but never below the floor.
        let f = CirFactor {
            kappa: 0.05,
            theta: 0.005,
            sigma: 0.03,
        };
        let dt = 1.0 / 12.0;
        let floor = -0.02;
        let mut r = 0.005;
        let mut min_seen = r;
        for _ in 0..600 {
            r = f.step_floored(r, dt, -3.0, floor);
            assert!(r >= floor - 1e-12, "breached floor: r={r} < {floor}");
            min_seen = min_seen.min(r);
        }
        assert!(
            min_seen < 0.0,
            "expected a negative factor, min was {min_seen}"
        );
    }

    // ---- esg-cir-goes S2 PR-3: factor-loading curve construction ----

    #[test]
    fn loaded_curve_matches_direct_ns_evaluation() {
        use crate::interest::nelson_siegel::NelsonSiegel;
        let r = [0.03, -0.01, 0.02];
        let lambda = 2.0;
        let tenors = [3_u32, 12, 60, 120, 360];
        let curve = build_yield_curve_loaded(&r, &tenors, lambda);
        let ns = NelsonSiegel {
            beta0: r[0],
            beta1: r[1],
            beta2: r[2],
            lambda,
        };
        for (i, &t) in tenors.iter().enumerate() {
            assert_eq!(curve[i], (t, ns.spot_rate(t)));
        }
    }

    #[test]
    fn loaded_parallel_bump_shifts_all_tenors_equally() {
        let tenors = [3_u32, 12, 60, 120, 360];
        let c0 = build_yield_curve_loaded(&[0.03, -0.01, 0.02], &tenors, 2.0);
        let c1 = build_yield_curve_loaded(&[0.04, -0.01, 0.02], &tenors, 2.0); // +0.01 β0
        for i in 0..tenors.len() {
            let shift = c1[i].1 - c0[i].1;
            assert!(
                (shift - 0.01).abs() < 1e-12,
                "tenor {}: shift {shift}",
                tenors[i]
            );
        }
    }

    #[test]
    fn loaded_slope_bump_rotates_short_vs_long() {
        // β1 (slope) loading → 1 at the short end, → 0 at the long end, so a slope
        // bump moves the short tenor more than the long tenor.
        let c0 = build_yield_curve_loaded(&[0.03, 0.0, 0.0], &[3, 360], 2.0);
        let c1 = build_yield_curve_loaded(&[0.03, 0.02, 0.0], &[3, 360], 2.0);
        let short_change = c1[0].1 - c0[0].1;
        let long_change = c1[1].1 - c0[1].1;
        assert!(
            short_change > long_change,
            "slope bump: short {short_change} should exceed long {long_change}"
        );
    }

    #[test]
    fn short_rate_loaded_is_level_plus_slope() {
        assert!((short_rate_loaded(&[0.03, -0.01, 0.05]) - 0.02).abs() < 1e-12);
    }
}
