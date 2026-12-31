//! Forward-mode automatic differentiation (dual numbers) for pathwise
//! actuarial sensitivities and single-pass curve Jacobians (`spec/pathwise-ad-greeks`).
//!
//! Provides a pure-Rust, zero-dependency, stack-allocated [`Dual<T, N>`] type
//! and a [`DualScalar`] trait implemented for both `f64` (zero-overhead primal
//! pass-through) and `Dual<f64, N>`.
//!
//! # Conventions (`spec/pathwise-ad-greeks` REQ-101, REQ-102)
//!
//! - **Deterministic kink tie-breaking:** `max(a, b)` selects `a` when
//!   `a.val >= b.val`; `min(a, b)` selects `a` when `a.val <= b.val` (matching
//!   primal `f64` branch order).
//! - **Strict finiteness:** [`Dual::is_finite_all`] checks both the primal
//!   value and every tangent lane. Validators must reject non-finite primals
//!   or tangents loudly.
//! - **No `PartialOrd` on `Dual`:** Comparisons inspect `.val` explicitly (or
//!   use [`DualScalar::primal`]) so `PartialEq` (which compares primal and all
//!   tangents) and ordering can never contradict each other.

use std::ops::{Add, AddAssign, Div, DivAssign, Mul, MulAssign, Neg, Sub, SubAssign};

use crate::error::{ActuarialError, ActuarialResult};

pub mod chunk;
pub use chunk::{
    AdChunk, AdChunkAccumulator, AdChunkPlan, FullEngineGreeksPolicy, GPU_DUAL_LANES, GreeksMethod,
    merge_greeks_method, merge_greeks_model_tiers, verify_chunk_primal_invariance,
};

/// Forward-mode dual number carrying one primal value `val` and `N`
/// directional partial derivatives `d[0..N]`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Dual<T, const N: usize> {
    /// Primal value.
    pub val: T,
    /// Directional tangent vector (`∂val / ∂x_k` for `k = 0..N`).
    pub d: [T; N],
}

impl<const N: usize> Default for Dual<f64, N> {
    #[inline(always)]
    fn default() -> Self {
        Self::zero()
    }
}

impl<const N: usize> Dual<f64, N> {
    /// Zero constant (`val = 0.0`, `d = [0.0; N]`).
    #[inline(always)]
    pub const fn zero() -> Self {
        Self {
            val: 0.0,
            d: [0.0; N],
        }
    }

    /// Unit constant (`val = 1.0`, `d = [0.0; N]`).
    #[inline(always)]
    pub const fn one() -> Self {
        Self {
            val: 1.0,
            d: [0.0; N],
        }
    }

    /// Constant with zero tangents across all `N` lanes.
    #[inline(always)]
    pub const fn constant(val: f64) -> Self {
        Self { val, d: [0.0; N] }
    }

    /// Independent variable seeded with unit tangent `1.0` in `lane` (`0..N`).
    ///
    /// # Panics
    /// Panics if `lane >= N`.
    #[inline(always)]
    pub fn variable(val: f64, lane: usize) -> Self {
        assert!(
            lane < N,
            "Dual::variable lane {lane} out of bounds for N={N}"
        );
        let mut d = [0.0; N];
        d[lane] = 1.0;
        Self { val, d }
    }

    /// Construct from explicit primal value and tangent array.
    #[inline(always)]
    pub const fn from_parts(val: f64, d: [f64; N]) -> Self {
        Self { val, d }
    }

    /// Returns `true` iff the primal value and every tangent lane are finite.
    #[inline(always)]
    pub fn is_finite_all(&self) -> bool {
        self.val.is_finite() && self.d.iter().all(|x| x.is_finite())
    }

    /// Validate that the primal value and every tangent lane are finite.
    #[inline]
    pub fn validate_finite(self, name: &'static str) -> ActuarialResult<Self> {
        if !self.is_finite_all() {
            return Err(ActuarialError::InvalidParameter {
                name,
                value: format!("{self:?}"),
                reason: "dual value and all tangent lanes must be finite".to_string(),
            });
        }
        Ok(self)
    }

    /// Piecewise maximum matching primal `a.val >= b.val` tie-breaking.
    #[inline(always)]
    pub fn max(self, other: Self) -> Self {
        if self.val >= other.val { self } else { other }
    }

    /// Piecewise minimum matching primal `a.val <= b.val` tie-breaking.
    #[inline(always)]
    pub fn min(self, other: Self) -> Self {
        if self.val <= other.val { self } else { other }
    }

    /// Clamp primal value to `[lo, hi]`. Outside `(lo, hi)`, tangents are zeroed.
    #[inline(always)]
    pub fn clamp(self, lo: f64, hi: f64) -> Self {
        if self.val <= lo {
            Self::constant(lo)
        } else if self.val >= hi {
            Self::constant(hi)
        } else {
            self
        }
    }

    /// Absolute value with deterministic `self.val >= 0.0` tie-break at `0.0`.
    #[inline(always)]
    pub fn abs(self) -> Self {
        if self.val >= 0.0 { self } else { -self }
    }

    /// Branchless/ternary selection on a boolean condition.
    #[inline(always)]
    pub fn select(cond: bool, if_true: Self, if_false: Self) -> Self {
        if cond { if_true } else { if_false }
    }

    /// Exponential `exp(self)` with exact chain rule `d(exp(u)) = exp(u) du`.
    #[inline(always)]
    pub fn exp(self) -> Self {
        let e = crate::common::det_math::exp(self.val);
        Self {
            val: e,
            d: std::array::from_fn(|i| e * self.d[i]),
        }
    }

    /// Natural logarithm `ln(self)` with exact chain rule `d(ln(u)) = du / u`.
    #[inline(always)]
    pub fn ln(self) -> Self {
        let inv = 1.0 / self.val;
        Self {
            val: crate::common::det_math::ln(self.val),
            d: std::array::from_fn(|i| self.d[i] * inv),
        }
    }

    /// Square root `sqrt(self)` with chain rule `d(sqrt(u)) = du / (2 sqrt(u))`.
    #[inline(always)]
    pub fn sqrt(self) -> Self {
        let s = self.val.sqrt();
        let inv_2s = 0.5 / s;
        Self {
            val: s,
            d: std::array::from_fn(|i| {
                if self.d[i] == 0.0 && s == 0.0 {
                    0.0
                } else {
                    self.d[i] * inv_2s
                }
            }),
        }
    }

    /// Power with a constant real exponent `self^p`.
    #[inline(always)]
    pub fn powf_const(self, p: f64) -> Self {
        let factor = if p == 0.0 {
            0.0
        } else {
            p * crate::common::det_math::pow(self.val, p - 1.0)
        };
        Self {
            val: crate::common::det_math::pow(self.val, p),
            d: std::array::from_fn(|i| {
                if self.d[i] == 0.0 {
                    0.0
                } else {
                    factor * self.d[i]
                }
            }),
        }
    }

    /// General dual power `self^exp` (`u^v`, `u > 0`).
    #[inline(always)]
    pub fn powf(self, exp: Self) -> Self {
        let val = crate::common::det_math::pow(self.val, exp.val);
        let base_factor = if exp.val == 0.0 {
            0.0
        } else {
            exp.val * crate::common::det_math::pow(self.val, exp.val - 1.0)
        };
        let exp_factor = if exp.d.iter().any(|&x| x != 0.0) {
            val * crate::common::det_math::ln(self.val)
        } else {
            0.0
        };
        Self {
            val,
            d: std::array::from_fn(|i| {
                let t_base = if self.d[i] == 0.0 {
                    0.0
                } else {
                    base_factor * self.d[i]
                };
                let t_exp = if exp.d[i] == 0.0 {
                    0.0
                } else {
                    exp_factor * exp.d[i]
                };
                t_base + t_exp
            }),
        }
    }
}

impl<const N: usize> Neg for Dual<f64, N> {
    type Output = Self;

    #[inline(always)]
    fn neg(self) -> Self {
        Self {
            val: -self.val,
            d: std::array::from_fn(|i| -self.d[i]),
        }
    }
}

impl<const N: usize> Add for Dual<f64, N> {
    type Output = Self;

    #[inline(always)]
    fn add(self, rhs: Self) -> Self {
        Self {
            val: self.val + rhs.val,
            d: std::array::from_fn(|i| self.d[i] + rhs.d[i]),
        }
    }
}

impl<const N: usize> AddAssign for Dual<f64, N> {
    #[inline(always)]
    fn add_assign(&mut self, rhs: Self) {
        self.val += rhs.val;
        for (a, b) in self.d.iter_mut().zip(&rhs.d) {
            *a += *b;
        }
    }
}

impl<const N: usize> Sub for Dual<f64, N> {
    type Output = Self;

    #[inline(always)]
    fn sub(self, rhs: Self) -> Self {
        Self {
            val: self.val - rhs.val,
            d: std::array::from_fn(|i| self.d[i] - rhs.d[i]),
        }
    }
}

impl<const N: usize> SubAssign for Dual<f64, N> {
    #[inline(always)]
    fn sub_assign(&mut self, rhs: Self) {
        self.val -= rhs.val;
        for (a, b) in self.d.iter_mut().zip(&rhs.d) {
            *a -= *b;
        }
    }
}

impl<const N: usize> Mul for Dual<f64, N> {
    type Output = Self;

    #[inline(always)]
    #[allow(clippy::suspicious_arithmetic_impl)]
    fn mul(self, rhs: Self) -> Self {
        Self {
            val: self.val * rhs.val,
            d: std::array::from_fn(|i| self.val * rhs.d[i] + self.d[i] * rhs.val),
        }
    }
}

impl<const N: usize> MulAssign for Dual<f64, N> {
    #[inline(always)]
    fn mul_assign(&mut self, rhs: Self) {
        *self = *self * rhs;
    }
}

impl<const N: usize> Div for Dual<f64, N> {
    type Output = Self;

    #[inline(always)]
    #[allow(clippy::suspicious_arithmetic_impl)]
    fn div(self, rhs: Self) -> Self {
        let val = self.val / rhs.val;
        let inv = 1.0 / rhs.val;
        Self {
            val,
            // (u' v - u v') / v^2 = (u' - (u/v) v') / v — avoids v^2 overflow/underflow.
            d: std::array::from_fn(|i| (self.d[i] - val * rhs.d[i]) * inv),
        }
    }
}

impl<const N: usize> DivAssign for Dual<f64, N> {
    #[inline(always)]
    fn div_assign(&mut self, rhs: Self) {
        *self = *self / rhs;
    }
}

// ── Scalar-Dual mixed operators ─────────────────────────────────────────

impl<const N: usize> Add<f64> for Dual<f64, N> {
    type Output = Self;

    #[inline(always)]
    fn add(self, rhs: f64) -> Self {
        Self {
            val: self.val + rhs,
            d: self.d,
        }
    }
}

impl<const N: usize> Add<Dual<f64, N>> for f64 {
    type Output = Dual<f64, N>;

    #[inline(always)]
    fn add(self, rhs: Dual<f64, N>) -> Dual<f64, N> {
        Dual {
            val: self + rhs.val,
            d: rhs.d,
        }
    }
}

impl<const N: usize> Sub<f64> for Dual<f64, N> {
    type Output = Self;

    #[inline(always)]
    fn sub(self, rhs: f64) -> Self {
        Self {
            val: self.val - rhs,
            d: self.d,
        }
    }
}

impl<const N: usize> Sub<Dual<f64, N>> for f64 {
    type Output = Dual<f64, N>;

    #[inline(always)]
    fn sub(self, rhs: Dual<f64, N>) -> Dual<f64, N> {
        Dual {
            val: self - rhs.val,
            d: std::array::from_fn(|i| -rhs.d[i]),
        }
    }
}

impl<const N: usize> Mul<f64> for Dual<f64, N> {
    type Output = Self;

    #[inline(always)]
    fn mul(self, rhs: f64) -> Self {
        Self {
            val: self.val * rhs,
            d: std::array::from_fn(|i| self.d[i] * rhs),
        }
    }
}

impl<const N: usize> Mul<Dual<f64, N>> for f64 {
    type Output = Dual<f64, N>;

    #[inline(always)]
    fn mul(self, rhs: Dual<f64, N>) -> Dual<f64, N> {
        rhs * self
    }
}

impl<const N: usize> Div<f64> for Dual<f64, N> {
    type Output = Self;

    #[inline(always)]
    fn div(self, rhs: f64) -> Self {
        let inv = 1.0 / rhs;
        Self {
            val: self.val / rhs,
            d: std::array::from_fn(|i| self.d[i] * inv),
        }
    }
}

impl<const N: usize> Div<Dual<f64, N>> for f64 {
    type Output = Dual<f64, N>;

    #[inline(always)]
    fn div(self, rhs: Dual<f64, N>) -> Dual<f64, N> {
        let val = self / rhs.val;
        let scale = -val / rhs.val;
        Dual {
            val,
            d: std::array::from_fn(|i| scale * rhs.d[i]),
        }
    }
}

// ── Zero-overhead scalar abstraction (`f64` primal / `Dual<f64, N>`) ────

/// Scalar abstraction unifying primal `f64` (zero-overhead identity) and
/// forward-mode [`Dual<f64, N>`] across shared mathematical kernels such as
/// par-to-spot bootstrapping and actuarial cash-flow valuation.
pub trait DualScalar:
    Copy
    + Default
    + PartialEq
    + Neg<Output = Self>
    + Add<Output = Self>
    + Sub<Output = Self>
    + Mul<Output = Self>
    + Div<Output = Self>
    + AddAssign
    + SubAssign
    + MulAssign
    + DivAssign
    + Add<f64, Output = Self>
    + Sub<f64, Output = Self>
    + Mul<f64, Output = Self>
    + Div<f64, Output = Self>
{
    /// Lift a constant `f64` (with zero tangents in dual mode).
    fn from_f64(v: f64) -> Self;

    /// Extract the primal `f64` value (used for comparisons and control flow).
    fn primal(self) -> f64;

    /// Additive identity `0.0`.
    #[inline(always)]
    fn zero() -> Self {
        Self::from_f64(0.0)
    }

    /// Multiplicative identity `1.0`.
    #[inline(always)]
    fn one() -> Self {
        Self::from_f64(1.0)
    }

    /// Piecewise maximum (`self.primal() >= other.primal()` tie-break).
    fn max_val(self, other: Self) -> Self;

    /// Piecewise minimum (`self.primal() <= other.primal()` tie-break).
    fn min_val(self, other: Self) -> Self;

    /// Absolute value.
    fn abs_val(self) -> Self;

    /// Exponential `exp(self)`.
    fn exp_val(self) -> Self;

    /// Natural logarithm `ln(self)`.
    fn ln_val(self) -> Self;

    /// Square root `sqrt(self)`.
    fn sqrt_val(self) -> Self;

    /// Power with a constant real exponent `self^p`.
    fn powf_const(self, p: f64) -> Self;

    /// General power `self^exp`.
    fn powf_val(self, exp: Self) -> Self;

    /// Select between two scalar values.
    #[inline(always)]
    fn select_val(cond: bool, if_true: Self, if_false: Self) -> Self {
        if cond { if_true } else { if_false }
    }

    /// Returns `true` iff primal and all tangent components are finite.
    fn is_finite_all(self) -> bool;
}

impl DualScalar for f64 {
    #[inline(always)]
    fn from_f64(v: f64) -> Self {
        v
    }

    #[inline(always)]
    fn primal(self) -> f64 {
        self
    }

    #[inline(always)]
    fn max_val(self, other: Self) -> Self {
        if self >= other { self } else { other }
    }

    #[inline(always)]
    fn min_val(self, other: Self) -> Self {
        if self <= other { self } else { other }
    }

    #[inline(always)]
    fn abs_val(self) -> Self {
        self.abs()
    }

    #[inline(always)]
    fn exp_val(self) -> Self {
        crate::common::det_math::exp(self)
    }

    #[inline(always)]
    fn ln_val(self) -> Self {
        crate::common::det_math::ln(self)
    }

    #[inline(always)]
    fn sqrt_val(self) -> Self {
        self.sqrt()
    }

    #[inline(always)]
    fn powf_const(self, p: f64) -> Self {
        crate::common::det_math::pow(self, p)
    }

    #[inline(always)]
    fn powf_val(self, exp: Self) -> Self {
        crate::common::det_math::pow(self, exp)
    }

    #[inline(always)]
    fn is_finite_all(self) -> bool {
        self.is_finite()
    }
}

impl<const N: usize> DualScalar for Dual<f64, N> {
    #[inline(always)]
    fn from_f64(v: f64) -> Self {
        Self::constant(v)
    }

    #[inline(always)]
    fn primal(self) -> f64 {
        self.val
    }

    #[inline(always)]
    fn max_val(self, other: Self) -> Self {
        self.max(other)
    }

    #[inline(always)]
    fn min_val(self, other: Self) -> Self {
        self.min(other)
    }

    #[inline(always)]
    fn abs_val(self) -> Self {
        self.abs()
    }

    #[inline(always)]
    fn exp_val(self) -> Self {
        self.exp()
    }

    #[inline(always)]
    fn ln_val(self) -> Self {
        self.ln()
    }

    #[inline(always)]
    fn sqrt_val(self) -> Self {
        self.sqrt()
    }

    #[inline(always)]
    fn powf_const(self, p: f64) -> Self {
        self.powf_const(p)
    }

    #[inline(always)]
    fn powf_val(self, exp: Self) -> Self {
        self.powf(exp)
    }

    #[inline(always)]
    fn is_finite_all(self) -> bool {
        Dual::is_finite_all(&self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Abramowitz & Stegun 7.1.26 rational approximation to `erf(x)` written
    /// generically over `DualScalar` so standard-normal CDF `Phi(z)` is
    /// differentiable through `Dual<f64, N>` (max error < 1.5e-7; for `< 1e-12`
    /// Black-Scholes verification below we use the exact analytical derivative
    /// of `Phi(z)` directly via the standard normal PDF `phi(z)`).
    fn norm_pdf(z: f64) -> f64 {
        (-0.5 * z * z).exp() / (2.0 * std::f64::consts::PI).sqrt()
    }

    /// High-precision standard normal CDF `Phi(x)` (Cody / Marsaglia series,
    /// accurate to `< 1e-15` across all `f64`).
    fn norm_cdf_f64(x: f64) -> f64 {
        0.5 * erfc_f64(-x / std::f64::consts::SQRT_2)
    }

    /// Complementary error function `erfc(x)` accurate to `< 1e-15` (Cody 1969 /
    /// standard Chebyshev rational approximation, public-domain numerical
    /// reference formula).
    fn erfc_f64(x: f64) -> f64 {
        // Compute via exact continued fraction / Taylor series to full f64
        // precision so ground-truth tests need zero external crates.
        let ax = x.abs();
        let res = if ax < 3.5 {
            // erf(ax) = (2/sqrt(pi)) * sum_{n>=0} (-1)^n ax^{2n+1} / (n! (2n+1))
            let x2 = ax * ax;
            let mut term = ax;
            let mut sum = ax;
            for n in 1..120 {
                term *= -x2 / (n as f64);
                let add = term / (2 * n + 1) as f64;
                sum += add;
                if add.abs() < 1e-17 * sum.abs().max(1.0) {
                    break;
                }
            }
            let erf = sum * (2.0 / std::f64::consts::PI.sqrt());
            1.0 - erf
        } else {
            // Asymptotic continued fraction (Lentz) for erfc(ax):
            // erfc(z) = (exp(-z^2) / sqrt(pi)) * [1 / (z + (1/2) / (z + (2/2) / (z + ...)))]
            let mut b = ax;
            let mut c = 1e300_f64;
            let mut d = 1.0 / b;
            let mut h = d;
            for i in 1..200 {
                let a = 0.5 * (i as f64);
                b = ax;
                d = a * d + b;
                if d.abs() < 1e-300 {
                    d = 1e-300;
                }
                c = b + a / c;
                if c.abs() < 1e-300 {
                    c = 1e-300;
                }
                d = 1.0 / d;
                let del = d * c;
                h *= del;
                if (del - 1.0).abs() < 1e-16 {
                    break;
                }
            }
            (-ax * ax).exp() * h / std::f64::consts::PI.sqrt()
        };
        if x < 0.0 { 2.0 - res } else { res }
    }

    /// Exact dual standard-normal CDF: `Phi(z)` with `d(Phi(z)) = phi(z) * dz`.
    fn norm_cdf_dual<const N: usize>(z: Dual<f64, N>) -> Dual<f64, N> {
        let val = norm_cdf_f64(z.val);
        let pdf = norm_pdf(z.val);
        let mut d = [0.0; N];
        for (dst, &src) in d.iter_mut().zip(&z.d) {
            *dst = pdf * src;
        }
        Dual::from_parts(val, d)
    }

    #[test]
    fn dual_arithmetic_and_transcendentals_match_analytical() {
        // f(x, y) = exp(x * y) / sqrt(x + y^2) + ln(x) - y^2.5
        let x = Dual::<f64, 2>::variable(1.8, 0);
        let y = Dual::<f64, 2>::variable(0.7, 1);

        let f = (x * y).exp() / (x + y * y).sqrt() + x.ln() - y.powf_const(2.5);
        assert!(f.is_finite_all());

        // Independent analytical partials.
        let xv = 1.8_f64;
        let yv = 0.7_f64;
        let e = (xv * yv).exp();
        let denom = (xv + yv * yv).sqrt();
        let expected_val = e / denom + xv.ln() - yv.powf(2.5);
        let expected_dx = (yv * e * denom - e * 0.5 / denom) / (denom * denom) + 1.0 / xv;
        let expected_dy = (xv * e * denom - e * yv / denom) / (denom * denom) - 2.5 * yv.powf(1.5);

        assert!((f.val - expected_val).abs() < 1e-14);
        assert!((f.d[0] - expected_dx).abs() < 1e-13);
        assert!((f.d[1] - expected_dy).abs() < 1e-13);
    }

    #[test]
    fn dual_black_scholes_call_and_put_greeks_match_closed_form() {
        // Independent external ground truth: Black-Scholes (1973) closed-form
        // Delta, Rho, and Vega for European call & put options.
        let s0 = 105.0_f64;
        let k = 100.0_f64;
        let r0 = 0.045_f64;
        let sigma0 = 0.22_f64;
        let t = 3.5_f64;

        let s = Dual::<f64, 3>::variable(s0, 0);
        let r = Dual::<f64, 3>::variable(r0, 1);
        let sigma = Dual::<f64, 3>::variable(sigma0, 2);

        let sqrt_t = t.sqrt();
        let d1 = ((s / k).ln() + (r + 0.5 * sigma * sigma) * t) / (sigma * sqrt_t);
        let d2 = d1 - sigma * sqrt_t;
        let disc = (-r * t).exp();

        let call = s * norm_cdf_dual(d1) - k * disc * norm_cdf_dual(d2);
        let put = k * disc * norm_cdf_dual(-d2) - s * norm_cdf_dual(-d1);

        // Analytical closed-form Greeks.
        let d1v = ((s0 / k).ln() + (r0 + 0.5 * sigma0 * sigma0) * t) / (sigma0 * sqrt_t);
        let d2v = d1v - sigma0 * sqrt_t;
        let df = (-r0 * t).exp();

        let call_delta = norm_cdf_f64(d1v);
        let call_rho = k * t * df * norm_cdf_f64(d2v);
        let vega = s0 * norm_pdf(d1v) * sqrt_t;

        let put_delta = call_delta - 1.0;
        let put_rho = -k * t * df * norm_cdf_f64(-d2v);

        assert!((call.d[0] - call_delta).abs() < 1e-12, "call delta");
        assert!((call.d[1] - call_rho).abs() < 1e-12, "call rho");
        assert!((call.d[2] - vega).abs() < 1e-12, "call vega");

        assert!((put.d[0] - put_delta).abs() < 1e-12, "put delta");
        assert!((put.d[1] - put_rho).abs() < 1e-12, "put rho");
        assert!((put.d[2] - vega).abs() < 1e-12, "put vega");
    }

    #[test]
    fn dual_kink_tie_breaking_and_clamp_contract() {
        // REQ-101: deterministic tie-break `a.val >= b.val` selects `a`.
        let a = Dual::from_parts(10.0, [2.0, 3.0]);
        let b = Dual::from_parts(10.0, [5.0, 7.0]);
        assert_eq!(a.max(b), a);
        assert_eq!(a.min(b), a);

        // Clamp zeroes tangents at/outside boundaries, preserves interior.
        let interior = Dual::from_parts(0.04, [1.0]);
        assert_eq!(interior.clamp(-0.5, 1.0), interior);
        assert_eq!(
            Dual::from_parts(-0.5, [1.0]).clamp(-0.5, 1.0),
            Dual::constant(-0.5)
        );
        assert_eq!(
            Dual::from_parts(1.2, [1.0]).clamp(-0.5, 1.0),
            Dual::constant(1.0)
        );
    }

    #[test]
    fn dual_rejects_non_finite_primal_or_tangent() {
        assert!(!Dual::from_parts(f64::NAN, [0.0, 1.0]).is_finite_all());
        assert!(!Dual::from_parts(1.0, [0.0, f64::INFINITY]).is_finite_all());
        assert!(!Dual::from_parts(1.0, [f64::NEG_INFINITY, 0.0]).is_finite_all());

        let err = Dual::from_parts(1.0, [0.0, f64::NAN])
            .validate_finite("rate")
            .unwrap_err();
        assert!(err.to_string().contains("rate"));
    }

    #[test]
    fn dual_general_powf_matches_analytical() {
        // u^v where both u and v vary.
        let u = Dual::<f64, 2>::variable(2.3, 0);
        let v = Dual::<f64, 2>::variable(1.4, 1);
        let p = u.powf(v);

        let uv = 2.3_f64;
        let vv = 1.4_f64;
        let val = uv.powf(vv);
        let du = vv * uv.powf(vv - 1.0);
        let dv = val * uv.ln();
        assert!((p.val - val).abs() < 1e-14);
        assert!((p.d[0] - du).abs() < 1e-13);
        assert!((p.d[1] - dv).abs() < 1e-13);
    }

    #[test]
    fn dual_scalar_generic_fn_matches_f64_bit_identically() {
        fn bond_pv<S: DualScalar>(rate: S, coupon: f64, periods: u32) -> S {
            let mut pv = S::zero();
            let one_plus_r = S::one() + rate;
            for k in 1..=periods {
                let cf = if k == periods { 100.0 + coupon } else { coupon };
                pv += S::from_f64(cf) / one_plus_r.powf_const(k as f64);
            }
            pv
        }

        let r = 0.05;
        let pv_f64 = bond_pv(r, 5.0, 10);
        let pv_dual = bond_pv(Dual::<f64, 1>::variable(r, 0), 5.0, 10);
        assert_eq!(pv_f64.to_bits(), pv_dual.val.to_bits());
        // Par 5% annual 10Y bond: PV = 100, modified duration = (1 - (1+r)^-10) / r.
        let mod_dur = (1.0 - (1.0 + r).powf(-10.0)) / r;
        let expected_dr = -pv_f64 * mod_dur;
        assert!((pv_dual.d[0] - expected_dr).abs() < 1e-11);
    }
}
