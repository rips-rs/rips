//! Yield curve representation with log-linear interpolation on discount factors.
//!
//! Thin wrapper over [`actuarial_math::interest::SpotCurve`] so ALM assets and
//! inner-loop valuation share one canonical log-linear interpolation and
//! single-transcendental discount-factor implementation.

use actuarial_math::interest::SpotCurve;

/// A yield curve defined by annualized rates at discrete tenors (in months).
///
/// Interpolation uses log-linear on discount factors (via [`SpotCurve`]),
/// which produces smooth forward rates. Extrapolation is flat (nearest
/// endpoint rate).
#[derive(Debug, Clone)]
pub struct YieldCurve(SpotCurve);

impl YieldCurve {
    /// Create a new yield curve from a set of `(tenor_months, annualized_rate)` pairs.
    ///
    /// Tenors are sorted by maturity on construction.
    pub fn new(tenors: Vec<(u32, f64)>) -> Self {
        Self(SpotCurve::new(tenors))
    }

    /// The underlying `(tenor_months, annualized rate)` nodes, sorted by tenor.
    /// Used by callers (e.g., DIRSA scenario construction) that need the raw
    /// tenor structure rather than an interpolated rate.
    pub fn tenors(&self) -> &[(u32, f64)] {
        self.0.nodes()
    }

    /// Interpolated annualized rate at a given tenor (in months).
    ///
    /// Uses log-linear interpolation on discount factors between the two
    /// bracketing tenors. Extrapolation is flat (nearest endpoint rate).
    #[inline]
    pub fn rate_at(&self, tenor_months: u32) -> f64 {
        self.0.spot_rate(tenor_months)
    }

    /// Discount factor for a given tenor: `(1 + rate)^(-tenor/12)`, computed
    /// directly via `exp(ln_df)` without round-tripping through `rate_at`.
    #[inline]
    pub fn discount_factor(&self, tenor_months: u32) -> f64 {
        self.0.discount_factor(tenor_months)
    }

    /// Treasury yield curve as of 12/31/2025.
    pub fn treasury_20251231() -> Self {
        Self::new(vec![
            (3, 0.0357),    // 3-month
            (12, 0.0331),   // 1-year
            (24, 0.03475),  // 2-year
            (60, 0.03677),  // 5-year
            (120, 0.04163), // 10-year
            (360, 0.0475),  // 30-year
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn treasury_curve() -> YieldCurve {
        YieldCurve::treasury_20251231()
    }

    #[test]
    fn exact_tenor_returns_exact_rate() {
        let curve = treasury_curve();
        assert!((curve.rate_at(3) - 0.0357).abs() < 1e-12);
        assert!((curve.rate_at(12) - 0.0331).abs() < 1e-12);
        assert!((curve.rate_at(24) - 0.03475).abs() < 1e-12);
        assert!((curve.rate_at(60) - 0.03677).abs() < 1e-12);
        assert!((curve.rate_at(120) - 0.04163).abs() < 1e-12);
        assert!((curve.rate_at(360) - 0.0475).abs() < 1e-12);
    }

    #[test]
    fn flat_extrapolation_short_end() {
        let curve = treasury_curve();
        // Below 3 months should return the 3-month rate
        assert!((curve.rate_at(1) - 0.0357).abs() < 1e-12);
        assert!((curve.rate_at(0) - 0.0357).abs() < 1e-12);
    }

    #[test]
    fn flat_extrapolation_long_end() {
        let curve = treasury_curve();
        // Above 30 years should return the 30-year rate
        assert!((curve.rate_at(361) - 0.0475).abs() < 1e-12);
        assert!((curve.rate_at(480) - 0.0475).abs() < 1e-12);
    }

    #[test]
    fn interpolation_between_tenors() {
        let curve = treasury_curve();

        // 6-month rate should be between 3-month (3.57%) and 1-year (3.31%)
        let r6 = curve.rate_at(6);
        assert!(r6 < 0.0357, "6m rate {r6} should be below 3m rate 3.57%");
        assert!(r6 > 0.0331, "6m rate {r6} should be above 1yr rate 3.31%");

        // 3-year rate should be between 2-year and 5-year
        let r36 = curve.rate_at(36);
        assert!(
            r36 > 0.03475,
            "3yr rate {r36} should be above 2yr rate 3.475%"
        );
        assert!(
            r36 < 0.03677,
            "3yr rate {r36} should be below 5yr rate 3.677%"
        );
    }

    #[test]
    fn discount_factor_at_zero_is_one() {
        let curve = treasury_curve();
        assert!((curve.discount_factor(0) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn discount_factor_decreases_with_tenor() {
        let curve = treasury_curve();
        let df12 = curve.discount_factor(12);
        let df60 = curve.discount_factor(60);
        let df120 = curve.discount_factor(120);
        assert!(df12 > df60);
        assert!(df60 > df120);
    }

    #[test]
    fn discount_factor_matches_hand_calculation() {
        let curve = treasury_curve();
        // 10-year: DF = (1 + 0.04163)^(-10)
        let expected = (1.04163_f64).powf(-10.0);
        let actual = curve.discount_factor(120);
        assert!(
            (actual - expected).abs() < 1e-12,
            "DF mismatch: expected {expected}, got {actual}"
        );
    }

    #[test]
    fn single_tenor_curve() {
        let curve = YieldCurve::new(vec![(60, 0.04)]);
        // Everything should be 4%
        assert!((curve.rate_at(0) - 0.04).abs() < 1e-12);
        assert!((curve.rate_at(60) - 0.04).abs() < 1e-12);
        assert!((curve.rate_at(120) - 0.04).abs() < 1e-12);
    }

    #[test]
    fn empty_curve_returns_zero() {
        let curve = YieldCurve::new(vec![]);
        assert!((curve.rate_at(60)).abs() < 1e-12);
    }

    #[test]
    fn tenors_accessor_returns_sorted_pairs() {
        // Pass tenors out of order to confirm new() sorts them.
        let curve = YieldCurve::new(vec![(120, 0.04), (3, 0.035), (60, 0.038)]);
        let pairs = curve.tenors();
        assert_eq!(pairs.len(), 3);
        assert_eq!(pairs[0].0, 3);
        assert_eq!(pairs[1].0, 60);
        assert_eq!(pairs[2].0, 120);
    }
}
