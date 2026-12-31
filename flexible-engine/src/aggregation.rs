//! Slot 8: aggregation across per-scenario reserve evaluations.
//!
//! Slots 1–7 transform a single reserve value through a pipeline. Slot 8
//! is fundamentally different in arity: it takes a **vector** of
//! per-scenario reserves and produces a single aggregated reserve.
//!
//! ## Phase 9 scope
//!
//! - **`Single`** — degenerate identity. One scenario in, one reserve
//!   out. Preserves all Phase 0–8 recipes bit-identically.
//! - **`Cte { level }`** — Conditional Tail Expectation per VM-20 SR
//!   §6.B and AG43. Average of the worst `(1 − level)` fraction of the
//!   per-scenario reserves. CTE(70) is `level = 0.7`.
//! - **`WeightedAvg { weights }`** — weighted average. `weights = None`
//!   means equal weights (= simple mean). When supplied, length must
//!   match the number of scenarios.
//!
//! ## Relationship to recipe slot 8 (`AggregationSpec`)
//!
//! `AggregationSpec` (in `reserve_recipe.rs`) is the *config* — the
//! recipe author declares which aggregation rule applies. This module
//! ships the *math* — the primitives that implement each rule, plus the
//! audit-shape `AggregationKind` and `AggregationMetadata` that
//! `ReserveBreakdown` carries for non-Single aggregations.

use actuarial_math::error::{ActuarialError, ActuarialResult};
use serde::{Deserialize, Serialize};

/// Audit-trail tag identifying which aggregation rule was applied.
/// Mirrors the runtime variants of `AggregationSpec` but lives on the
/// breakdown side of the dispatcher (downstream of slot 8 dispatch).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AggregationKind {
    /// One scenario, no aggregation applied.
    Single,
    /// CTE(level × 100). Audit metadata records the level + worst-N.
    Cte,
    /// Weighted average. Audit metadata records the weights vector.
    WeightedAvg,
}

/// Audit-trail metadata for a non-Single aggregation. Captures the
/// per-rule context an examiner needs to verify the aggregation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AggregationMetadata {
    /// Which rule was applied.
    pub kind: AggregationKind,
    /// CTE level (only meaningful when `kind = Cte`). 0.7 for CTE(70).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cte_level: Option<f64>,
    /// Number of per-scenario reserves that contributed to the average
    /// (only meaningful when `kind = Cte`; equals `(1 − level) × N`,
    /// rounded up).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cte_worst_n_count: Option<usize>,
    /// Indices into the per-scenario list, sorted from largest reserve
    /// (worst) to smallest. Captured only for CTE aggregations so the
    /// audit can confirm which scenarios drove the result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cte_sorted_descending_indices: Option<Vec<usize>>,
    /// Weights used by `WeightedAvg`. `Some(weights)` when explicit;
    /// `None` indicates equal weights.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weights: Option<Vec<f64>>,
    /// Number of scenarios aggregated (always populated for non-Single
    /// kinds — audit always wants to see "how many scenarios did this
    /// number come from?").
    pub scenario_count: usize,
}

/// Result of applying an aggregation rule to a vector of per-scenario
/// reserves.
#[derive(Debug, Clone, PartialEq)]
pub struct AggregationResult {
    /// The aggregated reserve.
    pub reserve: f64,
    /// Which rule was applied + its audit metadata.
    pub metadata: AggregationMetadata,
}

/// Compute Conditional Tail Expectation at the given level.
///
/// `level` is the percentile threshold — `0.70` means CTE(70), which
/// averages the reserves *above* the 70th percentile (= the worst 30%).
///
/// The function sorts a copy of the input descending (largest first),
/// takes the first `ceil((1 − level) × N)` entries, and averages them.
/// At least one scenario is always included, even when N is small or
/// `level` is near 1.0.
///
/// ## Edge cases
///
/// - `reserves.is_empty()` → error (cannot aggregate nothing).
/// - `N == 1` → returns the single reserve regardless of `level`.
/// - `level <= 0.0` → averages all scenarios (= simple mean).
/// - `level >= 1.0` → averages just the worst scenario (= max).
/// - Ties in reserve values are stable in sorted-index reporting (sorted
///   via total order `f64::total_cmp` after validating every reserve and
///   `level` are finite).
/// - Any non-finite reserve (`NaN`, `±Inf`) or non-finite `level` returns
///   an error rather than silently corrupting the sort or tail mean.
pub fn compute_cte(reserves: &[f64], level: f64) -> ActuarialResult<AggregationResult> {
    if reserves.is_empty() {
        return Err(ActuarialError::FlexibleProduct(
            "Cannot apply CTE aggregation to empty reserve vector".into(),
        ));
    }
    if !level.is_finite() {
        return Err(ActuarialError::FlexibleProduct(format!(
            "Cannot apply CTE aggregation with non-finite level ({level})"
        )));
    }
    for (idx, &r) in reserves.iter().enumerate() {
        if !r.is_finite() {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Cannot apply CTE aggregation with non-finite reserve at scenario {idx} ({r})"
            )));
        }
    }

    let n = reserves.len();
    // Build (index, value) pairs and sort descending by value using total order.
    let mut indexed: Vec<(usize, f64)> = reserves.iter().copied().enumerate().collect();
    indexed.sort_by(|a, b| b.1.total_cmp(&a.1));

    let tail_start = actuarial_math::gpvad::discrete_cte_tail_start(n, level);
    let worst_n_count = n - tail_start;

    let sum: f64 = indexed[..worst_n_count].iter().map(|(_, v)| *v).sum();
    let reserve = sum / worst_n_count as f64;
    let sorted_indices: Vec<usize> = indexed.iter().map(|(i, _)| *i).collect();

    Ok(AggregationResult {
        reserve,
        metadata: AggregationMetadata {
            kind: AggregationKind::Cte,
            cte_level: Some(level),
            cte_worst_n_count: Some(worst_n_count),
            cte_sorted_descending_indices: Some(sorted_indices),
            weights: None,
            scenario_count: n,
        },
    })
}

/// Compute weighted average of per-scenario reserves.
///
/// `weights = None` → equal weights (= simple mean).
/// `weights = Some(...)` → length must match `reserves`. Weights are
/// not required to sum to 1.0 — the aggregator divides by the total.
///
/// ## Edge cases
///
/// - `reserves.is_empty()` → error.
/// - `weights.is_some()` and `weights.len() != reserves.len()` → error.
/// - All-zero weights → error (divide-by-zero protection).
/// - Negative weights are accepted (some specialized aggregations use
///   them); the caller is responsible for the actuarial reasoning.
pub fn compute_weighted_avg(
    reserves: &[f64],
    weights: Option<&[f64]>,
) -> ActuarialResult<AggregationResult> {
    if reserves.is_empty() {
        return Err(ActuarialError::FlexibleProduct(
            "Cannot apply WeightedAvg aggregation to empty reserve vector".into(),
        ));
    }
    for (idx, &r) in reserves.iter().enumerate() {
        if !r.is_finite() {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Cannot apply WeightedAvg aggregation with non-finite reserve at scenario {idx} ({r})"
            )));
        }
    }

    let (reserve, weights_audit) = match weights {
        None => {
            let mean: f64 = reserves.iter().sum::<f64>() / reserves.len() as f64;
            (mean, None)
        }
        Some(w) => {
            if w.len() != reserves.len() {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "WeightedAvg weights length ({}) does not match reserve \
                     count ({})",
                    w.len(),
                    reserves.len()
                )));
            }
            for (idx, &wt) in w.iter().enumerate() {
                if !wt.is_finite() {
                    return Err(ActuarialError::FlexibleProduct(format!(
                        "WeightedAvg weight at scenario {idx} must be finite (got {wt})"
                    )));
                }
            }
            let total_weight: f64 = w.iter().sum();
            if !total_weight.is_finite() || total_weight == 0.0 {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "WeightedAvg weights sum to invalid total ({total_weight}; must be finite and non-zero)"
                )));
            }
            let weighted_sum: f64 = reserves.iter().zip(w.iter()).map(|(r, &wt)| r * wt).sum();
            (weighted_sum / total_weight, Some(w.to_vec()))
        }
    };

    Ok(AggregationResult {
        reserve,
        metadata: AggregationMetadata {
            kind: AggregationKind::WeightedAvg,
            cte_level: None,
            cte_worst_n_count: None,
            cte_sorted_descending_indices: None,
            weights: weights_audit,
            scenario_count: reserves.len(),
        },
    })
}

/// Apply an aggregation rule (from a recipe's slot 8) to a vector of
/// per-scenario reserves. Dispatches to the appropriate primitive.
///
/// `Single` is a degenerate case — exactly one reserve must be supplied,
/// returned directly with `AggregationKind::Single` metadata. More than
/// one reserve under `Single` is a dispatcher bug (the recipe's
/// projection map should only build one scenario when aggregation is
/// `Single`); errors out with a clear message.
pub fn apply_aggregation(
    reserves: &[f64],
    spec: &crate::reserve_recipe::AggregationSpec,
) -> ActuarialResult<AggregationResult> {
    use crate::reserve_recipe::AggregationSpec;
    match spec {
        AggregationSpec::Single => {
            if reserves.len() != 1 {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "AggregationSpec::Single requires exactly 1 reserve; got {}",
                    reserves.len()
                )));
            }
            if !reserves[0].is_finite() {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "AggregationSpec::Single received non-finite reserve ({})",
                    reserves[0]
                )));
            }
            Ok(AggregationResult {
                reserve: reserves[0],
                metadata: AggregationMetadata {
                    kind: AggregationKind::Single,
                    cte_level: None,
                    cte_worst_n_count: None,
                    cte_sorted_descending_indices: None,
                    weights: None,
                    scenario_count: 1,
                },
            })
        }
        AggregationSpec::Cte { level } => compute_cte(reserves, *level),
        AggregationSpec::WeightedAvg { weights } => {
            compute_weighted_avg(reserves, weights.as_deref())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reserve_recipe::AggregationSpec;

    // ── compute_cte ───────────────────────────────────────────────────

    #[test]
    fn cte_empty_vector_errors() {
        let err = compute_cte(&[], 0.7).unwrap_err();
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn cte_single_element_returns_value() {
        let result = compute_cte(&[100.0], 0.7).unwrap();
        assert_eq!(result.reserve, 100.0);
        assert_eq!(result.metadata.cte_worst_n_count, Some(1));
        assert_eq!(result.metadata.scenario_count, 1);
    }

    #[test]
    fn cte_70_on_10_reserves_picks_worst_3() {
        // 10 reserves, level 0.7 → ceil(0.3 × 10) = 3 worst.
        let reserves = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0];
        let result = compute_cte(&reserves, 0.7).unwrap();
        // Worst 3 = [10, 9, 8], mean = 9.0
        assert!((result.reserve - 9.0).abs() < 1e-12);
        assert_eq!(result.metadata.cte_worst_n_count, Some(3));
        assert_eq!(result.metadata.scenario_count, 10);
        // Indices sorted descending: 10 is at index 9, 9 at 8, 8 at 7.
        let sorted = result.metadata.cte_sorted_descending_indices.unwrap();
        assert_eq!(sorted[0], 9);
        assert_eq!(sorted[1], 8);
        assert_eq!(sorted[2], 7);
    }

    #[test]
    fn cte_zero_level_averages_all_scenarios() {
        // level = 0 → use all N scenarios.
        let reserves = vec![10.0, 20.0, 30.0, 40.0];
        let result = compute_cte(&reserves, 0.0).unwrap();
        assert!((result.reserve - 25.0).abs() < 1e-12);
        assert_eq!(result.metadata.cte_worst_n_count, Some(4));
    }

    #[test]
    fn cte_one_level_picks_max() {
        // level = 1 → just the worst scenario (= max).
        let reserves = vec![10.0, 20.0, 30.0, 40.0];
        let result = compute_cte(&reserves, 1.0).unwrap();
        assert!((result.reserve - 40.0).abs() < 1e-12);
        assert_eq!(result.metadata.cte_worst_n_count, Some(1));
    }

    #[test]
    fn cte_handles_negative_reserves() {
        // GAAP / fair-value can have negative reserves; CTE still works.
        let reserves = vec![-100.0, -50.0, 0.0, 50.0, 100.0];
        let result = compute_cte(&reserves, 0.6).unwrap();
        // ceil(0.4 × 5) = 2 worst. Worst 2 = [100, 50], mean = 75.
        assert!((result.reserve - 75.0).abs() < 1e-12);
    }

    #[test]
    fn cte_70_on_16_airg_scenarios() {
        // VM-20 SR uses CTE(70) on 16 AIRG scenarios → ceil(0.3 × 16) = 5 worst.
        let reserves: Vec<f64> = (1..=16).map(|i| i as f64 * 100.0).collect();
        let result = compute_cte(&reserves, 0.7).unwrap();
        assert_eq!(result.metadata.cte_worst_n_count, Some(5));
        // Worst 5 = [1600, 1500, 1400, 1300, 1200], mean = 1400.
        assert!((result.reserve - 1400.0).abs() < 1e-12);
    }

    // ── compute_weighted_avg ──────────────────────────────────────────

    #[test]
    fn weighted_avg_empty_vector_errors() {
        let err = compute_weighted_avg(&[], None).unwrap_err();
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn weighted_avg_no_weights_is_simple_mean() {
        let reserves = vec![10.0, 20.0, 30.0, 40.0];
        let result = compute_weighted_avg(&reserves, None).unwrap();
        assert!((result.reserve - 25.0).abs() < 1e-12);
        assert_eq!(result.metadata.weights, None);
        assert_eq!(result.metadata.scenario_count, 4);
    }

    #[test]
    fn weighted_avg_with_explicit_weights() {
        let reserves = vec![10.0, 20.0, 30.0];
        let weights = vec![1.0, 2.0, 3.0]; // total 6
        let result = compute_weighted_avg(&reserves, Some(&weights)).unwrap();
        // (10×1 + 20×2 + 30×3) / 6 = (10+40+90)/6 = 140/6 ≈ 23.333
        assert!((result.reserve - 140.0 / 6.0).abs() < 1e-12);
        assert_eq!(result.metadata.weights, Some(weights));
    }

    #[test]
    fn weighted_avg_weights_dont_need_to_sum_to_one() {
        // Aggregator divides by total weight, so any positive weights work.
        let reserves = vec![100.0, 200.0];
        let weights = vec![3.0, 3.0]; // total 6, equal
        let result = compute_weighted_avg(&reserves, Some(&weights)).unwrap();
        assert!((result.reserve - 150.0).abs() < 1e-12);
    }

    #[test]
    fn weighted_avg_length_mismatch_errors() {
        let reserves = vec![10.0, 20.0, 30.0];
        let weights = vec![0.5, 0.5];
        let err = compute_weighted_avg(&reserves, Some(&weights)).unwrap_err();
        assert!(err.to_string().contains("length"));
    }

    #[test]
    fn weighted_avg_zero_total_weight_errors() {
        let reserves = vec![10.0, 20.0];
        let weights = vec![0.0, 0.0];
        let err = compute_weighted_avg(&reserves, Some(&weights)).unwrap_err();
        assert!(err.to_string().contains("zero"));
    }

    // ── apply_aggregation dispatcher ──────────────────────────────────

    #[test]
    fn apply_single_returns_the_one_reserve() {
        let result = apply_aggregation(&[12_345.67], &AggregationSpec::Single).unwrap();
        assert_eq!(result.reserve, 12_345.67);
        assert_eq!(result.metadata.kind, AggregationKind::Single);
        assert_eq!(result.metadata.scenario_count, 1);
    }

    #[test]
    fn apply_single_with_multiple_reserves_errors() {
        // Single aggregation requires exactly one reserve — caller bug.
        let err = apply_aggregation(&[1.0, 2.0], &AggregationSpec::Single).unwrap_err();
        assert!(err.to_string().contains("exactly 1"));
    }

    #[test]
    fn apply_cte_dispatches_correctly() {
        let reserves = vec![1.0, 2.0, 3.0, 4.0, 5.0];
        let result = apply_aggregation(&reserves, &AggregationSpec::Cte { level: 0.6 }).unwrap();
        // ceil(0.4 × 5) = 2 worst → [5, 4], mean = 4.5.
        assert!((result.reserve - 4.5).abs() < 1e-12);
        assert_eq!(result.metadata.kind, AggregationKind::Cte);
    }

    #[test]
    fn apply_weighted_avg_dispatches_correctly() {
        let reserves = vec![100.0, 200.0];
        let result =
            apply_aggregation(&reserves, &AggregationSpec::WeightedAvg { weights: None }).unwrap();
        assert!((result.reserve - 150.0).abs() < 1e-12);
        assert_eq!(result.metadata.kind, AggregationKind::WeightedAvg);
    }

    // ── Audit-shape serde round-trips ─────────────────────────────────

    #[test]
    fn aggregation_metadata_round_trips_through_json() {
        let m = AggregationMetadata {
            kind: AggregationKind::Cte,
            cte_level: Some(0.7),
            cte_worst_n_count: Some(5),
            cte_sorted_descending_indices: Some(vec![15, 14, 13, 12, 11]),
            weights: None,
            scenario_count: 16,
        };
        let json = serde_json::to_string(&m).unwrap();
        let parsed: AggregationMetadata = serde_json::from_str(&json).unwrap();
        assert_eq!(m, parsed);
    }

    #[test]
    fn compute_cte_reconciles_exactly_with_gpvad_aggregate_cte_across_boundaries() {
        let levels = [0.29, 0.50, 0.57, 0.58, 0.70, 0.75, 0.80, 0.90, 0.95];
        for n in [1usize, 2, 3, 10, 16, 29, 100, 730, 1_000, 50_000] {
            let reserves: Vec<f64> = (0..n).map(|i| i as f64 * 10.0).collect();
            for &level in &levels {
                let flex = compute_cte(&reserves, level).unwrap();
                let gpvad = actuarial_math::gpvad::aggregate_cte(&reserves, level);
                assert_eq!(
                    flex.metadata.cte_worst_n_count.unwrap(),
                    gpvad.tail_indices.len(),
                    "tail count mismatch at n={n}, level={level}"
                );
                assert!(
                    (flex.reserve - gpvad.cte).abs() <= 1e-11 * gpvad.cte.abs().max(1.0),
                    "CTE mismatch at n={n}, level={level}: flex={} vs gpvad={}",
                    flex.reserve,
                    gpvad.cte
                );
                // Continuous-quantile CVaR in `optimal_transport` is always >= discrete
                // worst-k CTE (and equals it whenever n * level is an integer).
                let ot_cvar =
                    actuarial_math::optimal_transport::empirical_cte(&reserves, level).unwrap();
                assert!(
                    ot_cvar + 1e-10 * flex.reserve.abs().max(1.0) >= flex.reserve,
                    "continuous CVaR ({ot_cvar}) must be >= discrete CTE ({}) at n={n}, level={level}",
                    flex.reserve
                );
            }
        }
    }

    #[test]
    fn aggregation_rejects_non_finite_reserves_levels_and_weights() {
        let neg_nan = f64::from_bits(f64::NAN.to_bits() | (1u64 << 63));
        for bad in [f64::NAN, neg_nan, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                compute_cte(&[100.0, bad, 300.0], 0.7).is_err(),
                "compute_cte must reject non-finite reserve {bad}"
            );
            assert!(
                compute_cte(&[100.0, 200.0], bad).is_err(),
                "compute_cte must reject non-finite level {bad}"
            );
            assert!(
                compute_weighted_avg(&[100.0, bad], None).is_err(),
                "compute_weighted_avg must reject non-finite reserve {bad}"
            );
            assert!(
                compute_weighted_avg(&[100.0, 200.0], Some(&[1.0, bad])).is_err(),
                "compute_weighted_avg must reject non-finite weight {bad}"
            );
            assert!(
                apply_aggregation(&[bad], &AggregationSpec::Single).is_err(),
                "Single aggregation must reject non-finite reserve {bad}"
            );
        }
        // Overflowing finite weights sum to +inf → must error rather than return 0.
        assert!(compute_weighted_avg(&[1.0, 2.0], Some(&[f64::MAX, f64::MAX])).is_err());
    }
}
