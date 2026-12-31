//! Cross-platform deterministic transcendental math backed by pure-Rust `libm`
//! (`#857`).
//!
//! Host `f64::{powf, exp, exp_m1, ln, ln_1p}` delegate to the platform C math
//! library (glibc `libm` on Linux x86_64 vs. Apple `libSystem` `libm` on macOS
//! arm64), which can differ by 1 ULP on `pow(1 - q, 1 / 12)`. Subtracting that
//! value from `1.0` amplifies 1 ULP into thousands of ULPs on small monthly
//! mortality rates and breaks cross-platform exact digest parity. Routing
//! production transcendentals through pure-Rust `libm` guarantees bit-identical
//! outputs across platforms.

/// Deterministic IEEE-754 `x^y` backed by pure-Rust `libm::pow`.
#[inline]
pub fn pow(x: f64, y: f64) -> f64 {
    libm::pow(x, y)
}

/// Deterministic IEEE-754 `e^x` backed by pure-Rust `libm::exp`.
#[inline]
pub fn exp(x: f64) -> f64 {
    libm::exp(x)
}

/// Deterministic IEEE-754 `e^x - 1` backed by pure-Rust `libm::expm1`.
#[inline]
pub fn expm1(x: f64) -> f64 {
    libm::expm1(x)
}

/// Deterministic IEEE-754 natural log `ln(x)` backed by pure-Rust `libm::log`.
#[inline]
pub fn ln(x: f64) -> f64 {
    libm::log(x)
}

/// Deterministic IEEE-754 `ln(1 + x)` backed by pure-Rust `libm::log1p`.
#[inline]
pub fn ln1p(x: f64) -> f64 {
    libm::log1p(x)
}

/// Deterministic compound annual-to-monthly interest rate `(1 + annual)^(1/12) - 1`.
#[inline]
pub fn compound_monthly_rate(annual: f64) -> f64 {
    libm::pow(1.0 + annual, 1.0 / 12.0) - 1.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn det_math_pins_cross_platform_bits() {
        // Guard against silently falling back to host C libm.
        let r_045 = compound_monthly_rate(0.045);
        assert_eq!(r_045.to_bits(), 0x3f6e_1aa2_4634_8200);

        let r_040 = compound_monthly_rate(0.04);
        assert_eq!(r_040.to_bits(), 0x3f6a_d187_a99a_e600);

        // Policy 1174 month 97 region where glibc vs Apple libSystem powf differed by 1 ULP.
        // Pin literal IEEE-754 bits rather than comparing the wrapper to its own backend.
        let q_annual = 0.001_563_231_43_f64;
        let q_monthly = 1.0 - pow(1.0 - q_annual, 1.0 / 12.0);
        assert_eq!(q_monthly.to_bits(), 0x3f21_163f_3123_4000);
        assert_eq!(exp(-0.045 / 12.0).to_bits(), 0x3fef_e156_683d_4b2d);
        assert_eq!(ln(1.045).to_bits(), 0x3fa6_8961_96ac_744c);
        assert_eq!(expm1(0.045).to_bits(), 0x3fa7_90f6_b206_8ee0);
        assert_eq!(ln1p(0.045).to_bits(), 0x3fa6_8961_96ac_7455);
    }
}
