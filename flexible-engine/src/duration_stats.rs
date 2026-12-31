//! **stochastic-liability-duration PR-1** — running statistics and the
//! convergence rule (pure math).
//!
//! Reinvestment duration targeting reads one block liability duration. The
//! stochastic value is the mean Macaulay duration across inner-loop scenarios,
//! evaluated scenario by scenario until the running mean has converged
//! (spec `scope.md`). This module owns the statistics of that loop and nothing
//! else: it never sees a policy, a scenario or an engine (REQ-106). The ALM
//! seam (PR-2) folds one block duration per scenario into [`RunningDuration`]
//! and asks [`ConvergenceRule::should_stop`] after each.
//!
//! ```text
//! for s = 1, 2, ...
//!     D[s]    = block Macaulay duration under scenario s
//!     mean[s] = running mean of D[1..s]
//!     se[s]   = sample-sd(D[1..s]) / √s
//!     stop when s ≥ min_scenarios and se[s] ≤ tolerance, or s = max_scenarios
//! ```
//!
//! The running mean and variance use Welford's update, so no observation
//! vector is stored (NFR-002). The standard error is `None` below two
//! observations rather than zero or NaN (REQ-102); `min_scenarios ≥ 2` is
//! enforced by validation so the stop rule never evaluates a missing one.
//!
//! **stochastic-effective-duration PR-1** adds the second statistic the same
//! pass reports: [`central_difference_duration`], the estimator behind the
//! **par-shift effective duration**, and the [`EffectiveDurationConfig`] that
//! sizes its shift. The estimator is deliberately named for the estimator and
//! not for the metric — it sees three present values and cannot know what was
//! shifted to produce them. The ALM pass owns that meaning: it shifts the
//! scenario's **par** yield curve at constant credit spread, which is why the
//! config field is `par_shift_bp` and not `shock_bp` (a parallel par shift is
//! not a parallel spot shift once the curve is bootstrapped). Neither type
//! participates in the stop rule: the Macaulay mean alone decides when the
//! pass ends, so reporting the effective statistic cannot move the value the
//! run writes back.

pub use actuarial_math::interest::KeyRateMethod;
use serde::{Deserialize, Serialize};

/// Running mean and sample variance of the per-scenario block durations.
///
/// Welford's algorithm: three `f64` and a count, updated one observation at a
/// time. Durations are in years.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RunningDuration {
    n: u32,
    mean: f64,
    m2: f64,
}

impl RunningDuration {
    /// Fold one per-scenario block duration in.
    pub fn fold(&mut self, duration: f64) {
        self.n += 1;
        let delta = duration - self.mean;
        self.mean += delta / f64::from(self.n);
        self.m2 += delta * (duration - self.mean);
    }

    /// Number of observations folded so far.
    pub fn count(&self) -> u32 {
        self.n
    }

    /// Running mean; `None` before the first observation.
    pub fn mean(&self) -> Option<f64> {
        (self.n > 0).then_some(self.mean)
    }

    /// Unbiased sample variance; `None` below two observations.
    pub fn sample_variance(&self) -> Option<f64> {
        (self.n >= 2).then(|| self.m2 / f64::from(self.n - 1))
    }

    /// Standard error of the running mean, `√(variance / n)`; `None` below
    /// two observations (REQ-102).
    pub fn standard_error(&self) -> Option<f64> {
        self.sample_variance()
            .map(|var| (var / f64::from(self.n)).sqrt())
    }
}

/// When to stop consuming scenarios (spec `design.md` §1.4).
///
/// Stop when either
/// - (a) `count ≥ min_scenarios` and `standard_error ≤ tolerance_years`
///   (boundary inclusive) — the mean has **converged**; or
/// - (b) `count ≥ max_scenarios` — the budget is spent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConvergenceRule {
    /// Standard-error tolerance in years.
    pub tolerance_years: f64,
    /// Scenarios to observe before the tolerance test may stop the pass.
    pub min_scenarios: u32,
    /// Scenarios after which the pass stops regardless.
    pub max_scenarios: u32,
}

impl ConvergenceRule {
    /// Reject a rule that cannot behave (REQ-104): `min_scenarios < 2` (no
    /// standard error exists), `min_scenarios > max_scenarios`, or a
    /// non-finite or non-positive tolerance. The message names the field.
    pub fn validate(&self) -> Result<(), String> {
        if self.min_scenarios < 2 {
            return Err(format!(
                "min_scenarios must be at least 2 (got {}): a standard error needs two observations",
                self.min_scenarios
            ));
        }
        if self.min_scenarios > self.max_scenarios {
            return Err(format!(
                "min_scenarios ({}) exceeds max_scenarios ({})",
                self.min_scenarios, self.max_scenarios
            ));
        }
        if !self.tolerance_years.is_finite() || self.tolerance_years <= 0.0 {
            return Err(format!(
                "tolerance_years must be finite and positive (got {})",
                self.tolerance_years
            ));
        }
        Ok(())
    }

    /// Clause (a): converged within tolerance after at least `min_scenarios`.
    pub fn converged(&self, run: &RunningDuration) -> bool {
        run.count() >= self.min_scenarios
            && run
                .standard_error()
                .is_some_and(|se| se <= self.tolerance_years)
    }

    /// Whether the pass should stop after the observations folded so far
    /// (REQ-103): clause (a) or clause (b).
    pub fn should_stop(&self, run: &RunningDuration) -> bool {
        self.converged(run) || run.count() >= self.max_scenarios
    }
}

/// Result of a convergence pass (REQ-105).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StochasticDurationOutcome {
    /// Running mean at the stop, in years.
    pub mean: f64,
    /// Standard error at the stop; `None` if the pass ended on a single
    /// observation (only possible when the input ran out).
    pub standard_error: Option<f64>,
    /// Observations folded before stopping.
    pub scenarios_used: u32,
    /// `true` iff the rule stopped under clause (a) — the tolerance was met.
    /// `false` when the budget ran out or the input was exhausted first.
    pub converged: bool,
}

/// Fold per-scenario durations from `durations` until `rule` says stop or the
/// input is exhausted. `None` when there was nothing to fold.
///
/// The caller is responsible for the order and for producing each duration
/// lazily, so stopping early saves the remaining scenarios' work (REQ-204).
pub fn run_to_stop(
    durations: impl IntoIterator<Item = f64>,
    rule: &ConvergenceRule,
) -> Option<StochasticDurationOutcome> {
    let mut run = RunningDuration::default();
    let mut converged = false;
    for d in durations {
        run.fold(d);
        if rule.should_stop(&run) {
            converged = rule.converged(&run);
            break;
        }
    }
    Some(StochasticDurationOutcome {
        mean: run.mean()?,
        standard_error: run.standard_error(),
        scenarios_used: run.count(),
        converged,
    })
}

// ── stochastic-effective-duration PR-1: the par-shift effective duration ──

/// Central-difference estimate of `−(1/PV)·dPV/dy` from three present values
/// of the same cash flows, in years (REQ-401):
///
/// ```text
/// (pv_rates_down − pv_rates_up) / (2 · dy · pv_base)
/// ```
///
/// `pv_rates_down` and `pv_rates_up` are the present value with the underlying
/// **rates** shifted down and up by `dy`. The PV moves the other way, which is
/// why neither is called `pv_down`: a reader who takes "down" for the direction
/// of the value reads the sign of the whole statistic backwards.
///
/// Named for the estimator rather than for the metric, because the function
/// sees three numbers and cannot know what was shifted to produce them — that
/// meaning belongs to the caller. In this workspace the caller is the ALM
/// duration pass, which shifts the scenario's par yield curve at constant
/// credit spread and calls the result the *par-shift effective duration*.
/// Applied to a different shift it is a different metric with the same
/// arithmetic, which is exactly why the name stops at the arithmetic.
///
/// The legs are symmetric, so the estimate carries `O(dy²)` truncation and no
/// first-order bias: on a flat curve with fixed cash flows it reproduces the
/// modified duration `macaulay / (1 + y)` to that order.
///
/// `None` rather than a sentinel whenever the ratio would be meaningless
/// (REQ-402): a non-positive or non-finite `pv_base` (the duration of a
/// net-asset or empty position is undefined — the same rule the ALM caller
/// already applies to its PV weights), a non-positive or non-finite `dy`, a
/// non-finite leg, or a non-finite result — finite inputs can still overflow
/// the difference.
pub fn central_difference_duration(
    pv_rates_down: f64,
    pv_rates_up: f64,
    pv_base: f64,
    dy: f64,
) -> Option<f64> {
    if !pv_base.is_finite() || pv_base <= 0.0 {
        return None;
    }
    if !dy.is_finite() || dy <= 0.0 {
        return None;
    }
    if !pv_rates_down.is_finite() || !pv_rates_up.is_finite() {
        return None;
    }
    let duration = (pv_rates_down - pv_rates_up) / (2.0 * dy * pv_base);
    duration.is_finite().then_some(duration)
}

/// The parallel par-curve shift the effective-duration leg applies (REQ-404).
///
/// One number, because the leg reuses the parent stochastic block's tolerance,
/// scenario bounds and handover month: both statistics are durations in years
/// measured over the same scenarios, and a second copy could only ever be set
/// to the same values or to values the pass cannot honour.
///
/// The field is named for the curve it shifts. The scenario's `yield_curve`
/// holds **par** yields and the discount curve is bootstrapped from them, so
/// the shift lands upstream of the bootstrap and a parallel par shift is not a
/// parallel spot shift — on a sloped curve the induced spot shift is uneven and
/// exceeds `dy` at the long end. A spot-shift variant gets its own field rather
/// than re-interpreting this one.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectiveDurationConfig {
    /// Parallel shift of every par tenor, in basis points, applied both ways at
    /// constant credit spread.
    pub par_shift_bp: f64,
}

/// The single-tenor par shift the key-rate leg applies (spec `key-rate-duration`
/// REQ-521).
///
/// One number, and no tenor list: the tenors are the nodes the scenario's own
/// curve carries. A key rate the curve does not carry cannot be shocked, and one
/// it does carry must be — a configured subset would leave the vector a hole
/// that `Σ Dur_k ≈ Dur_parallel` absorbs silently instead of failing (D-2).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyRateConfig {
    /// Shift applied to one par tenor at a time, in basis points, both ways.
    pub shift_bp: f64,
    /// Computation method (`bump_and_revalue` default, or `ad_single_pass`).
    #[serde(default)]
    pub method: KeyRateMethod,
}

impl KeyRateConfig {
    /// Construct a `BumpAndRevalue` key-rate config with the given shift in bps.
    pub const fn bump_and_revalue(shift_bp: f64) -> Self {
        Self {
            shift_bp,
            method: KeyRateMethod::BumpAndRevalue,
        }
    }

    /// Construct an `AdSinglePass` key-rate config with the given fallback shift in bps.
    pub const fn ad_single_pass(shift_bp: f64) -> Self {
        Self {
            shift_bp,
            method: KeyRateMethod::AdSinglePass,
        }
    }

    /// The shift in decimal rate units.
    pub fn dy(&self) -> f64 {
        self.shift_bp / 10_000.0
    }

    /// Same bounds as the parallel shift, for the same reason: past a few
    /// hundred basis points a symmetric difference stops estimating a
    /// derivative.
    pub fn validate(&self) -> Result<(), String> {
        if !self.shift_bp.is_finite() || self.shift_bp <= 0.0 {
            return Err(format!(
                "shift_bp must be finite and positive (got {})",
                self.shift_bp
            ));
        }
        if self.shift_bp > MAX_PAR_SHIFT_BP {
            return Err(format!(
                "shift_bp must not exceed {MAX_PAR_SHIFT_BP} (got {}): a shift that \
                 large is a stress test, not a derivative estimate",
                self.shift_bp
            ));
        }
        Ok(())
    }
}

/// Largest par shift the validator accepts, in basis points. Past a few hundred
/// bp the symmetric difference stops estimating a derivative and starts being a
/// stress test — a different metric that deserves a different name, not this
/// one with a bigger number in it.
const MAX_PAR_SHIFT_BP: f64 = 500.0;

impl EffectiveDurationConfig {
    /// The shift in decimal rate units — the `dy` of
    /// [`central_difference_duration`]. 10 bp ⇒ `0.001`.
    pub fn dy(&self) -> f64 {
        self.par_shift_bp / 10_000.0
    }

    /// Reject a shift that cannot behave (REQ-404). The message names the
    /// field.
    pub fn validate(&self) -> Result<(), String> {
        if !self.par_shift_bp.is_finite() || self.par_shift_bp <= 0.0 {
            return Err(format!(
                "par_shift_bp must be finite and positive (got {})",
                self.par_shift_bp
            ));
        }
        if self.par_shift_bp > MAX_PAR_SHIFT_BP {
            return Err(format!(
                "par_shift_bp must not exceed {MAX_PAR_SHIFT_BP} (got {}): a shift that \
                 large is a stress test, not a derivative estimate",
                self.par_shift_bp
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEQ: [f64; 7] = [8.13, 7.92, 8.41, 8.05, 7.77, 8.22, 8.09];

    fn two_pass(xs: &[f64]) -> (f64, f64) {
        let n = xs.len() as f64;
        let mean = xs.iter().sum::<f64>() / n;
        let var = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
        (mean, var)
    }

    fn rel_close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-12 * b.abs().max(1.0)
    }

    /// REQ-101: Welford reproduces the two-pass mean and sample variance.
    #[test]
    fn welford_matches_two_pass() {
        let mut run = RunningDuration::default();
        for (i, d) in SEQ.iter().enumerate() {
            run.fold(*d);
            assert_eq!(run.count(), i as u32 + 1);
            let (mean, var) = two_pass(&SEQ[..=i]);
            assert!(rel_close(run.mean().unwrap(), mean), "mean at n={}", i + 1);
            if i >= 1 {
                assert!(
                    rel_close(run.sample_variance().unwrap(), var),
                    "var at n={}",
                    i + 1
                );
                assert!(rel_close(
                    run.standard_error().unwrap(),
                    (var / (i as f64 + 1.0)).sqrt()
                ));
            }
        }
    }

    /// REQ-102: no standard error (or variance) below two observations, and
    /// no mean before the first.
    #[test]
    fn standard_error_is_none_below_two_observations() {
        let mut run = RunningDuration::default();
        assert_eq!(run.count(), 0);
        assert_eq!(run.mean(), None);
        assert_eq!(run.sample_variance(), None);
        assert_eq!(run.standard_error(), None);
        run.fold(8.0);
        assert_eq!(run.mean(), Some(8.0));
        assert_eq!(run.sample_variance(), None);
        assert_eq!(run.standard_error(), None);
        run.fold(8.0);
        assert_eq!(run.standard_error(), Some(0.0));
    }

    fn run_with(durations: &[f64]) -> RunningDuration {
        let mut run = RunningDuration::default();
        for d in durations {
            run.fold(*d);
        }
        run
    }

    /// REQ-103 truth table. Two observations 8.0 / 8.2 give se = 0.1 exactly
    /// enough for the boundary case (sd = 0.1414…, / √2 = 0.1).
    #[test]
    fn should_stop_truth_table() {
        let rule = ConvergenceRule {
            tolerance_years: 0.1,
            min_scenarios: 3,
            max_scenarios: 4,
        };
        // Below min with a tiny SE: continue.
        let run = run_with(&[8.0, 8.0]);
        assert_eq!(run.standard_error(), Some(0.0));
        assert!(!rule.should_stop(&run));
        // At min with SE above tolerance: continue.
        let run = run_with(&[7.0, 8.0, 9.0]);
        assert!(run.standard_error().unwrap() > 0.1);
        assert!(!rule.should_stop(&run));
        // At min with SE exactly at tolerance: stop (boundary inclusive).
        let run = run_with(&[8.0, 8.2, 8.1]);
        let se = run.standard_error().unwrap();
        let at_tol = ConvergenceRule {
            tolerance_years: se,
            ..rule
        };
        assert!(at_tol.should_stop(&run));
        assert!(at_tol.converged(&run));
        // At max with SE above tolerance: stop, not converged.
        let run = run_with(&[7.0, 8.0, 9.0, 10.0]);
        assert!(run.standard_error().unwrap() > 0.1);
        assert!(rule.should_stop(&run));
        assert!(!rule.converged(&run));
    }

    /// REQ-104: one rejection per condition, each naming the field.
    #[test]
    fn validate_rejects_min_below_two() {
        let err = ConvergenceRule {
            tolerance_years: 0.05,
            min_scenarios: 1,
            max_scenarios: 10,
        }
        .validate()
        .unwrap_err();
        assert!(err.contains("min_scenarios"), "{err}");
    }

    #[test]
    fn validate_rejects_min_above_max() {
        let err = ConvergenceRule {
            tolerance_years: 0.05,
            min_scenarios: 11,
            max_scenarios: 10,
        }
        .validate()
        .unwrap_err();
        assert!(err.contains("max_scenarios"), "{err}");
    }

    #[test]
    fn validate_rejects_bad_tolerance() {
        for tol in [0.0, -0.1, f64::NAN, f64::INFINITY] {
            let err = ConvergenceRule {
                tolerance_years: tol,
                min_scenarios: 2,
                max_scenarios: 10,
            }
            .validate()
            .unwrap_err();
            assert!(err.contains("tolerance_years"), "{err}");
        }
    }

    #[test]
    fn validate_accepts_a_sane_rule() {
        assert!(
            ConvergenceRule {
                tolerance_years: 0.05,
                min_scenarios: 10,
                max_scenarios: 200,
            }
            .validate()
            .is_ok()
        );
    }

    /// REQ-105: a converging sequence stops early with `converged = true`; a
    /// non-converging one runs to `max` with `converged = false`.
    #[test]
    fn outcome_reports_convergence_and_scenarios_used() {
        let rule = ConvergenceRule {
            tolerance_years: 0.05,
            min_scenarios: 2,
            max_scenarios: 6,
        };
        // Constant after the first two: se = 0 at n = 2 ⇒ stop at 2.
        let out = run_to_stop([8.0, 8.0, 9.0, 9.0, 9.0, 9.0], &rule).unwrap();
        assert!(out.converged);
        assert_eq!(out.scenarios_used, 2);
        assert!(out.scenarios_used < rule.max_scenarios);
        assert_eq!(out.mean, 8.0);
        assert_eq!(out.standard_error, Some(0.0));

        // Alternating ±1: se never reaches 0.05 within 6 ⇒ runs to max.
        let out = run_to_stop([7.0, 9.0, 7.0, 9.0, 7.0, 9.0, 7.0, 9.0], &rule).unwrap();
        assert!(!out.converged);
        assert_eq!(out.scenarios_used, rule.max_scenarios);
        assert_eq!(out.mean, 8.0);
    }

    #[test]
    fn run_to_stop_consumes_lazily_and_handles_short_input() {
        let rule = ConvergenceRule {
            tolerance_years: 0.05,
            min_scenarios: 2,
            max_scenarios: 100,
        };
        // Stops at 2 and pulls nothing further from the iterator (REQ-204 shape).
        let mut pulled = 0;
        let src = std::iter::repeat(8.0).inspect(|_| pulled += 1);
        let out = run_to_stop(src, &rule).unwrap();
        assert_eq!(out.scenarios_used, 2);
        assert_eq!(pulled, 2);

        // Exhausted before either clause: not converged, count is what was seen.
        let out = run_to_stop([8.0], &rule).unwrap();
        assert!(!out.converged);
        assert_eq!(out.scenarios_used, 1);
        assert_eq!(out.standard_error, None);

        assert_eq!(run_to_stop(std::iter::empty(), &rule), None);
    }
    // ── stochastic-effective-duration PR-1 ──

    /// REQ-401: the estimator is `(down − up) / (2·dy·base)` and nothing else.
    #[test]
    fn central_difference_matches_hand_computation() {
        // 101.5 − 98.5 = 3.0; 2 · 0.001 · 100.0 = 0.2; 3.0 / 0.2 = 15.0.
        let d = central_difference_duration(101.5, 98.5, 100.0, 0.001).unwrap();
        assert!(rel_close(d, 15.0), "{d}");
        // Rates up, PV down: a net-outgo liability gives a positive duration.
        assert!(d > 0.0);
        // Symmetric legs about the base: the base cancels out of the numerator,
        // so an equal-and-opposite pair is the sign test, not a magnitude one.
        let flipped = central_difference_duration(98.5, 101.5, 100.0, 0.001).unwrap();
        assert!(rel_close(flipped, -15.0), "{flipped}");
    }

    /// REQ-402: `None`, never a sentinel, whenever the ratio is meaningless.
    #[test]
    fn central_difference_rejects_a_degenerate_base() {
        for base in [0.0, -100.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                central_difference_duration(101.5, 98.5, base, 0.001),
                None,
                "pv_base {base}"
            );
        }
    }

    #[test]
    fn central_difference_rejects_a_degenerate_shift() {
        for dy in [0.0, -0.001, f64::NAN, f64::INFINITY] {
            assert_eq!(
                central_difference_duration(101.5, 98.5, 100.0, dy),
                None,
                "dy {dy}"
            );
        }
    }

    #[test]
    fn central_difference_rejects_a_non_finite_leg() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(central_difference_duration(bad, 98.5, 100.0, 0.001), None);
            assert_eq!(central_difference_duration(101.5, bad, 100.0, 0.001), None);
        }
    }

    /// Finite inputs can still overflow the difference; the result is checked
    /// too, not just the inputs.
    #[test]
    fn central_difference_rejects_a_non_finite_result() {
        assert_eq!(
            central_difference_duration(f64::MAX, -f64::MAX, 1.0, 0.001),
            None
        );
    }

    /// REQ-403: on a flat curve with fixed cash flows the estimator is the
    /// modified duration `macaulay / (1 + y)`, up to the `O(dy²)` truncation of
    /// a central difference. Growing `dy` tenfold grows the gap a hundredfold —
    /// that ratio is what pins the error term as second order rather than
    /// merely small.
    #[test]
    fn flat_curve_estimate_is_modified_duration_to_second_order() {
        const CFS: [(f64, f64); 5] = [
            (1.0, 100.0),
            (2.0, 100.0),
            (3.0, 100.0),
            (4.0, 100.0),
            (5.0, 100.0),
        ];
        let pv = |y: f64| {
            CFS.iter()
                .map(|&(t, cf)| cf * (1.0 + y).powf(-t))
                .sum::<f64>()
        };
        let y: f64 = 0.04;
        let macaulay = CFS
            .iter()
            .map(|&(t, cf)| t * cf * (1.0 + y).powf(-t))
            .sum::<f64>()
            / pv(y);
        let modified = macaulay / (1.0 + y);

        let gap = |dy: f64| {
            (central_difference_duration(pv(y - dy), pv(y + dy), pv(y), dy).unwrap() - modified)
                .abs()
        };
        let fine = gap(0.001);
        let coarse = gap(0.01);
        assert!(fine < 2e-5, "gap at 10 bp was {fine}");
        let ratio = coarse / fine;
        assert!((ratio - 100.0).abs() < 1.0, "gap ratio was {ratio}");
    }

    /// REQ-404: one rejection per condition, each naming the field.
    #[test]
    fn config_rejects_a_non_positive_or_non_finite_shift() {
        for bp in [0.0, -10.0, f64::NAN, f64::INFINITY] {
            let err = EffectiveDurationConfig { par_shift_bp: bp }
                .validate()
                .unwrap_err();
            assert!(err.contains("par_shift_bp"), "{err}");
        }
    }

    #[test]
    fn config_rejects_a_shift_past_the_cap() {
        let err = EffectiveDurationConfig {
            par_shift_bp: MAX_PAR_SHIFT_BP + 1.0,
        }
        .validate()
        .unwrap_err();
        assert!(err.contains("par_shift_bp"), "{err}");
    }

    #[test]
    fn config_accepts_the_default_ten_basis_points() {
        let cfg = EffectiveDurationConfig { par_shift_bp: 10.0 };
        assert!(cfg.validate().is_ok());
        assert!(rel_close(cfg.dy(), 0.001), "{}", cfg.dy());
    }
    /// REQ-521: the key-rate shift validates on the same bounds as the parallel
    /// one, and 10 bp resolves to the same dy.
    #[test]
    fn key_rate_config_validates_its_shift() {
        for bp in [0.0, -10.0, f64::NAN, f64::INFINITY, MAX_PAR_SHIFT_BP + 1.0] {
            let err = KeyRateConfig::bump_and_revalue(bp).validate().unwrap_err();
            assert!(err.contains("shift_bp"), "{err}");
        }
        let cfg = KeyRateConfig::bump_and_revalue(10.0);
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.method, KeyRateMethod::BumpAndRevalue);
        assert!(rel_close(cfg.dy(), 0.001), "{}", cfg.dy());
        assert_eq!(
            cfg.dy(),
            EffectiveDurationConfig { par_shift_bp: 10.0 }.dy()
        );
        let parsed: KeyRateConfig = serde_json::from_str(r#"{"shift_bp": 5.0}"#).unwrap();
        assert_eq!(parsed.method, KeyRateMethod::BumpAndRevalue);
        let parsed_ad: KeyRateConfig =
            serde_json::from_str(r#"{"shift_bp": 5.0, "method": "ad_single_pass"}"#).unwrap();
        assert_eq!(parsed_ad.method, KeyRateMethod::AdSinglePass);
    }
}
