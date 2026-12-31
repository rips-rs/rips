//! Optimal-transport (1D Wasserstein) distributionally robust risk measures
//! and scenario-distribution drift metrics (`#444`).
//!
//! Every stochastic reserve or capital figure (AG 43 CTE70, VM-20 SR,
//! `run-scenarios` outer fans) comes from a finite empirical scenario
//! distribution subject to model and sampling error. Rather than applying an
//! ad-hoc percentage margin, 1D optimal transport yields exact closed-form
//! worst-case tail risk over a Wasserstein ball
//! $B_\varepsilon^p(\hat{P}_n) = \{ Q : W_p(Q, \hat{P}_n) \le \varepsilon \}$
//! and exact distances between two scenario sets or inforce vintages.
//!
//! # Exact Closed-Form Identities Implemented
//!
//! - **1D $p$-Wasserstein distance ($p \in \{1, 2\}$):**
//!   $$W_p(P, Q) = \left( \int_0^1 |F_P^{-1}(u) - F_Q^{-1}(u)|^p \, du \right)^{1/p}$$
//!   evaluated exactly for equal-size, unequal-size, and weighted empirical
//!   distributions via quantile-mass sweeping in $O(n \log n + m \log m)$.
//! - **Distributionally robust CTE / CVaR (Esfahani & Kuhn 2018; Blanchet & Murthy 2019):**
//!   $$\sup_{W_p(Q, \hat{P}_n) \le \varepsilon} \mathrm{CTE}_\alpha(Q)
//!   = \mathrm{CTE}_\alpha(\hat{P}_n) + \frac{\varepsilon}{(1 - \alpha)^{1/p}}$$
//! - **Distributionally robust VaR:** unique $t^* \ge F_{\hat{P}_n}^{-1}(\alpha^+)$
//!   solving $\int_\alpha^1 (t^* - F_{\hat{P}_n}^{-1}(u))_+^p \, du = \varepsilon^p$,
//!   solved in closed form across the sorted upper-tail atoms (piecewise linear
//!   for $W_1$, shifted-mean quadratic for $W_2$ to avoid floating-point
//!   cancellation on billion-dollar portfolios).

use serde::{Deserialize, Serialize};

use crate::error::{ActuarialError, ActuarialResult};

const MASS_EPS: f64 = 1e-14;

/// Order $p$ of the 1D Wasserstein metric ($W_1$ or $W_2$).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WassersteinOrder {
    /// 1-Wasserstein (Earth Mover's Distance): linear dollar transport budget.
    #[default]
    W1,
    /// 2-Wasserstein: root-mean-square quantile transport budget.
    W2,
}

/// Result of a distributionally robust CTE or VaR evaluation at a single
/// Wasserstein model-risk budget `epsilon`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RobustTailResult {
    /// Confidence level $\alpha \in (0, 1)$ (e.g. `0.70` for CTE70).
    pub level: f64,
    /// Wasserstein ambiguity radius $\varepsilon \ge 0$ (same units as samples).
    pub epsilon: f64,
    /// Metric order ($W_1$ or $W_2$).
    pub order: WassersteinOrder,
    /// Empirical tail risk at $\varepsilon = 0$.
    pub base_value: f64,
    /// Worst-case tail risk over the Wasserstein ball of radius `epsilon`.
    pub robust_value: f64,
    /// Model-risk capital add-on (`robust_value - base_value`).
    pub model_risk_addon: f64,
}

/// Summary of optimal-transport distribution drift between two empirical
/// scenario sets (e.g. baseline vs. re-calibrated scenario fan or vintage).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DistributionDriftSummary {
    /// Exact 1-Wasserstein distance $W_1(P, Q)$.
    pub w1: f64,
    /// Exact 2-Wasserstein distance $W_2(P, Q)$.
    pub w2: f64,
    /// Difference in empirical means (`mean(Q) - mean(P)`).
    pub mean_shift: f64,
    /// Difference in population standard deviations (`std(Q) - std(P)`).
    pub std_shift: f64,
    /// Difference in empirical CTE(70) (`cte70(Q) - cte70(P)`).
    pub cte70_shift: f64,
    /// Sample count in distribution `P` (baseline).
    pub n_baseline: usize,
    /// Sample count in distribution `Q` (candidate).
    pub n_candidate: usize,
}

/// Exact 1-Wasserstein (Earth Mover's) distance $W_1(P, Q)$ between two
/// unweighted 1D empirical distributions. Works for equal or unequal sample
/// sizes in $O(n \log n + m \log m)$.
pub fn wasserstein_1d(samples_a: &[f64], samples_b: &[f64]) -> ActuarialResult<f64> {
    wasserstein_unweighted_1d(samples_a, samples_b, WassersteinOrder::W1)
}

/// Exact 2-Wasserstein distance $W_2(P, Q)$ between two unweighted 1D empirical
/// distributions. Works for equal or unequal sample sizes in
/// $O(n \log n + m \log m)$.
pub fn wasserstein_2_1d(samples_a: &[f64], samples_b: &[f64]) -> ActuarialResult<f64> {
    wasserstein_unweighted_1d(samples_a, samples_b, WassersteinOrder::W2)
}

/// Exact $p$-Wasserstein distance ($W_1$ or $W_2$) between two unweighted 1D
/// empirical distributions.
pub fn wasserstein_unweighted_1d(
    samples_a: &[f64],
    samples_b: &[f64],
    order: WassersteinOrder,
) -> ActuarialResult<f64> {
    validate_samples(samples_a, "samples_a")?;
    validate_samples(samples_b, "samples_b")?;

    let mut a = samples_a.to_vec();
    let mut b = samples_b.to_vec();
    a.sort_by(f64::total_cmp);
    b.sort_by(f64::total_cmp);

    Ok(wasserstein_sorted_1d(&a, &b, order))
}

fn wasserstein_sorted_1d(a: &[f64], b: &[f64], order: WassersteinOrder) -> f64 {
    if a.len() == b.len() {
        let n = a.len() as f64;
        return match order {
            WassersteinOrder::W1 => a.iter().zip(b).map(|(x, y)| (x - y).abs()).sum::<f64>() / n,
            WassersteinOrder::W2 => {
                let mse = a
                    .iter()
                    .zip(b)
                    .map(|(x, y)| {
                        let d = x - y;
                        d * d
                    })
                    .sum::<f64>()
                    / n;
                mse.sqrt()
            }
        };
    }

    let wa = 1.0 / a.len() as f64;
    let wb = 1.0 / b.len() as f64;
    let (mut i, mut j) = (0usize, 0usize);
    let mut rem_a = wa;
    let mut rem_b = wb;
    let mut acc = 0.0_f64;

    while i < a.len() && j < b.len() {
        let mass = rem_a.min(rem_b);
        let diff = (a[i] - b[j]).abs();
        match order {
            WassersteinOrder::W1 => acc += mass * diff,
            WassersteinOrder::W2 => acc += mass * diff * diff,
        }
        rem_a -= mass;
        rem_b -= mass;
        if rem_a <= MASS_EPS {
            i += 1;
            rem_a = wa;
        }
        if rem_b <= MASS_EPS {
            j += 1;
            rem_b = wb;
        }
    }

    match order {
        WassersteinOrder::W1 => acc,
        WassersteinOrder::W2 => acc.sqrt(),
    }
}

/// Exact $p$-Wasserstein distance ($W_1$ or $W_2$) between two weighted 1D
/// empirical distributions. Non-negative weights are normalized internally to
/// sum to `1.0`.
pub fn wasserstein_weighted_1d(
    samples_a: &[f64],
    weights_a: &[f64],
    samples_b: &[f64],
    weights_b: &[f64],
    order: WassersteinOrder,
) -> ActuarialResult<f64> {
    let atoms_a = normalize_weighted_atoms(samples_a, weights_a, "samples_a", "weights_a")?;
    let atoms_b = normalize_weighted_atoms(samples_b, weights_b, "samples_b", "weights_b")?;
    Ok(sweep_wasserstein_atoms(&atoms_a, &atoms_b, order))
}

/// Compute exact 1D distribution drift diagnostics ($W_1$, $W_2$, mean/std/CTE70
/// shifts) from `baseline` ($P$) to `candidate` ($Q$).
///
/// Sorts `baseline` and `candidate` once each (2 sorts total instead of 6) and
/// reuses the sorted slices across $W_1$, $W_2$, and both $\mathrm{CTE}_{70}$ terms.
pub fn scenario_drift_summary(
    baseline: &[f64],
    candidate: &[f64],
) -> ActuarialResult<DistributionDriftSummary> {
    validate_samples(baseline, "samples_a")?;
    validate_samples(candidate, "samples_b")?;

    let mut sorted_a = baseline.to_vec();
    let mut sorted_b = candidate.to_vec();
    sorted_a.sort_by(f64::total_cmp);
    sorted_b.sort_by(f64::total_cmp);

    let w1 = wasserstein_sorted_1d(&sorted_a, &sorted_b, WassersteinOrder::W1);
    let w2 = wasserstein_sorted_1d(&sorted_a, &sorted_b, WassersteinOrder::W2);
    let (mean_a, std_a) = mean_and_std(baseline);
    let (mean_b, std_b) = mean_and_std(candidate);
    let cte70_a = tail_weighted_mean(&extract_upper_tail_from_sorted(&sorted_a, 0.70));
    let cte70_b = tail_weighted_mean(&extract_upper_tail_from_sorted(&sorted_b, 0.70));

    Ok(DistributionDriftSummary {
        w1,
        w2,
        mean_shift: mean_b - mean_a,
        std_shift: std_b - std_a,
        cte70_shift: cte70_b - cte70_a,
        n_baseline: baseline.len(),
        n_candidate: candidate.len(),
    })
}

/// Exact empirical upper-quantile Value at Risk $F_{\hat{P}_n}^{-1}(\alpha^+)$
/// at confidence level $\alpha \in (0, 1)$.
///
/// Uses direct IEEE-754 quantile-boundary division (`equal_weight_upper_tail_start`)
/// so exact rational boundaries (e.g. `n = 730` at `0.90`, `n = 50_000` at
/// `0.70 / 0.90 / 0.95`) select the exact order statistic with zero cumulative
/// `1.0 / n` floating-point drift.
pub fn empirical_var(samples: &[f64], level: f64) -> ActuarialResult<f64> {
    validate_samples(samples, "samples")?;
    validate_level_open(level)?;
    let tail = extract_upper_tail_equal_weight(samples, level);
    Ok(tail[0].0)
}

/// Exact empirical Conditional Tail Expectation (continuous-quantile Expected
/// Shortfall / Rockafellar-Uryasev CVaR)
/// $\frac{1}{1-\alpha} \int_\alpha^1 F_{\hat{P}_n}^{-1}(u) \, du$ at confidence
/// level $\alpha \in (0, 1)$.
///
/// # Reconciliation with NAIC / VM-20 Discrete Worst-$k$ CTE
///
/// - Whenever $n \cdot \alpha$ is an integer (e.g. $n \in \{10, 50, 100, 1000, 10000, 50000\}$
///   at $\alpha \in \{0.70, 0.90, 0.95\}$, or $n = 730$ at $\alpha = 0.90$), the
///   boundary atom has full mass $1/n$ and this function agrees identically with
///   [`crate::gpvad::aggregate_cte`] and `flexible_engine::aggregation::compute_cte`.
/// - When $n \cdot \alpha$ is non-integer (e.g. $n = 16, \alpha = 0.70$), this
///   function assigns fractional mass $((i^* + 1)/n - \alpha)$ to the boundary
///   order statistic $x_{(i^*)}$ (where $i^* = \lfloor n \alpha \rfloor$) and
///   full mass $1/n$ to the remaining $n - 1 - i^*$ worst scenarios so total
///   tail probability equals $1 - \alpha$ exactly. Fractional boundary weighting
///   is mathematically required for the exact Wasserstein duality add-on
///   $\varepsilon / (1 - \alpha)^{1/p}$ and the tangency inequality
///   $\sup \mathrm{VaR}_\alpha \le \sup \mathrm{CVaR}_\alpha$; statutory NAIC
///   reporting uses the unweighted discrete worst-$\lceil (1-\alpha) n \rceil$
///   average in [`crate::gpvad::aggregate_cte`].
pub fn empirical_cte(samples: &[f64], level: f64) -> ActuarialResult<f64> {
    validate_samples(samples, "samples")?;
    validate_level_open(level)?;
    let tail = extract_upper_tail_equal_weight(samples, level);
    Ok(tail_weighted_mean(&tail))
}

/// Worst-case Conditional Tail Expectation under a 1-Wasserstein model-error
/// budget $\varepsilon \ge 0$:
/// $$\sup_{W_1(Q, \hat{P}_n) \le \varepsilon} \mathrm{CTE}_\alpha(Q)
///   = \mathrm{CTE}_\alpha(\hat{P}_n) + \frac{\varepsilon}{1 - \alpha}$$
pub fn robust_cte(samples: &[f64], level: f64, epsilon: f64) -> ActuarialResult<RobustTailResult> {
    robust_cte_with_order(samples, level, epsilon, WassersteinOrder::W1)
}

/// Worst-case Conditional Tail Expectation under a $W_1$ or $W_2$ Wasserstein
/// model-error budget $\varepsilon \ge 0$.
pub fn robust_cte_with_order(
    samples: &[f64],
    level: f64,
    epsilon: f64,
    order: WassersteinOrder,
) -> ActuarialResult<RobustTailResult> {
    validate_samples(samples, "samples")?;
    validate_level_open(level)?;
    validate_epsilon(epsilon)?;

    let base_value = empirical_cte(samples, level)?;
    let addon = robust_cte_addon(level, epsilon, order);
    Ok(RobustTailResult {
        level,
        epsilon,
        order,
        base_value,
        robust_value: base_value + addon,
        model_risk_addon: addon,
    })
}

/// Exact closed-form Wasserstein add-on to empirical CTE at confidence level
/// `level` $\in (0, 1)$ and budget `epsilon` $\ge 0$:
/// - $W_1$: $\varepsilon / (1 - \alpha)$
/// - $W_2$: $\varepsilon / \sqrt{1 - \alpha}$
#[inline]
pub fn robust_cte_addon(level: f64, epsilon: f64, order: WassersteinOrder) -> f64 {
    let tail_prob = 1.0 - level;
    match order {
        WassersteinOrder::W1 => epsilon / tail_prob,
        WassersteinOrder::W2 => epsilon / tail_prob.sqrt(),
    }
}

/// Worst-case Value at Risk under a 1-Wasserstein model-error budget
/// $\varepsilon \ge 0$: unique $t^* \ge F_{\hat{P}_n}^{-1}(\alpha^+)$ solving
/// $\int_\alpha^1 (t^* - F_{\hat{P}_n}^{-1}(u))_+ \, du = \varepsilon$.
pub fn robust_var(samples: &[f64], level: f64, epsilon: f64) -> ActuarialResult<RobustTailResult> {
    robust_var_with_order(samples, level, epsilon, WassersteinOrder::W1)
}

/// Worst-case Value at Risk under a $W_1$ or $W_2$ Wasserstein model-error
/// budget $\varepsilon \ge 0$, evaluated in exact closed form on the sorted
/// upper-tail quantile atoms.
pub fn robust_var_with_order(
    samples: &[f64],
    level: f64,
    epsilon: f64,
    order: WassersteinOrder,
) -> ActuarialResult<RobustTailResult> {
    validate_samples(samples, "samples")?;
    validate_level_open(level)?;
    validate_epsilon(epsilon)?;

    let tail = extract_upper_tail_equal_weight(samples, level);
    let base_value = tail[0].0;
    if epsilon == 0.0 {
        return Ok(RobustTailResult {
            level,
            epsilon,
            order,
            base_value,
            robust_value: base_value,
            model_risk_addon: 0.0,
        });
    }

    let robust_value = match order {
        WassersteinOrder::W1 => solve_robust_var_w1(&tail, epsilon),
        WassersteinOrder::W2 => solve_robust_var_w2(&tail, epsilon),
    };
    Ok(RobustTailResult {
        level,
        epsilon,
        order,
        base_value,
        robust_value,
        model_risk_addon: robust_value - base_value,
    })
}

/// Evaluate a sensitivity curve of robust CTE across an `epsilons` grid.
pub fn robust_cte_curve(
    samples: &[f64],
    level: f64,
    epsilons: &[f64],
    order: WassersteinOrder,
) -> ActuarialResult<Vec<RobustTailResult>> {
    validate_samples(samples, "samples")?;
    validate_level_open(level)?;
    let base_value = empirical_cte(samples, level)?;
    let mut out = Vec::with_capacity(epsilons.len());
    for &eps in epsilons {
        validate_epsilon(eps)?;
        let addon = robust_cte_addon(level, eps, order);
        out.push(RobustTailResult {
            level,
            epsilon: eps,
            order,
            base_value,
            robust_value: base_value + addon,
            model_risk_addon: addon,
        });
    }
    Ok(out)
}

/// Evaluate a sensitivity curve of robust VaR across an `epsilons` grid.
pub fn robust_var_curve(
    samples: &[f64],
    level: f64,
    epsilons: &[f64],
    order: WassersteinOrder,
) -> ActuarialResult<Vec<RobustTailResult>> {
    validate_samples(samples, "samples")?;
    validate_level_open(level)?;
    let tail = extract_upper_tail_equal_weight(samples, level);
    let base_value = tail[0].0;
    let mut out = Vec::with_capacity(epsilons.len());
    for &eps in epsilons {
        validate_epsilon(eps)?;
        let robust_value = if eps == 0.0 {
            base_value
        } else {
            match order {
                WassersteinOrder::W1 => solve_robust_var_w1(&tail, eps),
                WassersteinOrder::W2 => solve_robust_var_w2(&tail, eps),
            }
        };
        out.push(RobustTailResult {
            level,
            epsilon: eps,
            order,
            base_value,
            robust_value,
            model_risk_addon: robust_value - base_value,
        });
    }
    Ok(out)
}

/// Population mean and standard deviation for a non-empty finite sample slice.
pub fn mean_and_std(samples: &[f64]) -> (f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let n = samples.len() as f64;
    let mean = samples.iter().sum::<f64>() / n;
    let var = samples
        .iter()
        .map(|&x| {
            let d = x - mean;
            d * d
        })
        .sum::<f64>()
        / n;
    (mean, var.sqrt())
}

// ── Internal helpers ─────────────────────────────────────────────────────────

fn validate_samples(samples: &[f64], name: &'static str) -> ActuarialResult<()> {
    if samples.is_empty() {
        return Err(ActuarialError::Validation(format!(
            "{name} must not be empty"
        )));
    }
    if samples.iter().any(|x| !x.is_finite()) {
        return Err(ActuarialError::Validation(format!(
            "{name} contains non-finite values (NaN or Inf)"
        )));
    }
    Ok(())
}

fn validate_level_open(level: f64) -> ActuarialResult<()> {
    if !level.is_finite() || level <= 0.0 || level >= 1.0 {
        return Err(ActuarialError::InvalidParameter {
            name: "level",
            value: level.to_string(),
            reason: "must be finite and strictly between 0.0 and 1.0".into(),
        });
    }
    Ok(())
}

fn validate_epsilon(epsilon: f64) -> ActuarialResult<()> {
    if !epsilon.is_finite() || epsilon < 0.0 {
        return Err(ActuarialError::InvalidParameter {
            name: "epsilon",
            value: epsilon.to_string(),
            reason: "must be finite and non-negative".into(),
        });
    }
    Ok(())
}

/// Return the unique 0-based order-statistic index `i` in a sorted slice of
/// length `n >= 1` satisfying `i / n <= level < (i + 1) / n` (clamped to
/// `n - 1`).
///
/// Direct IEEE-754 division `(k as f64) / (n as f64)` is correctly rounded to
/// 0.5 ULP, avoiding both $O(n)$ cumulative `1.0 / n` summation drift and
/// `n * level` product rounding errors (e.g. `100.0 * 0.29 = 28.999999999999996`,
/// `730 * 0.90`, `50_000 * {0.70, 0.90, 0.95}`).
pub(crate) fn equal_weight_upper_tail_start(n: usize, level: f64) -> usize {
    debug_assert!(n > 0);
    if !level.is_finite() || level <= 0.0 {
        return 0;
    }
    if level >= 1.0 {
        return n - 1;
    }
    let nf = n as f64;
    let mut i = ((level * nf).floor() as usize).min(n - 1);
    while i > 0 && (i as f64 / nf) > level {
        i -= 1;
    }
    while i + 1 < n && ((i + 1) as f64 / nf) <= level {
        i += 1;
    }
    i
}

/// Slice the quantile interval `(level, 1.0]` directly from equal-weight
/// samples without cumulative `1.0 / n` floating-point drift.
fn extract_upper_tail_equal_weight(samples: &[f64], level: f64) -> Vec<(f64, f64)> {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    extract_upper_tail_from_sorted(&sorted, level)
}

fn extract_upper_tail_from_sorted(sorted: &[f64], level: f64) -> Vec<(f64, f64)> {
    let n = sorted.len();
    let nf = n as f64;
    let start = equal_weight_upper_tail_start(n, level);
    let w_full = 1.0 / nf;
    let first_mass = if (start as f64 / nf) >= level {
        w_full
    } else {
        ((start + 1) as f64 / nf) - level
    };
    let mut tail = Vec::with_capacity(n - start);
    tail.push((sorted[start], first_mass));
    for &v in &sorted[start + 1..] {
        tail.push((v, w_full));
    }
    tail
}

fn normalize_weighted_atoms(
    samples: &[f64],
    weights: &[f64],
    sample_name: &'static str,
    weight_name: &'static str,
) -> ActuarialResult<Vec<(f64, f64)>> {
    validate_samples(samples, sample_name)?;
    if samples.len() != weights.len() {
        return Err(ActuarialError::Validation(format!(
            "{sample_name} length ({}) does not match {weight_name} length ({})",
            samples.len(),
            weights.len()
        )));
    }
    let mut total_w = 0.0_f64;
    for &w in weights {
        if !w.is_finite() || w < 0.0 {
            return Err(ActuarialError::Validation(format!(
                "{weight_name} must contain finite non-negative weights"
            )));
        }
        total_w += w;
    }
    if total_w <= 0.0 {
        return Err(ActuarialError::Validation(format!(
            "{weight_name} must have a strictly positive sum"
        )));
    }
    let mut atoms: Vec<(f64, f64)> = samples
        .iter()
        .zip(weights.iter())
        .filter(|&(_, &w)| w > 0.0)
        .map(|(&x, &w)| (x, w / total_w))
        .collect();
    atoms.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(atoms)
}

fn sweep_wasserstein_atoms(
    atoms_a: &[(f64, f64)],
    atoms_b: &[(f64, f64)],
    order: WassersteinOrder,
) -> f64 {
    let (mut i, mut j) = (0usize, 0usize);
    let mut rem_a = atoms_a[0].1;
    let mut rem_b = atoms_b[0].1;
    let mut acc = 0.0_f64;

    while i < atoms_a.len() && j < atoms_b.len() {
        let mass = rem_a.min(rem_b);
        let diff = (atoms_a[i].0 - atoms_b[j].0).abs();
        match order {
            WassersteinOrder::W1 => acc += mass * diff,
            WassersteinOrder::W2 => acc += mass * diff * diff,
        }
        rem_a -= mass;
        rem_b -= mass;
        if rem_a <= MASS_EPS {
            i += 1;
            if i < atoms_a.len() {
                rem_a = atoms_a[i].1;
            }
        }
        if rem_b <= MASS_EPS {
            j += 1;
            if j < atoms_b.len() {
                rem_b = atoms_b[j].1;
            }
        }
    }

    match order {
        WassersteinOrder::W1 => acc,
        WassersteinOrder::W2 => acc.sqrt(),
    }
}

fn tail_weighted_mean(tail: &[(f64, f64)]) -> f64 {
    let total_w: f64 = tail.iter().map(|&(_, w)| w).sum();
    let weighted_sum: f64 = tail.iter().map(|&(v, w)| v * w).sum();
    weighted_sum / total_w
}

/// Exact piecewise-linear closed-form root of $\sum_j w_j (t - v_j)_+ = \varepsilon$.
fn solve_robust_var_w1(tail: &[(f64, f64)], epsilon: f64) -> f64 {
    let mut cum_m = tail[0].1;
    let mut cum_cost = 0.0_f64;
    for k in 0..tail.len() - 1 {
        let v_k = tail[k].0;
        let v_next = tail[k + 1].0;
        let next_cost = cum_cost + cum_m * (v_next - v_k);
        if epsilon <= next_cost {
            return v_k + (epsilon - cum_cost) / cum_m;
        }
        cum_cost = next_cost;
        cum_m += tail[k + 1].1;
    }
    let v_last = tail[tail.len() - 1].0;
    v_last + (epsilon - cum_cost) / cum_m
}

/// Exact shifted-quadratic closed-form root of $\sum_j w_j (t - v_j)_+^2 = \varepsilon^2$.
/// Shifts all values by `v0 = tail[0].0` to preserve full precision on large dollar scales.
fn solve_robust_var_w2(tail: &[(f64, f64)], epsilon: f64) -> f64 {
    let v0 = tail[0].0;
    let eps_sq = epsilon * epsilon;

    let mut sum_w = tail[0].1;
    let mut sum_wd = 0.0_f64;
    let mut sum_wd2 = 0.0_f64;

    for k in 0..tail.len() - 1 {
        let d_next = tail[k + 1].0 - v0;
        let next_cost_sq = (sum_w * d_next * d_next - 2.0 * d_next * sum_wd + sum_wd2).max(0.0);
        if eps_sq <= next_cost_sq {
            let mean_d = sum_wd / sum_w;
            let var_d = (sum_wd2 / sum_w - mean_d * mean_d).max(0.0);
            let t_rel = mean_d + (eps_sq / sum_w - var_d).max(0.0).sqrt();
            return v0 + t_rel;
        }
        let w_next = tail[k + 1].1;
        sum_w += w_next;
        sum_wd += w_next * d_next;
        sum_wd2 += w_next * d_next * d_next;
    }

    let mean_d = sum_wd / sum_w;
    let var_d = (sum_wd2 / sum_w - mean_d * mean_d).max(0.0);
    let t_rel = mean_d + (eps_sq / sum_w - var_d).max(0.0).sqrt();
    v0 + t_rel
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Inverse standard normal CDF (Acklam's rational approximation, accurate to ~1e-9)
    /// for testing exact analytical Gaussian and Lognormal Wasserstein/CTE bounds.
    fn norm_inv(p: f64) -> f64 {
        const A: [f64; 6] = [
            -3.969683028665376e+01,
            2.209460984245205e+02,
            -2.759285104469687e+02,
            1.383_577_518_672_69e2,
            -3.066479806614716e+01,
            2.506628277459239e+00,
        ];
        const B: [f64; 5] = [
            -5.447609879822406e+01,
            1.615858368580409e+02,
            -1.556989798598866e+02,
            6.680131188771972e+01,
            -1.328068155288572e+01,
        ];
        const C: [f64; 6] = [
            -7.784894002430293e-03,
            -3.223964580411365e-01,
            -2.400758277161838e+00,
            -2.549732539343734e+00,
            4.374664141464968e+00,
            2.938163982698783e+00,
        ];
        const D: [f64; 4] = [
            7.784695709041462e-03,
            3.224671290700398e-01,
            2.445134137142996e+00,
            3.754408661907416e+00,
        ];
        let p_low = 0.02425;
        let p_high = 1.0 - p_low;
        if p < p_low {
            let q = (-2.0 * p.ln()).sqrt();
            (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
                / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
        } else if p <= p_high {
            let q = p - 0.5;
            let r = q * q;
            (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
                / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
        } else {
            let q = (-2.0 * (1.0 - p).ln()).sqrt();
            -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
                / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
        }
    }

    use crate::scenario::riskneutral::norm_cdf;

    #[test]
    fn wasserstein_metric_axioms_and_shift_scale_identities() {
        let p = [10.0, 20.0, 35.0, 50.0, 80.0];
        let p_perm = [50.0, 10.0, 80.0, 20.0, 35.0];
        let q = [12.0, 25.0, 40.0, 55.0, 95.0];
        let r = [5.0, 30.0, 45.0, 70.0, 110.0];

        // Identity & permutation invariance.
        assert_eq!(wasserstein_1d(&p, &p).unwrap(), 0.0);
        assert_eq!(wasserstein_1d(&p, &p_perm).unwrap(), 0.0);
        assert_eq!(wasserstein_2_1d(&p, &p_perm).unwrap(), 0.0);

        // Symmetry.
        assert!((wasserstein_1d(&p, &q).unwrap() - wasserstein_1d(&q, &p).unwrap()).abs() < 1e-12);
        assert!(
            (wasserstein_2_1d(&p, &q).unwrap() - wasserstein_2_1d(&q, &p).unwrap()).abs() < 1e-12
        );

        // Triangle inequality.
        let w1_pr = wasserstein_1d(&p, &r).unwrap();
        let w1_pq = wasserstein_1d(&p, &q).unwrap();
        let w1_qr = wasserstein_1d(&q, &r).unwrap();
        assert!(w1_pr <= w1_pq + w1_qr + 1e-12);

        let w2_pr = wasserstein_2_1d(&p, &r).unwrap();
        let w2_pq = wasserstein_2_1d(&p, &q).unwrap();
        let w2_qr = wasserstein_2_1d(&q, &r).unwrap();
        assert!(w2_pr <= w2_pq + w2_qr + 1e-12);

        // Exact shift identity: W_p(P + c, P) = |c| and W_p(P + c, Q + c) = W_p(P, Q).
        let shift = 1_234.5;
        let p_shifted: Vec<f64> = p.iter().map(|x| x + shift).collect();
        let q_shifted: Vec<f64> = q.iter().map(|x| x + shift).collect();
        assert!((wasserstein_1d(&p_shifted, &p).unwrap() - shift).abs() < 1e-11);
        assert!((wasserstein_2_1d(&p_shifted, &p).unwrap() - shift).abs() < 1e-11);
        assert!((wasserstein_1d(&p_shifted, &q_shifted).unwrap() - w1_pq).abs() < 1e-11);

        // Scaling: W_p(a P, a Q) = |a| W_p(P, Q).
        let scale = 3.5;
        let p_scaled: Vec<f64> = p.iter().map(|x| x * scale).collect();
        let q_scaled: Vec<f64> = q.iter().map(|x| x * scale).collect();
        assert!((wasserstein_1d(&p_scaled, &q_scaled).unwrap() - scale * w1_pq).abs() < 1e-11);
        assert!((wasserstein_2_1d(&p_scaled, &q_scaled).unwrap() - scale * w2_pq).abs() < 1e-11);
    }

    #[test]
    fn wasserstein_unequal_lengths_and_weighted_match_exact_transport() {
        // P = 0.5*delta_0 + 0.5*delta_2, Q = 1/4*(delta_0 + delta_0 + delta_2 + delta_2) -> identical
        assert!(wasserstein_1d(&[0.0, 2.0], &[0.0, 0.0, 2.0, 2.0]).unwrap() < 1e-12);
        assert!(wasserstein_2_1d(&[0.0, 2.0], &[0.0, 0.0, 2.0, 2.0]).unwrap() < 1e-12);

        // Weighted: P = 0.25*delta_10 + 0.75*delta_20 vs Q = 1.0*delta_10 -> W1 = 7.5, W2 = sqrt(75)
        let w1 = wasserstein_weighted_1d(
            &[10.0, 20.0],
            &[1.0, 3.0],
            &[10.0],
            &[1.0],
            WassersteinOrder::W1,
        )
        .unwrap();
        let w2 = wasserstein_weighted_1d(
            &[10.0, 20.0],
            &[1.0, 3.0],
            &[10.0],
            &[1.0],
            WassersteinOrder::W2,
        )
        .unwrap();
        assert!((w1 - 7.5).abs() < 1e-12);
        assert!((w2 - 75.0_f64.sqrt()).abs() < 1e-12);
    }

    #[test]
    fn robust_cte_and_var_exact_closed_form_identities_and_tangency() {
        // 10 equal atoms {1..=10}, alpha = 0.70 -> tail is {8, 9, 10} with w = 0.1 each.
        let samples: Vec<f64> = (1..=10).map(|i| i as f64).collect();
        let alpha = 0.70;

        let cte0 = robust_cte(&samples, alpha, 0.0).unwrap();
        let var0 = robust_var(&samples, alpha, 0.0).unwrap();
        assert!((cte0.base_value - 9.0).abs() < 1e-12);
        assert!((cte0.robust_value - 9.0).abs() < 1e-12);
        assert!((var0.base_value - 8.0).abs() < 1e-12);
        assert!((var0.robust_value - 8.0).abs() < 1e-12);

        // Small epsilon = 0.05: W1 robust VaR pushes mass 0.1 from 8 -> 8.5.
        let var_small = robust_var(&samples, alpha, 0.05).unwrap();
        let cte_small = robust_cte(&samples, alpha, 0.05).unwrap();
        assert!((var_small.robust_value - 8.5).abs() < 1e-12);
        assert!((cte_small.robust_value - (9.0 + 0.05 / 0.30)).abs() < 1e-12);
        assert!(var_small.robust_value < cte_small.robust_value);

        // Tangency threshold epsilon = 0.30: W1 robust VaR == W1 robust CTE == 10.0.
        let var_tan = robust_var(&samples, alpha, 0.30).unwrap();
        let cte_tan = robust_cte(&samples, alpha, 0.30).unwrap();
        assert!((var_tan.robust_value - 10.0).abs() < 1e-12);
        assert!((cte_tan.robust_value - 10.0).abs() < 1e-12);

        // Beyond tangency (epsilon = 0.60): both equal 11.0.
        let var_hi = robust_var(&samples, alpha, 0.60).unwrap();
        let cte_hi = robust_cte(&samples, alpha, 0.60).unwrap();
        assert!((var_hi.robust_value - 11.0).abs() < 1e-12);
        assert!((cte_hi.robust_value - 11.0).abs() < 1e-12);

        // Monotonicity in epsilon & VaR <= CTE across both W1 and W2.
        let grid = [0.0, 0.02, 0.05, 0.15, 0.30, 0.60, 2.0];
        for order in [WassersteinOrder::W1, WassersteinOrder::W2] {
            let cte_curve = robust_cte_curve(&samples, alpha, &grid, order).unwrap();
            let var_curve = robust_var_curve(&samples, alpha, &grid, order).unwrap();
            for w in cte_curve.windows(2) {
                assert!(w[1].robust_value > w[0].robust_value);
            }
            for w in var_curve.windows(2) {
                assert!(w[1].robust_value > w[0].robust_value);
            }
            for (v, c) in var_curve.iter().zip(&cte_curve) {
                assert!(
                    v.robust_value <= c.robust_value + 1e-12,
                    "robust VaR ({}) must never exceed robust CTE ({}) for {order:?} at eps={}",
                    v.robust_value,
                    c.robust_value,
                    v.epsilon
                );
            }
        }
    }

    #[test]
    fn agrees_with_analytical_normal_and_lognormal_wasserstein_and_cte_bounds() {
        // Dense stratified quantile grid (N = 20,000) for N(mu, sigma^2) and LogNormal(mu, sigma^2).
        let n = 20_000usize;
        let z: Vec<f64> = (0..n)
            .map(|i| norm_inv((i as f64 + 0.5) / n as f64))
            .collect();

        // 1. Exact Gaussian W2 distance: W2(N(mu1, s1^2), N(mu2, s2^2)) = sqrt((mu1-mu2)^2 + (s1-s2)^2).
        let (mu1, s1) = (100.0, 15.0);
        let (mu2, s2) = (112.0, 22.0);
        let x1: Vec<f64> = z.iter().map(|&zi| mu1 + s1 * zi).collect();
        let x2: Vec<f64> = z.iter().map(|&zi| mu2 + s2 * zi).collect();
        let w2_emp = wasserstein_2_1d(&x1, &x2).unwrap();
        let w2_exact = ((mu1 - mu2).powi(2) + (s1 - s2).powi(2)).sqrt();
        assert!(
            (w2_emp - w2_exact).abs() / w2_exact < 5e-4,
            "Gaussian W2 empirical={w2_emp:.6} vs analytical={w2_exact:.6}"
        );

        // 2. Analytical Normal CTE(alpha) = mu + sigma * phi(z_alpha) / (1 - alpha)
        //    + exact W1 robust bound = CTE + eps / (1 - alpha).
        let alpha = 0.70;
        let z_a = norm_inv(alpha);
        let phi_a = (-0.5 * z_a * z_a).exp() / (2.0 * std::f64::consts::PI).sqrt();
        let normal_cte_exact = mu1 + s1 * phi_a / (1.0 - alpha);
        let eps = 3.0;
        let res_norm = robust_cte(&x1, alpha, eps).unwrap();
        assert!(
            (res_norm.base_value - normal_cte_exact).abs() / normal_cte_exact < 5e-4,
            "Normal CTE70 emp={:.6} vs exact={:.6}",
            res_norm.base_value,
            normal_cte_exact
        );
        assert!((res_norm.robust_value - (normal_cte_exact + eps / (1.0 - alpha))).abs() < 0.05);

        // 3. Analytical Lognormal CTE(alpha) = exp(mu + 0.5*s^2) * (1 - Phi(z_alpha - s)) / (1 - alpha).
        let (ln_mu, ln_s) = (10.0, 0.35);
        let lognorm: Vec<f64> = z.iter().map(|&zi| (ln_mu + ln_s * zi).exp()).collect();
        let ln_cte_exact =
            (ln_mu + 0.5 * ln_s * ln_s).exp() * (1.0 - norm_cdf(z_a - ln_s)) / (1.0 - alpha);
        let res_ln = robust_cte_with_order(&lognorm, alpha, 500.0, WassersteinOrder::W2).unwrap();
        assert!(
            (res_ln.base_value - ln_cte_exact).abs() / ln_cte_exact < 1e-3,
            "Lognormal CTE70 emp={:.4} vs exact={:.4}",
            res_ln.base_value,
            ln_cte_exact
        );
        assert!((res_ln.model_risk_addon - 500.0 / (1.0 - alpha).sqrt()).abs() < 1e-9);
    }

    #[test]
    fn robust_var_w2_handles_billion_dollar_scale_without_cancellation() {
        let base = 14_000_000_000.0;
        let samples: Vec<f64> = (0..20).map(|i| base + (i as f64) * 50_000_000.0).collect();
        let eps = 10_000_000.0;
        let var_w2 = robust_var_with_order(&samples, 0.70, eps, WassersteinOrder::W2).unwrap();
        let cte_w2 = robust_cte_with_order(&samples, 0.70, eps, WassersteinOrder::W2).unwrap();
        assert!(var_w2.robust_value.is_finite());
        assert!(var_w2.robust_value > var_w2.base_value);
        assert!(var_w2.robust_value <= cte_w2.robust_value + 1e-3);
    }

    #[test]
    fn scenario_drift_summary_captures_exact_shift() {
        let base = [100.0, 110.0, 120.0, 130.0, 140.0];
        let shifted: Vec<f64> = base.iter().map(|x| x + 25.0).collect();
        let drift = scenario_drift_summary(&base, &shifted).unwrap();
        assert!((drift.w1 - 25.0).abs() < 1e-12);
        assert!((drift.w2 - 25.0).abs() < 1e-12);
        assert!((drift.mean_shift - 25.0).abs() < 1e-12);
        assert!(drift.std_shift.abs() < 1e-12);
        assert!((drift.cte70_shift - 25.0).abs() < 1e-12);
        assert_eq!(drift.n_baseline, 5);
        assert_eq!(drift.n_candidate, 5);
    }

    #[test]
    fn validation_rejects_invalid_inputs() {
        assert!(wasserstein_1d(&[], &[1.0]).is_err());
        assert!(wasserstein_1d(&[f64::NAN], &[1.0]).is_err());
        assert!(robust_cte(&[1.0, 2.0], 0.0, 1.0).is_err());
        assert!(robust_cte(&[1.0, 2.0], 1.0, 1.0).is_err());
        assert!(robust_cte(&[1.0, 2.0], 0.7, -0.1).is_err());
        assert!(robust_var(&[1.0, 2.0], 0.7, f64::INFINITY).is_err());
        assert!(
            wasserstein_weighted_1d(&[1.0], &[0.0], &[1.0], &[1.0], WassersteinOrder::W1).is_err()
        );
        assert!(
            wasserstein_weighted_1d(&[1.0, 2.0], &[1.0], &[1.0], &[1.0], WassersteinOrder::W1)
                .is_err()
        );
    }

    #[test]
    fn empirical_var_and_cte_select_exact_order_statistic_without_cumulative_drift() {
        // Previously failed at n=730 @ 0.90 (picked 656 instead of 657) and at
        // n=50_000 @ {0.70, 0.90, 0.95} due to O(n) cumulative `1.0 / n` drift.
        for &(n, level, expected_idx) in &[
            (10usize, 0.70_f64, 7usize),
            (100, 0.29, 29), // 100.0 * 0.29 == 28.999999999999996 in IEEE-754 f64
            (730, 0.90, 657),
            (50_000, 0.70, 35_000),
            (50_000, 0.80, 40_000),
            (50_000, 0.90, 45_000),
            (50_000, 0.95, 47_500),
        ] {
            let samples: Vec<f64> = (0..n).map(|i| i as f64).collect();
            let var = empirical_var(&samples, level).unwrap();
            assert_eq!(
                var, expected_idx as f64,
                "empirical_var wrong order statistic at n={n}, level={level}"
            );
            let rob0 = robust_var(&samples, level, 0.0).unwrap();
            assert_eq!(rob0.base_value, expected_idx as f64);
            assert_eq!(rob0.robust_value, expected_idx as f64);

            // At integer n * level boundaries, continuous-quantile CVaR must
            // agree identically with discrete worst-k NAIC CTE (`gpvad::aggregate_cte`).
            let ot_cte = empirical_cte(&samples, level).unwrap();
            let discrete = crate::gpvad::aggregate_cte(&samples, level);
            assert_eq!(discrete.tail_start, expected_idx);
            let expected_mean = 0.5 * (expected_idx as f64 + (n - 1) as f64);
            assert!(
                (ot_cte - expected_mean).abs() <= 1e-11 * expected_mean.max(1.0),
                "n={n}, level={level}: ot_cte={ot_cte} vs exact={expected_mean}"
            );
            assert!(
                (ot_cte - discrete.cte).abs() <= 1e-11 * discrete.cte.max(1.0),
                "n={n}, level={level}: ot_cte={ot_cte} vs gpvad::aggregate_cte={}",
                discrete.cte
            );
        }
    }

    #[test]
    fn continuous_cvar_and_discrete_naic_cte_reconcile_at_non_integer_boundary() {
        // n = 16, level = 0.70 => n * level = 11.2 (non-integer).
        // Boundary atom is index 11 (covering [11/16, 12/16] = [0.6875, 0.75]).
        // - NAIC discrete CTE(70) averages the 5 worst scenarios equally: mean(11, 12, 13, 14, 15) = 13.0.
        // - Continuous CVaR(70) weights atom 11 by (0.75 - 0.70) / 0.30 = 1/6 and atoms 12..=15 by
        //   (1/16) / 0.30 = 5/24 each: (1/6)*11 + (5/24)*(12+13+14+15) = 13.083333333333334.
        let samples: Vec<f64> = (0..16).map(|i| i as f64).collect();
        let discrete = crate::gpvad::aggregate_cte(&samples, 0.70);
        let cvar = empirical_cte(&samples, 0.70).unwrap();
        assert_eq!(discrete.tail_start, 11);
        assert_eq!(discrete.tail_indices.len(), 5);
        assert!((discrete.cte - 13.0).abs() < 1e-12);
        let expected_cvar = (11.0 * 0.05 + (12.0 + 13.0 + 14.0 + 15.0) / 16.0) / 0.30;
        assert!(
            (cvar - expected_cvar).abs() < 1e-12,
            "cvar={cvar} vs expected={expected_cvar}"
        );
        assert!(cvar > discrete.cte);
        assert_eq!(empirical_var(&samples, 0.70).unwrap(), 11.0);
    }
}
