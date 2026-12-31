//! **Phase 13** — Stochastic Exclusion Ratio Test primitive (VM-20 §6.A.1).
//!
//! Per the SET design discussion, RIPS implements only the mechanical
//! tests that take prescribed inputs and produce a single number to
//! compare against a threshold. The Demonstration and Certification
//! methods (§6.A.2 and §6.A.3) require carrier-level actuarial
//! judgment that can't be automated; those live as opaque attestation
//! references in the recipe's `StochasticExclusionSpec::Always` variant.
//!
//! ## The Ratio Test
//!
//! Per VM-20 §6.A.1: compare the worst (highest) per-scenario reserve
//! against the deterministic reserve. If the relative excess
//! `(worst_scenario_reserve − dr) / dr < threshold` (4.5% default),
//! the test passes and the carrier may exclude SR — holding instead
//! `max(NPR, DR)` as the reported reserve.
//!
//! Intuition: when no scenario produces materially more reserve than
//! the deterministic case, the stochastic dispersion isn't load-bearing
//! and SR adds no information beyond DR.
//!
//! ## Phase 13 scope
//!
//! Ships:
//! - `compute_exclusion_ratio(scenario_reserves, dr) -> ExclusionRatioResult`
//!   with the worst scenario reserve, ratio, DR, and threshold-passed flag.
//! - `evaluate_ratio_test(scenario_reserves, dr, threshold) -> ExclusionTestOutcome`
//!   wrapping the result for the dispatcher's gate decision.
//!
//! Production VM-20 SET implementations have additional refinements
//! (separate baselines for the dispersion test vs the level test,
//! product-grouping rules, etc.). Phase 13 ships the canonical Ratio
//! Test primitive; future phases extend without changing the recipe
//! schema.

use actuarial_math::error::{ActuarialError, ActuarialResult};
use serde::{Deserialize, Serialize};

/// Result of the Stochastic Exclusion Ratio Test computation.
///
/// Returned by `compute_exclusion_ratio` for callers that want the full
/// numerator/denominator breakdown for audit. The dispatcher uses
/// `evaluate_ratio_test` (which wraps this) for the binary
/// pass/fail decision.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExclusionRatioResult {
    /// Worst (highest) per-scenario reserve in the baseline scenario set.
    pub worst_scenario_reserve: f64,
    /// The deterministic reserve.
    pub dr: f64,
    /// `(worst_scenario_reserve − dr) / dr` — relative excess over DR.
    /// May be negative when the worst scenario is below DR (the
    /// dispersion is favorable to the carrier — test passes trivially).
    pub ratio: f64,
}

/// Binary outcome of the Ratio Test for the dispatcher's gate decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExclusionTestOutcome {
    /// Test passed — SR can be skipped.
    Pass,
    /// Test failed — SR must be computed.
    Fail,
}

/// Statutory VM-20 §6.A.2 Stochastic Exclusion Ratio Test (`SERT`) breakdown:
/// `ratio = (b - a) / c` where `a` is Scenario 9's unfloored prospective `ADR`,
/// `b` is the signed maximum unfloored prospective `ADR` across the other 15
/// scenarios (`i != 9`), and `c` is `PV(benefits)` under Scenario 9 on its NAER path.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Vm20SertResult {
    /// `a` — baseline Scenario-9 unfloored prospective `ADR`.
    pub baseline_adr: f64,
    /// `b` — signed maximum unfloored prospective `ADR` across `other_adrs`.
    pub worst_other_adr: f64,
    /// `c` — present value of benefits only under Scenario 9 on its NAER path.
    pub pv_benefits_denom: f64,
    /// `(b - a) / c` — statutory exclusion ratio.
    pub ratio: f64,
}

/// Evaluate the statutory VM-20 §6.A.2 Stochastic Exclusion Ratio Test (`SERT`):
/// `(b - a) / c < threshold` (typically `threshold = 0.06`, strict less-than,
/// gross of reinsurance per VM-20 §8.D.2).
///
/// - `baseline_adr` (`a`): unfloored prospective `ADR` on Scenario 9.
/// - `other_adrs`: unfloored prospective `ADR`s on the other scenarios (`i != 9`);
///   `b = max(other_adrs)` is taken **signed** (never floored at zero).
/// - `baseline_pv_benefits` (`c`): `PV(benefits)` on Scenario 9's NAER path.
///   Non-positive `c <= 0.0` yields `ratio = f64::INFINITY` and
///   `ExclusionTestOutcome::Fail`.
///
/// Any non-finite input (`baseline_adr`, any element of `other_adrs`,
/// `baseline_pv_benefits`, or `threshold`) returns an error rather than
/// silently dropping `NaN` from the maximum fold.
pub fn compute_vm20_sert_ratio(
    baseline_adr: f64,
    other_adrs: &[f64],
    baseline_pv_benefits: f64,
    threshold: f64,
) -> ActuarialResult<(Vm20SertResult, ExclusionTestOutcome)> {
    if other_adrs.is_empty() {
        return Err(ActuarialError::FlexibleProduct(
            "Cannot compute VM-20 SERT ratio with empty non-baseline scenario vector".into(),
        ));
    }
    if !baseline_adr.is_finite() {
        return Err(ActuarialError::FlexibleProduct(format!(
            "VM-20 SERT baseline_adr must be finite (got {baseline_adr})"
        )));
    }
    if !baseline_pv_benefits.is_finite() {
        return Err(ActuarialError::FlexibleProduct(format!(
            "VM-20 SERT baseline_pv_benefits must be finite (got {baseline_pv_benefits})"
        )));
    }
    if !threshold.is_finite() {
        return Err(ActuarialError::FlexibleProduct(format!(
            "VM-20 SERT threshold must be finite (got {threshold})"
        )));
    }
    let mut worst_other_adr = f64::NEG_INFINITY;
    for (idx, &adr) in other_adrs.iter().enumerate() {
        if !adr.is_finite() {
            return Err(ActuarialError::FlexibleProduct(format!(
                "VM-20 SERT non-baseline scenario {idx} ADR must be finite (got {adr})"
            )));
        }
        if adr > worst_other_adr {
            worst_other_adr = adr;
        }
    }

    let (ratio, outcome) = if baseline_pv_benefits <= 0.0 {
        (f64::INFINITY, ExclusionTestOutcome::Fail)
    } else {
        let r = (worst_other_adr - baseline_adr) / baseline_pv_benefits;
        let out = if r.is_finite() && r < threshold {
            ExclusionTestOutcome::Pass
        } else {
            ExclusionTestOutcome::Fail
        };
        (r, out)
    };

    Ok((
        Vm20SertResult {
            baseline_adr,
            worst_other_adr,
            pv_benefits_denom: baseline_pv_benefits,
            ratio,
        },
        outcome,
    ))
}

/// Compute the Stochastic Exclusion Ratio.
///
/// `scenario_reserves` — per-scenario reserves from the baseline
/// scenario set (typically the same scenarios used by the SR fan-out).
/// `dr` — deterministic reserve (typically computed under the
/// designated deterministic scenario from the same set).
///
/// ## Errors
///
/// - `scenario_reserves.is_empty()` → `FlexibleProduct(_)` — can't
///   compute a worst-of-zero.
///
/// ## Edge cases
///
/// - `dr == 0.0` → returns ratio = `f64::INFINITY` if any scenario is
///   positive, or `0.0` if all scenarios are zero. The caller's
///   `evaluate_ratio_test` handles the resulting infinity by failing
///   the test (a degenerate-DR case shouldn't pass exclusion).
/// - `dr < 0.0` → ratio sign flips per the formula; the dispatcher
///   accepts negative DRs (GAAP / fair-value bases) but may produce
///   counterintuitive ratios. Documented behavior; production VM-20
///   recipes use only positive DRs.
pub fn compute_exclusion_ratio(
    scenario_reserves: &[f64],
    dr: f64,
) -> ActuarialResult<ExclusionRatioResult> {
    if scenario_reserves.is_empty() {
        return Err(ActuarialError::FlexibleProduct(
            "Cannot compute exclusion ratio with empty scenario reserve vector".into(),
        ));
    }
    if !dr.is_finite() {
        return Err(ActuarialError::FlexibleProduct(format!(
            "Cannot compute exclusion ratio with non-finite deterministic reserve ({dr})"
        )));
    }
    let mut worst = f64::NEG_INFINITY;
    for (idx, &r) in scenario_reserves.iter().enumerate() {
        if !r.is_finite() {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Cannot compute exclusion ratio with non-finite scenario {idx} reserve ({r})"
            )));
        }
        if r > worst {
            worst = r;
        }
    }
    let ratio = if dr == 0.0 {
        if worst == 0.0 { 0.0 } else { f64::INFINITY }
    } else {
        (worst - dr) / dr
    };
    Ok(ExclusionRatioResult {
        worst_scenario_reserve: worst,
        dr,
        ratio,
    })
}

/// Evaluate the Ratio Test against a threshold. Returns `Pass` when
/// `ratio < threshold` (SR can be skipped); `Fail` otherwise (SR must
/// be computed).
///
/// `threshold` is the relative-excess limit — VM-20 §6.A.1 prescribes
/// `0.045` (4.5%). Some methods use lower thresholds for higher-risk
/// products; the recipe carries the threshold per `ExclusionTest::Ratio`.
///
/// `f64::INFINITY` ratios (degenerate DR = 0 case with positive
/// scenarios) always Fail — the test can't certify exclusion when the
/// denominator is unstable.
pub fn evaluate_ratio_test(
    scenario_reserves: &[f64],
    dr: f64,
    threshold: f64,
) -> ActuarialResult<(ExclusionRatioResult, ExclusionTestOutcome)> {
    if !threshold.is_finite() {
        return Err(ActuarialError::FlexibleProduct(format!(
            "Exclusion ratio test threshold must be finite (got {threshold})"
        )));
    }
    let result = compute_exclusion_ratio(scenario_reserves, dr)?;
    let outcome = if result.ratio.is_finite() && result.ratio < threshold {
        ExclusionTestOutcome::Pass
    } else {
        ExclusionTestOutcome::Fail
    };
    Ok((result, outcome))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_test_empty_scenarios_errors() {
        let err = compute_exclusion_ratio(&[], 1000.0).unwrap_err();
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn ratio_test_single_scenario_equal_to_dr_passes() {
        // ratio = 0 < 4.5% → Pass.
        let (result, outcome) = evaluate_ratio_test(&[1000.0], 1000.0, 0.045).unwrap();
        assert_eq!(result.ratio, 0.0);
        assert_eq!(outcome, ExclusionTestOutcome::Pass);
    }

    #[test]
    fn ratio_test_passes_at_3_percent() {
        // worst = 1030, dr = 1000 → ratio = 0.030 < 0.045 → Pass.
        let scenarios = vec![950.0, 1010.0, 1030.0, 980.0];
        let (result, outcome) = evaluate_ratio_test(&scenarios, 1000.0, 0.045).unwrap();
        assert!((result.ratio - 0.030).abs() < 1e-12);
        assert_eq!(outcome, ExclusionTestOutcome::Pass);
    }

    #[test]
    fn ratio_test_fails_at_5_percent() {
        // worst = 1050, dr = 1000 → ratio = 0.050 ≥ 0.045 → Fail.
        let scenarios = vec![950.0, 1010.0, 1050.0, 980.0];
        let (result, outcome) = evaluate_ratio_test(&scenarios, 1000.0, 0.045).unwrap();
        assert!((result.ratio - 0.050).abs() < 1e-12);
        assert_eq!(outcome, ExclusionTestOutcome::Fail);
    }

    #[test]
    fn ratio_test_boundary_at_threshold_fails() {
        // ratio == threshold → Fail (strict less-than). VM-20 reads the
        // 4.5% as a strict bound; tied values trigger SR.
        let (_, outcome) = evaluate_ratio_test(&[1045.0], 1000.0, 0.045).unwrap();
        assert_eq!(outcome, ExclusionTestOutcome::Fail);
    }

    #[test]
    fn ratio_test_negative_ratio_passes() {
        // All scenarios below DR → worst < DR → ratio < 0 < threshold → Pass.
        let scenarios = vec![900.0, 950.0, 800.0];
        let (result, outcome) = evaluate_ratio_test(&scenarios, 1000.0, 0.045).unwrap();
        assert!(result.ratio < 0.0);
        assert_eq!(outcome, ExclusionTestOutcome::Pass);
    }

    #[test]
    fn ratio_test_zero_dr_with_positive_scenario_fails() {
        // Degenerate: DR = 0 with positive scenarios → ratio = ∞ → Fail.
        let (result, outcome) = evaluate_ratio_test(&[100.0], 0.0, 0.045).unwrap();
        assert!(result.ratio.is_infinite());
        assert_eq!(outcome, ExclusionTestOutcome::Fail);
    }

    #[test]
    fn ratio_test_zero_dr_with_zero_scenario_passes() {
        // Degenerate: DR = 0 and worst = 0 → ratio = 0 → Pass.
        let (result, outcome) = evaluate_ratio_test(&[0.0, 0.0, 0.0], 0.0, 0.045).unwrap();
        assert_eq!(result.ratio, 0.0);
        assert_eq!(outcome, ExclusionTestOutcome::Pass);
    }

    #[test]
    fn ratio_test_canonical_16_airg_scenarios() {
        // VM-20 SR's canonical scale. Worst-case scenario 5% above DR
        // → just barely fails at 4.5% threshold.
        let mut scenarios: Vec<f64> = (1..=16).map(|i| 950.0 + 5.0 * (i as f64)).collect();
        scenarios[15] = 1050.0; // explicit worst
        let (result, outcome) = evaluate_ratio_test(&scenarios, 1000.0, 0.045).unwrap();
        assert!((result.ratio - 0.05).abs() < 1e-12);
        assert_eq!(outcome, ExclusionTestOutcome::Fail);
    }

    #[test]
    fn ratio_test_higher_threshold_passes_more_cases() {
        // Same data, looser threshold → Pass.
        let scenarios = vec![950.0, 1010.0, 1050.0, 980.0];
        let (_, fail_at_4_5) = evaluate_ratio_test(&scenarios, 1000.0, 0.045).unwrap();
        let (_, pass_at_6) = evaluate_ratio_test(&scenarios, 1000.0, 0.06).unwrap();
        assert_eq!(fail_at_4_5, ExclusionTestOutcome::Fail);
        assert_eq!(pass_at_6, ExclusionTestOutcome::Pass);
    }

    #[test]
    fn ratio_test_result_round_trips_through_serde() {
        let result = ExclusionRatioResult {
            worst_scenario_reserve: 1050.0,
            dr: 1000.0,
            ratio: 0.05,
        };
        let json = serde_json::to_string(&result).unwrap();
        let parsed: ExclusionRatioResult = serde_json::from_str(&json).unwrap();
        assert_eq!(result, parsed);
    }

    #[test]
    fn vm20_sert_ratio_uses_signed_max_and_pv_benefits_denominator() {
        // Negative unfloored ADRs: a = -500, other ADRs = [-800, -200, -600] → signed max b = -200.
        // c = 10_000 → ratio = (-200 - (-500)) / 10_000 = 300 / 10_000 = 0.03 < 0.06 → Pass.
        let (res, out) =
            compute_vm20_sert_ratio(-500.0, &[-800.0, -200.0, -600.0], 10_000.0, 0.06).unwrap();
        assert!((res.worst_other_adr - (-200.0)).abs() < 1e-12);
        assert!((res.ratio - 0.03).abs() < 1e-12);
        assert_eq!(out, ExclusionTestOutcome::Pass);

        // Strict < 0.06 boundary: ratio == 0.06 must Fail.
        let (res_eq, out_eq) =
            compute_vm20_sert_ratio(1_000.0, &[1_600.0], 10_000.0, 0.06).unwrap();
        assert!((res_eq.ratio - 0.06).abs() < 1e-12);
        assert_eq!(out_eq, ExclusionTestOutcome::Fail);

        // Non-positive c fails safely with ratio = +inf.
        let (res_zero, out_zero) = compute_vm20_sert_ratio(100.0, &[90.0], 0.0, 0.06).unwrap();
        assert!(res_zero.ratio.is_infinite());
        assert_eq!(out_zero, ExclusionTestOutcome::Fail);
    }

    #[test]
    fn exclusion_and_sert_reject_non_finite_inputs() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(compute_vm20_sert_ratio(bad, &[100.0], 10_000.0, 0.06).is_err());
            assert!(compute_vm20_sert_ratio(100.0, &[90.0, bad, 110.0], 10_000.0, 0.06).is_err());
            assert!(compute_vm20_sert_ratio(100.0, &[90.0], bad, 0.06).is_err());
            assert!(compute_vm20_sert_ratio(100.0, &[90.0], 10_000.0, bad).is_err());

            assert!(compute_exclusion_ratio(&[950.0, bad, 1010.0], 1000.0).is_err());
            assert!(compute_exclusion_ratio(&[950.0, 1010.0], bad).is_err());
            assert!(evaluate_ratio_test(&[950.0, 1010.0], 1000.0, bad).is_err());
        }
    }
}
