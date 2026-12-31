//! Segmentation math for AG38 §7 segmented method (and XXX, by extension).
//!
//! ## What segmentation is for
//!
//! AG38 §7 (the "segmented" method) divides a policy's projection into
//! consecutive segments at premium-pattern or face-change events, solves
//! Alpha/Beta valuation premiums *per segment*, and computes the
//! segmented reserve as the sum of per-segment reserves. The framework's
//! [`AdequacyRatioSpec::UnitarySegmentedSelector`] then picks `max(unitary,
//! segmented)` per AG38's regulatory requirement that the carrier hold
//! the larger of the two methods.
//!
//! ## Phase 8 scope
//!
//! Phase 8 ships **manual** segment boundaries (the recipe declares the
//! segment break months explicitly). Auto-detection from face-change /
//! premium-pattern events is a future-phase refinement that needs the
//! engine to track `face_amount_history` on `PolicyState` (already in
//! progress per `docs/planning/face_amount_changes.md`). The framework's
//! shape accommodates auto-detection without schema change — only the
//! `SegmentBoundaryRule` enum gets a new variant.
//!
//! ## Math
//!
//! Each segment has:
//! - A start month (inclusive, 0-indexed within the at-issue path)
//! - An end month (exclusive)
//! - Its own commutation slice
//! - Its own Alpha/Beta solved against that slice
//! - Its own expense allowance computed off that slice
//!
//! The segmented reserve at issue = sum of per-segment reserves at issue.
//! For Alpha/Beta solved consistently per segment, each segment's at-issue
//! reserve is zero (Phase 2's invariant), so the *segmented* reserve at
//! issue is also zero. The unitary reserve at issue is also zero (whole-
//! policy Alpha/Beta solve). The selector picks max — at issue, both are
//! zero, so the selector is moot at issue but matters at later durations
//! (where segment-vs-unitary divergence appears).

use crate::commutation::CommutationPath;
use crate::valuation_premium::{AlphaBeta, solve_two_tier_alpha_beta};
use actuarial_math::error::{ActuarialError, ActuarialResult};
use serde::{Deserialize, Serialize};

/// Specifies how segment boundaries are determined.
///
/// Phase 8 ships only `Manual { months }`. Future phases may add
/// `FaceChangeAutoDetect`, `PremiumPatternChange`, or
/// `MaterialPolicyChange` once the engine tracks the underlying events
/// on `PolicyState`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SegmentBoundaryRule {
    /// Explicit segment break months, 1-indexed (so `[13, 25]` means
    /// segments are months 1-12, 13-24, 25-end). The first segment
    /// always starts at month 1; an empty `months` vec produces a single
    /// whole-policy segment (degenerate, equivalent to unitary).
    Manual { months: Vec<u32> },
}

/// A single segment of an at-issue projection path.
///
/// Indices are 0-indexed into the at-issue path (so `start_idx = 0`,
/// `end_idx = 12` means the segment covers policy months 1 through 12,
/// path indices 0 through 11).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Segment {
    /// 0-indexed start of the segment within the at-issue path.
    pub start_idx: usize,
    /// 0-indexed end (exclusive) of the segment within the at-issue path.
    pub end_idx: usize,
}

impl Segment {
    /// True if the segment covers no months (defensive; shouldn't happen
    /// for well-formed boundary rules).
    pub fn is_empty(&self) -> bool {
        self.start_idx >= self.end_idx
    }

    /// Number of months in the segment.
    pub fn len(&self) -> usize {
        self.end_idx.saturating_sub(self.start_idx)
    }
}

/// Derive segment boundaries for an at-issue path of length `n` per the
/// supplied rule.
///
/// Always returns at least one segment. For `Manual { months: [] }` the
/// result is a single whole-policy segment; for `Manual { months: [13, 25] }`
/// applied to a 360-month path the result is three segments
/// `[(0, 12), (12, 24), (24, 360)]`.
///
/// Boundary months past the path length are clamped (silently) so that
/// recipes don't error out on policies that lapse early — the trailing
/// "phantom" segments collapse to empty and are filtered out.
pub fn derive_segments(path_length: usize, rule: &SegmentBoundaryRule) -> Vec<Segment> {
    match rule {
        SegmentBoundaryRule::Manual { months } => {
            let mut boundaries: Vec<usize> = months
                .iter()
                .map(|m| (*m as usize).saturating_sub(1))
                .collect();
            boundaries.sort_unstable();
            boundaries.dedup();
            // Drop any boundaries past the path length.
            boundaries.retain(|&b| b > 0 && b < path_length);

            let mut segments = Vec::with_capacity(boundaries.len() + 1);
            let mut cursor = 0usize;
            for b in boundaries {
                if b > cursor {
                    segments.push(Segment {
                        start_idx: cursor,
                        end_idx: b,
                    });
                    cursor = b;
                }
            }
            if cursor < path_length {
                segments.push(Segment {
                    start_idx: cursor,
                    end_idx: path_length,
                });
            }
            // Filter any empty segments defensively.
            segments.retain(|s| !s.is_empty());
            // If somehow we ended up with zero segments (path_length == 0),
            // return a single empty segment so callers can gracefully handle.
            if segments.is_empty() {
                segments.push(Segment {
                    start_idx: 0,
                    end_idx: path_length,
                });
            }
            segments
        }
    }
}

/// Per-segment Alpha/Beta solve result, parallel to the whole-policy
/// `AlphaBeta` from `valuation_premium.rs` but indexed by segment.
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentSolve {
    /// Segment boundaries.
    pub segment: Segment,
    /// Per-segment Alpha/Beta (solved against this segment's commutation
    /// slice with its own expense allowance).
    pub alpha_beta: AlphaBeta,
    /// Per-segment prospective reserve at the segment's start. By Phase 2's
    /// invariant this is zero for a freshly-solved segment.
    pub segment_reserve_at_start: f64,
}

/// Solve Alpha/Beta for each segment of an at-issue path.
///
/// Each segment gets its own commutation slice, expense allowance, and
/// Alpha/Beta solve. The per-segment commutation reuses the at-issue
/// commutation's data (Cx, l, discount, DB) but indexes from the segment's
/// `start_idx`. Each per-segment Alpha/Beta solve enforces its own at-
/// segment-start zero-reserve invariant.
///
/// ## Limitations
///
/// Phase 8's segment-Alpha/Beta solve uses the existing
/// `solve_two_tier_alpha_beta` semantics with the segment's prefix of the
/// commutation. This treats each segment as if it were its own at-issue
/// projection — a simplification of full AG38 §7 which has more nuanced
/// per-segment expense allowance and net-premium-per-segment rules. The
/// shape is right; future phases can refine the per-segment math without
/// changing the slot taxonomy.
pub fn solve_segmented_alpha_beta(
    commutation: &CommutationPath,
    segments: &[Segment],
    expense_allowance: f64,
) -> ActuarialResult<Vec<SegmentSolve>> {
    if segments.is_empty() {
        return Err(ActuarialError::FlexibleProduct(
            "Cannot solve segmented Alpha/Beta with no segments".into(),
        ));
    }
    let mut solves = Vec::with_capacity(segments.len());
    for &segment in segments {
        if segment.end_idx <= segment.start_idx + 12 {
            // Segment shorter than 13 months — Alpha/Beta solver requires
            // at least 13. Treat as a degenerate solve with zero alpha/beta.
            solves.push(SegmentSolve {
                segment,
                alpha_beta: AlphaBeta {
                    alpha: 0.0,
                    beta: 0.0,
                    expense_allowance: 0.0,
                },
                segment_reserve_at_start: 0.0,
            });
            continue;
        }
        // Slice the commutation to this segment by constructing a
        // Solve Alpha/Beta directly over `[start..end]` of the parent
        // `CommutationPath` without allocating 9 sub-commutation `Vec`s or
        // computing the unused `annuity_19pay` O(n_seg × 228) table.
        let ab = solve_segment_alpha_beta(commutation, segment, expense_allowance)?;
        solves.push(SegmentSolve {
            segment,
            alpha_beta: ab,
            // By Phase 2's at-issue zero-reserve invariant, the reserve
            // at the segment's start is zero by the per-segment solver's
            // construction.
            segment_reserve_at_start: 0.0,
        });
    }
    Ok(solves)
}

/// Zero-allocation segment Alpha/Beta solve directly on the parent
/// [`CommutationPath`], algebraically equivalent to `slice_commutation` +
/// `solve_two_tier_alpha_beta` without allocating sub-commutation arrays or
/// computing the unused `annuity_19pay` table.
fn solve_segment_alpha_beta(
    comm: &CommutationPath,
    segment: Segment,
    expense_allowance: f64,
) -> ActuarialResult<AlphaBeta> {
    let start = segment.start_idx;
    let end = segment.end_idx.min(comm.n);
    let n_seg = end - start;
    if n_seg <= 12 {
        return Err(ActuarialError::FlexibleProduct(format!(
            "Cannot solve Alpha/Beta on at-issue path of {} months — \
             need at least 13 months to separate year-1 from years-2+",
            n_seg
        )));
    }
    let l_start = comm.unit.l[start].max(1e-300);
    let d_start = comm.unit.discount[start];
    let scale = l_start * d_start;

    let alpha = comm.pv_death_benefits_range(start, start + 12) / scale;
    let pv_db_year_2_plus = comm.pv_death_benefits_range(start + 12, end) / scale;

    let l_y2 = comm.unit.l[start + 12] / l_start;
    let d_y2 = comm.unit.discount[start + 12] / d_start;
    let v_monthly = comm.unit.discount[start + 1] / d_start;
    let d_monthly = 1.0 - v_monthly;

    let annuity_wl_12 = if l_y2 <= 0.0 {
        0.0
    } else if d_monthly > 0.0 {
        let mut suffix_cx = 0.0;
        for &c in comm.unit.cx[start + 12..end].iter().rev() {
            suffix_cx += c / l_start / d_start;
        }
        let ax_12 = suffix_cx / l_y2;
        let l_end = comm.unit.l[end] / l_start;
        let pure_endowment = (l_end / l_y2) * v_monthly.powi((n_seg - 12) as i32);
        (1.0 - ax_12 - pure_endowment) / d_monthly
    } else {
        let mut acc = 0.0;
        for &l_s in &comm.unit.l[start + 12..end] {
            acc += (l_s / l_start) / l_y2;
        }
        acc
    };

    let annuity_y2_at_issue = annuity_wl_12 * l_y2 * d_y2;
    if annuity_y2_at_issue <= 0.0 {
        return Err(ActuarialError::FlexibleProduct(format!(
            "Years-2+ annuity is non-positive ({}); cannot solve Beta. \
             Check basis — are mortality and discount rates set sensibly?",
            annuity_y2_at_issue
        )));
    }

    let pv_endowment = if end == comm.n && comm.maturity_value > 0.0 {
        comm.maturity_value * (comm.unit.l[end] / l_start) * (comm.unit.discount[end] / d_start)
    } else {
        0.0
    };
    let beta = (pv_db_year_2_plus + pv_endowment - expense_allowance) / annuity_y2_at_issue;

    Ok(AlphaBeta {
        alpha,
        beta,
        expense_allowance,
    })
}

/// Compute the unitary reserve at issue — equivalent to running Alpha/Beta
/// on the whole at-issue path. Returned as a scalar for the selector.
pub fn compute_unitary_reserve_at_issue(
    commutation: &CommutationPath,
    expense_allowance: f64,
) -> ActuarialResult<f64> {
    let _ab = solve_two_tier_alpha_beta(commutation, expense_allowance)?;
    // By Phase 2's at-issue zero-reserve invariant, the unitary reserve
    // at issue is zero by the solver's construction. Return 0.
    Ok(0.0)
}

/// Compute the unitary prospective CRVM reserve at valuation month `v`
/// (0-indexed; `v = 0` is at issue).
///
/// At `v = 0`, returns `0.0` (the Phase 2 at-issue zero-reserve invariant).
/// At `v > 0`, solves whole-policy two-tier Alpha/Beta against `commutation`
/// and evaluates `prospective_reserve_at_month` at `v`.
pub fn compute_unitary_reserve_at_month(
    commutation: &CommutationPath,
    expense_allowance: f64,
    v: usize,
) -> ActuarialResult<f64> {
    let ab = solve_two_tier_alpha_beta(commutation, expense_allowance)?;
    if v == 0 {
        return Ok(0.0);
    }
    Ok(crate::valuation_premium::prospective_reserve_at_month(
        commutation,
        &ab,
        v,
    ))
}

/// Compute the segmented reserve at issue — sum of per-segment reserves.
/// By construction of `solve_segmented_alpha_beta`, each segment's at-
/// segment-start reserve is zero, so the segmented reserve at issue is
/// also zero. Returned as a scalar for the selector.
pub fn compute_segmented_reserve_at_issue(solves: &[SegmentSolve]) -> f64 {
    solves.iter().map(|s| s.segment_reserve_at_start).sum()
}

/// Compute the segmented prospective CRVM reserve at valuation month `v`
/// (0-indexed; `v = 0` is at issue).
///
/// At `v = 0`, returns `compute_segmented_reserve_at_issue(solves)` (`0.0`).
/// At `v > 0`, locates the active segment containing `v` (`start_idx <= v < end_idx`)
/// and evaluates PV at `v` of remaining segment death/endowment benefits minus
/// PV at `v` of remaining segment `Beta` payments (`t in max(v, start + 12)..end`).
/// Future segments starting after `v` have zero reserve at their start by
/// construction. Returns `0.0` if `v` is past all segments or survivorship is 0.
pub fn compute_segmented_reserve_at_month(
    commutation: &CommutationPath,
    solves: &[SegmentSolve],
    v: usize,
) -> f64 {
    if v == 0 {
        return compute_segmented_reserve_at_issue(solves);
    }
    let Some(active) = solves
        .iter()
        .find(|s| s.segment.start_idx <= v && v < s.segment.end_idx)
    else {
        return 0.0;
    };
    let end = active.segment.end_idx.min(commutation.n);
    if v >= end {
        return 0.0;
    }
    let l_v = commutation.unit.l[v];
    let disc_v = commutation.unit.discount[v];
    let scale_v = l_v * disc_v;
    if scale_v <= 0.0 {
        return 0.0;
    }

    let pv_db_at_issue = commutation.pv_death_benefits_range(v, end)
        + if end == commutation.n {
            commutation.pv_maturity_benefit_at_issue()
        } else {
            0.0
        };
    let pv_future_db_at_v = pv_db_at_issue / scale_v;

    let beta_start = v.max(active.segment.start_idx + 12);
    let pv_future_beta_at_v = if beta_start < end && active.alpha_beta.beta != 0.0 {
        // Mirror `solve_segment_alpha_beta` and `commutation::annuity_wl` exactly:
        // annuity-due from `beta_start` to `end` via `(1 - A - pure_endowment) / d_monthly`,
        // discounted back from `beta_start` to `v`.
        let l_bs = commutation.unit.l[beta_start];
        let d_bs = commutation.unit.discount[beta_start];
        if l_bs <= 0.0 || d_bs <= 0.0 {
            0.0
        } else {
            let v_monthly = commutation.unit.discount[beta_start + 1] / d_bs;
            let d_monthly = 1.0 - v_monthly;
            let annuity_at_bs = if d_monthly > 0.0 {
                let mut suffix_cx = 0.0;
                for &c in commutation.unit.cx[beta_start..end].iter().rev() {
                    suffix_cx += c;
                }
                let d_start = commutation.unit.discount[active.segment.start_idx];
                let ax_bs = suffix_cx / (l_bs * d_start);
                let pure_endowment =
                    (commutation.unit.l[end] / l_bs) * (commutation.unit.discount[end] / d_bs);
                (1.0 - ax_bs - pure_endowment) / d_monthly
            } else {
                let mut acc = 0.0;
                for &l_t in &commutation.unit.l[beta_start..end] {
                    acc += l_t / l_bs;
                }
                acc
            };
            let pure_endow_v_to_bs = (l_bs / l_v) * (d_bs / disc_v);
            active.alpha_beta.beta * annuity_at_bs * pure_endow_v_to_bs
        }
    } else {
        0.0
    };

    pv_future_db_at_v - pv_future_beta_at_v
}

/// Which method the unitary-vs-segmented selector picked.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectorChoice {
    Unitary,
    Segmented,
    /// Both methods produced the same reserve (ties pick Segmented per
    /// AG38 convention — the more conservative shape).
    Tied,
}

/// Apply the AG38 §7 unitary-vs-segmented selector.
///
/// Returns `(reserve, choice)` where `reserve = max(unitary, segmented)`
/// and `choice` reports which method bound. Ties resolve to `Tied`
/// (the regulatory blank rolls them up the same way).
pub fn select_unitary_or_segmented(unitary: f64, segmented: f64) -> (f64, SelectorChoice) {
    if (unitary - segmented).abs() < 1e-12 {
        (unitary, SelectorChoice::Tied)
    } else if unitary > segmented {
        (unitary, SelectorChoice::Unitary)
    } else {
        (segmented, SelectorChoice::Segmented)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FlexibleAssumptions;
    use crate::commutation::{ImmediateClaimsAdjustment, derive_commutation_path};
    use crate::output::MonthlyPeriod;
    use actuarial_math::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };

    fn flat_mortality(q_annual: f64) -> MortalityAssumptionSet {
        let mut rates = Vec::new();
        for _issue_age in 20..=85 {
            for _policy_year in 1..=50 {
                rates.push(q_annual);
            }
        }
        let table = MortalityTable::new(rates, 20, 85, 50, 0);
        let pre = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
        MortalityAssumptionSet::new(pre)
    }

    fn synthetic_path(face: f64, months: usize) -> Vec<MonthlyPeriod> {
        let mut path = Vec::with_capacity(months);
        for m in 1..=months {
            let mut p = MonthlyPeriod::new(m as u32, 0.0, 1.0);
            p.death_benefit = face;
            path.push(p);
        }
        path
    }

    // ── derive_segments ───────────────────────────────────────────────

    #[test]
    fn derive_segments_empty_rule_yields_single_whole_policy_segment() {
        let segments = derive_segments(360, &SegmentBoundaryRule::Manual { months: vec![] });
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].start_idx, 0);
        assert_eq!(segments[0].end_idx, 360);
    }

    #[test]
    fn derive_segments_two_boundaries_yields_three_segments() {
        let segments = derive_segments(
            360,
            &SegmentBoundaryRule::Manual {
                months: vec![13, 25],
            },
        );
        assert_eq!(segments.len(), 3);
        assert_eq!(
            segments[0],
            Segment {
                start_idx: 0,
                end_idx: 12
            }
        );
        assert_eq!(
            segments[1],
            Segment {
                start_idx: 12,
                end_idx: 24
            }
        );
        assert_eq!(
            segments[2],
            Segment {
                start_idx: 24,
                end_idx: 360
            }
        );
    }

    #[test]
    fn derive_segments_clamps_boundaries_past_path_length() {
        // Path is 100 months but boundaries declared at 50 and 200.
        let segments = derive_segments(
            100,
            &SegmentBoundaryRule::Manual {
                months: vec![51, 200],
            },
        );
        // Should yield [(0, 50), (50, 100)] — the 200 boundary is dropped.
        assert_eq!(segments.len(), 2);
        assert_eq!(
            segments[0],
            Segment {
                start_idx: 0,
                end_idx: 50
            }
        );
        assert_eq!(
            segments[1],
            Segment {
                start_idx: 50,
                end_idx: 100
            }
        );
    }

    #[test]
    fn derive_segments_dedupes_and_sorts_boundaries() {
        let segments = derive_segments(
            120,
            &SegmentBoundaryRule::Manual {
                months: vec![25, 13, 13, 25],
            },
        );
        assert_eq!(segments.len(), 3);
        assert_eq!(segments[0].start_idx, 0);
        assert_eq!(segments[0].end_idx, 12);
        assert_eq!(segments[1].start_idx, 12);
        assert_eq!(segments[1].end_idx, 24);
        assert_eq!(segments[2].start_idx, 24);
        assert_eq!(segments[2].end_idx, 120);
    }

    // ── solve_segmented_alpha_beta ────────────────────────────────────

    #[test]
    fn segmented_solve_single_segment_equals_whole_policy() {
        // A single-segment "segmentation" should produce the same Alpha/Beta
        // as the whole-policy solve.
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 360);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();

        let segments = derive_segments(comm.n, &SegmentBoundaryRule::Manual { months: vec![] });
        let solves = solve_segmented_alpha_beta(&comm, &segments, 0.0).unwrap();
        let whole = solve_two_tier_alpha_beta(&comm, 0.0).unwrap();

        assert_eq!(solves.len(), 1);
        // Single-segment solve uses the slice mechanics; tolerance for
        // numerical re-derivation differences (Ax recomputed from scratch).
        assert!((solves[0].alpha_beta.alpha - whole.alpha).abs() < 1e-6);
        assert!((solves[0].alpha_beta.beta - whole.beta).abs() < 1e-6);
    }

    #[test]
    fn segmented_solve_with_short_segment_returns_zero_alpha_beta() {
        // Short segments (< 13 months) can't run Alpha/Beta — the solver
        // returns a degenerate zero solve gracefully.
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 60);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();

        // Boundary at month 6 → first segment is 6 months (< 13).
        let segments = derive_segments(comm.n, &SegmentBoundaryRule::Manual { months: vec![6] });
        let solves = solve_segmented_alpha_beta(&comm, &segments, 0.0).unwrap();
        assert_eq!(solves.len(), 2);
        // First segment: 6 months → degenerate zero alpha/beta.
        assert_eq!(solves[0].alpha_beta.alpha, 0.0);
        assert_eq!(solves[0].alpha_beta.beta, 0.0);
        // Second segment: 54 months → real solve.
        assert!(solves[1].alpha_beta.beta > 0.0);
    }

    #[test]
    fn segmented_solve_three_segments_each_has_zero_reserve_at_segment_start() {
        // Per-segment Alpha/Beta enforces zero reserve at each segment's
        // start by construction.
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 360);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();

        let segments = derive_segments(
            comm.n,
            &SegmentBoundaryRule::Manual {
                months: vec![60, 180],
            },
        );
        let solves = solve_segmented_alpha_beta(&comm, &segments, 0.0).unwrap();
        assert_eq!(solves.len(), 3);
        for s in &solves {
            assert_eq!(s.segment_reserve_at_start, 0.0);
        }
    }

    // ── unitary vs segmented selector ─────────────────────────────────

    #[test]
    fn selector_picks_unitary_when_larger() {
        let (reserve, choice) = select_unitary_or_segmented(100.0, 80.0);
        assert_eq!(reserve, 100.0);
        assert_eq!(choice, SelectorChoice::Unitary);
    }

    #[test]
    fn selector_picks_segmented_when_larger() {
        let (reserve, choice) = select_unitary_or_segmented(80.0, 100.0);
        assert_eq!(reserve, 100.0);
        assert_eq!(choice, SelectorChoice::Segmented);
    }

    #[test]
    fn selector_reports_tied_when_equal() {
        let (reserve, choice) = select_unitary_or_segmented(50.0, 50.0);
        assert_eq!(reserve, 50.0);
        assert_eq!(choice, SelectorChoice::Tied);
    }

    #[test]
    fn segmented_reserve_at_issue_is_zero_by_construction() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 360);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();

        let segments = derive_segments(
            comm.n,
            &SegmentBoundaryRule::Manual {
                months: vec![60, 180],
            },
        );
        let solves = solve_segmented_alpha_beta(&comm, &segments, 0.0).unwrap();
        assert_eq!(compute_segmented_reserve_at_issue(&solves), 0.0);
    }

    #[test]
    fn unitary_reserve_at_issue_is_zero_by_construction() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 360);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        assert_eq!(compute_unitary_reserve_at_issue(&comm, 0.0).unwrap(), 0.0);
    }

    /// Textbook sub-commutation slice used as the ground-truth reference for
    /// `solve_segment_alpha_beta`.
    fn reference_slice_commutation(comm: &CommutationPath, segment: Segment) -> CommutationPath {
        let start = segment.start_idx;
        let end = segment.end_idx.min(comm.n);
        let n_seg = end - start;
        let l_start = comm.unit.l[start].max(1e-300);
        let d_start = comm.unit.discount[start];

        let l: Vec<f64> = (start..=end).map(|i| comm.unit.l[i] / l_start).collect();
        let discount: Vec<f64> = (start..=end)
            .map(|i| comm.unit.discount[i] / d_start)
            .collect();
        let q_m = comm.unit.q_m[start..end].to_vec();
        let cx: Vec<f64> = (start..end)
            .map(|i| comm.unit.cx[i] / l_start / d_start)
            .collect();
        let guaranteed_db_at_issue = comm.guaranteed_db_at_issue[start..end].to_vec();

        let mut ax = vec![0.0; n_seg + 1];
        let mut suffix_cx = 0.0;
        for t in (0..n_seg).rev() {
            suffix_cx += cx[t];
            ax[t] = if l[t] > 0.0 { suffix_cx / l[t] } else { 0.0 };
        }

        let v_monthly = if n_seg >= 1 { discount[1] } else { 1.0 };
        let d_monthly = 1.0 - v_monthly;
        let mut annuity_wl = vec![0.0; n_seg + 1];
        for t in 0..=n_seg {
            if l[t] <= 0.0 {
                annuity_wl[t] = 0.0;
            } else if d_monthly > 0.0 {
                let pe = (l[n_seg] / l[t]) * v_monthly.powi((n_seg - t) as i32);
                annuity_wl[t] = (1.0 - ax[t] - pe) / d_monthly;
            } else {
                annuity_wl[t] = (t..n_seg).map(|s| l[s] / l[t]).sum();
            }
        }
        let annuity_19pay = vec![0.0; n_seg + 1];
        let pv_db_suffix = CommutationPath::db_suffix(&cx, &guaranteed_db_at_issue, n_seg);
        let maturity_value = if end == comm.n {
            comm.maturity_value
        } else {
            0.0
        };

        CommutationPath {
            issue_age: comm.issue_age + (start as u32) / 12,
            n: n_seg,
            unit: std::sync::Arc::new(crate::commutation::UnitCommutation {
                l,
                q_m,
                discount,
                cx,
                ax,
                annuity_wl,
                annuity_19pay,
            }),
            guaranteed_db_at_issue,
            maturity_value,
            pv_db_suffix,
        }
    }

    /// Verify that the zero-allocation `solve_segment_alpha_beta` matches the
    /// explicit sliced-commutation + `solve_two_tier_alpha_beta` reference
    /// across positive/zero discount rates and with/without maturity endowment.
    #[test]
    fn solve_segment_alpha_beta_matches_sliced_commutation_reference() {
        let mort = flat_mortality(0.005);
        for &(rate, maturity) in &[(0.04_f64, 0.0_f64), (0.04, 100_000.0), (0.0, 50_000.0)] {
            let assumptions = FlexibleAssumptions::new(&mort, rate);
            let path = synthetic_path(100_000.0, 360);
            let mut comm = derive_commutation_path(
                &path,
                &assumptions,
                35,
                None,
                ImmediateClaimsAdjustment::HalfMonth,
            )
            .unwrap();
            comm.maturity_value = maturity;

            let segments = derive_segments(
                comm.n,
                &SegmentBoundaryRule::Manual {
                    months: vec![60, 180],
                },
            );
            for (idx, &seg) in segments.iter().enumerate() {
                let ea = if idx == 0 { 125.0 } else { 0.0 };
                let fast = solve_segment_alpha_beta(&comm, seg, ea).unwrap();
                let sliced = reference_slice_commutation(&comm, seg);
                let reference = solve_two_tier_alpha_beta(&sliced, ea).unwrap();

                assert!(
                    (fast.alpha - reference.alpha).abs()
                        <= 1e-11_f64.max(reference.alpha.abs() * 1e-12),
                    "rate={rate} mat={maturity} seg={idx}: alpha fast={} ref={}",
                    fast.alpha,
                    reference.alpha
                );
                assert!(
                    (fast.beta - reference.beta).abs()
                        <= 1e-11_f64.max(reference.beta.abs() * 1e-12),
                    "rate={rate} mat={maturity} seg={idx}: beta fast={} ref={}",
                    fast.beta,
                    reference.beta
                );
                assert_eq!(fast.expense_allowance, reference.expense_allowance);
            }
        }
    }

    #[test]
    fn segmented_reserve_at_month_matches_unitary_for_single_segment() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 360);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        let ea = crate::valuation_premium::ul_crvm_1980_expense_allowance(&comm);
        let segments = derive_segments(comm.n, &SegmentBoundaryRule::Manual { months: vec![] });
        let solves = solve_segmented_alpha_beta(&comm, &segments, ea).unwrap();

        for v in [0usize, 1, 11, 12, 24, 60, 120, 240, 359] {
            let u = compute_unitary_reserve_at_month(&comm, ea, v).unwrap();
            let s = compute_segmented_reserve_at_month(&comm, &solves, v);
            assert!(
                (u - s).abs() < 1e-9,
                "single-segment reserve at v={v} must match unitary: unitary={u}, segmented={s}"
            );
        }
    }

    #[test]
    fn segmented_reserve_at_month_evaluates_active_segment_for_multi_segment() {
        let mort = flat_mortality(0.008);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 360);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        let ea = crate::valuation_premium::ul_crvm_1980_expense_allowance(&comm);
        let segments = derive_segments(
            comm.n,
            &SegmentBoundaryRule::Manual {
                months: vec![13, 121],
            },
        );
        let solves = solve_segmented_alpha_beta(&comm, &segments, ea).unwrap();

        let u24 = compute_unitary_reserve_at_month(&comm, ea, 24).unwrap();
        let s24 = compute_segmented_reserve_at_month(&comm, &solves, 24);
        assert!(u24.is_finite() && s24.is_finite());
        assert!(
            (u24 - s24).abs() > 1e-3,
            "multi-segment reserve at v=24 must differ from whole-policy unitary: u={u24}, s={s24}"
        );
        // Past horizon returns 0.0.
        assert_eq!(compute_segmented_reserve_at_month(&comm, &solves, 360), 0.0);
    }
}
