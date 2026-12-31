//! Adequacy-ratio primitives for the reserve-recipe framework's slot 4.
//!
//! Captures the scalar applied to `(PV_Benefits − PV_Premiums)` before
//! flooring. Pre-stochastic statutory methods use this slot for:
//!
//! - **Fixed-premium UL** — `r = 1.0` always (the projection is locked at
//!   issue, so adequacy scaling is a no-op).
//! - **Flexible-premium UL** — `r = min(1, current_fund / guaranteed_maturity_fund)`
//!   reflecting how well the current fund value tracks the path required
//!   to endow at maturity under guarantees.
//! - **AG38 §7** — unitary-vs-segmented selector (Phase 6).
//! - **XXX deficiency** — APV ratio comparing alternate-minimum to basic
//!   reserves (Phase 4).
//!
//! Phase 3 ships only the fixed/flexible UL variants; richer adequacy
//! ratios land with their respective phases.

/// Compute the flexible-premium UL r-ratio.
///
/// `r = min(1, current_fund / guaranteed_maturity_fund)`
///
/// The denominator is GMF(v), the GMP-funded guaranteed track's fund at the
/// valuation month (`RRatioGmfTrack`), which the dispatcher has already
/// checked is positive.
///
/// # Edge cases
///
/// - `current_fund <= 0` → `r = 0` (no adequacy).
/// - `guaranteed_maturity_fund <= 0` → `r = 1.0` (degenerate denominator;
///   guard against divide-by-zero by treating the path as "fully funded"
///   — this matches the convention that fixed-premium / fully-funded
///   policies skip r-ratio scaling). Caller is expected to validate the
///   projection ran to maturity; this branch protects against numerical
///   or configuration accidents.
/// - `current_fund > guaranteed_maturity_fund` → `r = 1.0` (capped; the
///   reserve cannot be inflated above the prospective amount by an
///   over-funded fund value).
pub fn compute_r_ratio(current_fund: f64, guaranteed_maturity_fund: f64) -> f64 {
    if current_fund <= 0.0 {
        return 0.0;
    }
    if guaranteed_maturity_fund <= 0.0 {
        return 1.0;
    }
    (current_fund / guaranteed_maturity_fund).min(1.0)
}

/// Apply an adequacy ratio to a prospective reserve.
///
/// Trivial multiplication, but kept as a helper so the call site reads as
/// `apply_adequacy_ratio(reserve, r)` and the engine path stays uniform
/// across `Unity` (r=1) and `RRatioGmfTrack` (r∈[0,1]) variants.
pub fn apply_adequacy_ratio(prospective_reserve: f64, r: f64) -> f64 {
    prospective_reserve * r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r_ratio_one_when_fund_at_maturity() {
        // current == maturity → r = 1.
        assert_eq!(compute_r_ratio(100_000.0, 100_000.0), 1.0);
    }

    #[test]
    fn r_ratio_proportional_when_underfunded() {
        // 50% funded → r = 0.5.
        assert!((compute_r_ratio(50_000.0, 100_000.0) - 0.5).abs() < 1e-12);
    }

    #[test]
    fn r_ratio_capped_at_one_when_overfunded() {
        // 200% funded → r = 1.0 (no negative reserves from over-funding).
        assert_eq!(compute_r_ratio(200_000.0, 100_000.0), 1.0);
    }

    #[test]
    fn r_ratio_zero_for_zero_fund() {
        assert_eq!(compute_r_ratio(0.0, 100_000.0), 0.0);
    }

    #[test]
    fn r_ratio_zero_for_negative_fund() {
        assert_eq!(compute_r_ratio(-1000.0, 100_000.0), 0.0);
    }

    #[test]
    fn r_ratio_one_for_degenerate_zero_maturity() {
        // Defensive: 0 denominator returns 1 (no scaling) rather than NaN.
        assert_eq!(compute_r_ratio(50_000.0, 0.0), 1.0);
    }

    #[test]
    fn apply_adequacy_ratio_scales_reserve() {
        assert!((apply_adequacy_ratio(1000.0, 0.75) - 750.0).abs() < 1e-12);
        assert!((apply_adequacy_ratio(1000.0, 1.0) - 1000.0).abs() < 1e-12);
        assert!((apply_adequacy_ratio(1000.0, 0.0) - 0.0).abs() < 1e-12);
    }

    #[test]
    fn apply_adequacy_ratio_preserves_negative_reserves() {
        // GAAP / fair value can have negative reserves (PV of profits).
        // r-ratio scaling shouldn't flip signs.
        assert!((apply_adequacy_ratio(-500.0, 0.5) + 250.0).abs() < 1e-12);
    }
}
