//! Deficiency-overlay primitive for the recipe framework's slot 5.
//!
//! ## What deficiency means
//!
//! UL-CRVM (and traditional CRVM) require an *alternate-minimum* reserve
//! comparison when the carrier's gross premium falls below the basic-basis
//! valuation premium (Beta). The intuition: if the carrier is charging
//! less than the "actuarially required" premium, they may be underpricing
//! mortality and need an additional reserve cushion. The cushion is sized
//! by re-running the entire reserve calculation under the alternate-
//! minimum mortality table and interest rate (typically more conservative
//! than the basic basis) and taking `max(0, alt_min − basic)`.
//!
//! ## Why this slot is recursive
//!
//! The deficiency overlay re-evaluates the *whole recipe* under a
//! different basis. Phase 0–3's slots all apply to the alt-min run too:
//! same projections (at-issue and reprojected), same Alpha/Beta solver
//! against the alt-min commutation, same r-ratio adequacy check, same
//! floor stack. A non-recursive design would force three new slots
//! (alt-min projections + alt-min premium + alt-min comparison) — the
//! recursion subsumes all of that.
//!
//! ## Phase 4 scope
//!
//! Phase 4 ships only the deficiency-addition math. The engine's reserve-
//! dispatch layer (Phase 5) will:
//!
//! 1. Solve the basic recipe → `basic_reserve`, `valuation_premium_beta`.
//! 2. If `recipe.requires_alt_min_basis()` is `Some(assumption_set)`, swap in
//!    the alt-min assumption set, re-solve the same recipe → `alt_min_reserve`.
//! 3. Call `compute_deficiency_addition` with both reserves + gross
//!    premium + Beta to get the addition.
//! 4. Add to `basic_reserve`, then apply the floor stack.
//!
//! ## One-sided overlay
//!
//! `compute_deficiency_addition` is `max(0, gap)` — the deficiency reserve
//! never *reduces* the basic reserve, only ever adds to it. This matches
//! the regulatory intent: the alt-min basis exists to catch deficient
//! gross premiums, not to lower reserves when alt-min happens to be
//! cheaper than basic (which can happen on shorter durations / specific
//! mortality crossovers).

/// Per-policy context for evaluating the deficiency overlay at a given
/// valuation date.
#[derive(Debug, Clone, Copy)]
pub struct DeficiencyContext {
    /// Reserve under the basic basis — output of the recipe's full
    /// solve before the deficiency overlay is applied.
    pub basic_reserve: f64,
    /// Reserve under the alt-min basis — output of re-running the same
    /// recipe with the alt-min assumption set. The engine produces this
    /// only when `recipe.requires_alt_min_basis()` is `Some`.
    pub alt_min_reserve: f64,
    /// Gross premium charged on the policy, expressed on the SAME
    /// periodicity as `valuation_premium_beta`. The dispatcher passes the
    /// level MONTHLY equivalent (`gross_annual_premium / 12`) because Beta
    /// comes out of the monthly commutation as a per-month premium
    /// (deficient-premium golden fix, 2026-07-15 — the pre-fix caller
    /// passed the ANNUAL gross against the monthly Beta, a ×12 bias that
    /// made the gate unreachable).
    pub gross_premium: f64,
    /// The basic-basis Beta valuation premium from the Alpha/Beta solver
    /// (per month — the commutation's annuity units). When
    /// `gross_premium < valuation_premium_beta` on the shared periodicity,
    /// the policy is deficient and the alt-min overlay applies.
    pub valuation_premium_beta: f64,
}

/// Compute the deficiency reserve addition.
///
/// Returns `0.0` when the policy is not deficient (`gross_premium ≥ Beta`)
/// or when the alt-min reserve does not exceed the basic reserve. Otherwise
/// returns `alt_min_reserve − basic_reserve`.
///
/// The two-clause structure is essential:
///
/// 1. **"Is deficient?" gate** (`gross_premium < Beta`) — without this,
///    every policy where the alt-min basis happens to produce a higher
///    reserve would carry a deficiency cushion, including policies with
///    fully-priced gross premiums. The gate ensures the cushion only
///    applies where the carrier is actually charging less than the
///    actuarially required premium.
///
/// 2. **`max(0, gap)` floor** — the alt-min basis is conservative *on
///    average* but on specific durations/mortality crossovers it can
///    produce a smaller reserve than the basic basis. The deficiency
///    overlay is one-sided: it never reduces the basic reserve.
pub fn compute_deficiency_addition(ctx: &DeficiencyContext) -> f64 {
    if ctx.gross_premium >= ctx.valuation_premium_beta {
        return 0.0;
    }
    (ctx.alt_min_reserve - ctx.basic_reserve).max(0.0)
}

// ---------------------------------------------------------------------------
// xxx-axxx (REQ-440, DEC-405): Regulation XXX per-segment deficiency
// ---------------------------------------------------------------------------

use crate::commutation::CommutationPath;
use crate::segmentation::SegmentSolve;

/// Per-segment audit detail for the segmented deficiency addition.
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentDeficiencyDetail {
    /// 0-indexed segment bounds within the at-issue path (start inclusive,
    /// end exclusive) — mirrors `Segment`.
    pub start_idx: usize,
    pub end_idx: usize,
    /// The segment's deficiency-basis Beta (level monthly, from the
    /// deficiency-basis per-segment Alpha/Beta solve — REQ-441).
    pub deficiency_beta: f64,
    /// Whether the gate premium sits strictly below this segment's Beta
    /// (a per-segment PRODUCT property, independent of the valuation
    /// month; months before v simply don't contribute PV).
    pub deficient: bool,
    /// PV at v of this segment's shortfall months (0 when not deficient
    /// or when the segment ends before v).
    pub pv_shortfall: f64,
}

/// Result of [`compute_segmented_deficiency_addition`].
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentedDeficiencyResult {
    /// The deficiency reserve addition at v — the sum of the per-segment
    /// PV shortfalls. Always ≥ 0.
    pub addition: f64,
    /// Per-segment decomposition, in segment order (audit surface —
    /// REQ-443).
    pub per_segment: Vec<SegmentDeficiencyDetail>,
}

/// Compute the Regulation XXX per-segment deficiency addition (DEC-405):
///
/// ```text
/// addition(v) = Σ_{t=v}^{n-1} max(0, β_def_seg(t) − gate) · (l[t]/l[v]) · (D[t]/D[v])
/// ```
///
/// where `β_def_seg(t)` is the deficiency-basis Beta of the segment
/// containing month `t+1`, and `l` / `D` come from the DEFICIENCY-basis
/// whole-path commutation (survivorship and discount rebased to the
/// valuation month v). Beta receipts are annuity-due — start-of-month
/// factors, matching the commutation's `l[t]` / `discount[t]` convention.
///
/// Conventions (spec design §4.1):
/// - **Strict inequality per segment**: `gate ≥ β` contributes zero
///   (parity with [`compute_deficiency_addition`]'s boundary semantics).
/// - **Degenerate segments** (< 13 months ⇒ zero Alpha/Beta solve)
///   contribute zero naturally (`max(0, 0 − gate) = 0` for gate ≥ 0).
/// - A valuation month at or past the path end returns a zero result.
/// - Each segment's Beta applies to ALL its months — no segment-year-1
///   Alpha treatment (DEC-405, actuary sign-off at T-482).
pub fn compute_segmented_deficiency_addition(
    def_commutation: &CommutationPath,
    def_segment_solves: &[SegmentSolve],
    gate_monthly: f64,
    valuation_month_index: usize,
) -> SegmentedDeficiencyResult {
    let n = def_commutation.n;
    let v = valuation_month_index;
    let mut per_segment = Vec::with_capacity(def_segment_solves.len());
    let mut addition = 0.0;

    let (l_v, d_v) = if v < n {
        (def_commutation.unit.l[v], def_commutation.unit.discount[v])
    } else {
        (0.0, 0.0) // sentinel — every segment PV below is forced to 0
    };

    for solve in def_segment_solves {
        let beta = solve.alpha_beta.beta;
        let shortfall = (beta - gate_monthly).max(0.0);
        let deficient = shortfall > 0.0;
        let mut pv = 0.0;
        if deficient && v < n && l_v > 0.0 && d_v > 0.0 {
            let from = solve.segment.start_idx.max(v);
            let to = solve.segment.end_idx.min(n);
            let inv_denom = 1.0 / (l_v * d_v);
            let scale = shortfall * inv_denom;
            for t in from..to {
                pv += scale * def_commutation.unit.l[t] * def_commutation.unit.discount[t];
            }
        }
        addition += pv;
        per_segment.push(SegmentDeficiencyDetail {
            start_idx: solve.segment.start_idx,
            end_idx: solve.segment.end_idx,
            deficiency_beta: beta,
            deficient,
            pv_shortfall: pv,
        });
    }

    SegmentedDeficiencyResult {
        addition,
        per_segment,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(basic: f64, alt_min: f64, gross: f64, beta: f64) -> DeficiencyContext {
        DeficiencyContext {
            basic_reserve: basic,
            alt_min_reserve: alt_min,
            gross_premium: gross,
            valuation_premium_beta: beta,
        }
    }

    #[test]
    fn not_deficient_when_gross_above_beta() {
        // Gross premium 1500 > Beta 1133 → no deficiency, even though
        // alt-min would have produced a higher reserve.
        let result = compute_deficiency_addition(&ctx(13_000.0, 14_500.0, 1500.0, 1133.0));
        assert_eq!(result, 0.0);
    }

    #[test]
    fn not_deficient_when_gross_equals_beta() {
        // Boundary: gross == Beta is NOT deficient. The strict inequality
        // matters — a policy charging exactly Beta is "fully priced".
        let result = compute_deficiency_addition(&ctx(13_000.0, 14_500.0, 1133.0, 1133.0));
        assert_eq!(result, 0.0);
    }

    #[test]
    fn deficient_with_alt_min_higher_returns_gap() {
        // Gross 800 < Beta 1133 → deficient. Alt-min reserve 14,500 vs
        // basic 13,000 → gap of 1500.
        let result = compute_deficiency_addition(&ctx(13_000.0, 14_500.0, 800.0, 1133.0));
        assert!((result - 1500.0).abs() < 1e-12);
    }

    #[test]
    fn deficient_with_alt_min_lower_clamped_to_zero() {
        // Gross 800 < Beta 1133 → deficient, but alt-min 12,000 < basic
        // 13,000. The max(0, ...) clamp ensures no negative addition.
        let result = compute_deficiency_addition(&ctx(13_000.0, 12_000.0, 800.0, 1133.0));
        assert_eq!(result, 0.0);
    }

    #[test]
    fn deficient_with_zero_alt_min_clamped() {
        // Pathological: alt-min reserve is zero (e.g. policy near
        // maturity). gap = -basic_reserve, clamped to 0.
        let result = compute_deficiency_addition(&ctx(5000.0, 0.0, 0.0, 1000.0));
        assert_eq!(result, 0.0);
    }

    #[test]
    fn deficient_with_negative_basic_reserve_returns_full_alt_min() {
        // GAAP / fair-value bases can have negative basic reserves
        // (PV of expected profits). When deficient and alt-min > basic
        // (e.g. -500 vs 200), the gap is 700 — overlay correctly closes
        // a negative basic up to the alt-min level.
        let result = compute_deficiency_addition(&ctx(-500.0, 200.0, 100.0, 1000.0));
        assert!((result - 700.0).abs() < 1e-12);
    }

    #[test]
    fn deficient_zero_premium_treated_as_deficient() {
        // gross_premium = 0 (paid-up, single premium fully spent, etc.).
        // 0 < any positive Beta → deficient.
        let result = compute_deficiency_addition(&ctx(1000.0, 1500.0, 0.0, 1100.0));
        assert!((result - 500.0).abs() < 1e-12);
    }

    #[test]
    fn deficiency_is_continuous_at_beta_boundary() {
        // Just below Beta: gap is observable. Just at Beta: zero. The
        // jump is intentional and matches regulatory intent — deficiency
        // is a categorical determination ("is gross < Beta?"), not a
        // continuous penalty.
        let just_below = compute_deficiency_addition(&ctx(13_000.0, 14_500.0, 1132.99, 1133.0));
        let at_beta = compute_deficiency_addition(&ctx(13_000.0, 14_500.0, 1133.0, 1133.0));
        assert!(just_below > 0.0);
        assert_eq!(at_beta, 0.0);
    }

    // ── xxx-axxx (T-452): per-segment deficiency arithmetic ──────────────

    use crate::commutation::CommutationPath;
    use crate::segmentation::{Segment, SegmentSolve};
    use crate::valuation_premium::AlphaBeta;

    /// Flat-mortality, flat-discount synthetic commutation: q_m and the
    /// monthly discount factor are constant, so l[t] = (1−q)^t and
    /// D[t] = v_m^t — hand-computable geometric series.
    fn flat_commutation(n: usize, q_m: f64, i_annual: f64) -> CommutationPath {
        let v_m = (1.0 + i_annual).powf(-1.0 / 12.0);
        let mut l = Vec::with_capacity(n);
        let mut discount = Vec::with_capacity(n);
        for t in 0..n {
            l.push((1.0 - q_m).powi(t as i32));
            discount.push(v_m.powi(t as i32));
        }
        CommutationPath {
            issue_age: 45,
            n,
            unit: std::sync::Arc::new(crate::commutation::UnitCommutation {
                l,
                q_m: vec![q_m; n],
                discount,
                cx: vec![0.0; n],
                ax: vec![0.0; n],
                annuity_wl: vec![0.0; n],
                annuity_19pay: vec![0.0; n],
            }),
            guaranteed_db_at_issue: vec![0.0; n],
            maturity_value: 0.0,
            pv_db_suffix: vec![0.0; n + 1],
        }
    }

    fn seg_solve(start: usize, end: usize, beta: f64) -> SegmentSolve {
        SegmentSolve {
            segment: Segment {
                start_idx: start,
                end_idx: end,
            },
            alpha_beta: AlphaBeta {
                alpha: 0.0,
                beta,
                expense_allowance: 0.0,
            },
            segment_reserve_at_start: 0.0,
        }
    }

    /// Hand sum of the shortfall annuity over [from, to) rebased to v.
    fn hand_pv(c: &CommutationPath, shortfall: f64, from: usize, to: usize, v: usize) -> f64 {
        (from.max(v)..to.min(c.n))
            .map(|t| {
                shortfall * (c.unit.l[t] / c.unit.l[v]) * (c.unit.discount[t] / c.unit.discount[v])
            })
            .sum()
    }

    #[test]
    fn segmented_no_deficient_segment_is_zero() {
        let c = flat_commutation(120, 0.001, 0.04);
        let solves = vec![seg_solve(0, 60, 10.0), seg_solve(60, 120, 12.0)];
        let r = compute_segmented_deficiency_addition(&c, &solves, 15.0, 0);
        assert_eq!(r.addition, 0.0);
        assert!(
            r.per_segment
                .iter()
                .all(|d| !d.deficient && d.pv_shortfall == 0.0)
        );
    }

    #[test]
    fn segmented_gate_equal_to_beta_is_zero() {
        // Strict inequality: gate == β contributes nothing (parity with
        // not_deficient_when_gross_equals_beta above).
        let c = flat_commutation(120, 0.001, 0.04);
        let solves = vec![seg_solve(0, 120, 15.0)];
        let r = compute_segmented_deficiency_addition(&c, &solves, 15.0, 0);
        assert_eq!(r.addition, 0.0);
        assert!(!r.per_segment[0].deficient);
    }

    #[test]
    fn segmented_single_deficient_segment_matches_hand_annuity() {
        // One whole-policy segment, flat shortfall of 5/month: the
        // addition is 5 × the rebased survivorship-discount annuity.
        let c = flat_commutation(240, 0.002, 0.04);
        let solves = vec![seg_solve(0, 240, 20.0)];
        let r = compute_segmented_deficiency_addition(&c, &solves, 15.0, 0);
        let want = hand_pv(&c, 5.0, 0, 240, 0);
        assert!(
            (r.addition - want).abs() < 1e-9,
            "addition {} vs hand {}",
            r.addition,
            want
        );
        assert!(r.per_segment[0].deficient);
    }

    #[test]
    fn segmented_mid_segment_valuation_counts_only_future_months() {
        // v = 30 sits inside segment 1 (0..60): only months 30..60 of that
        // segment and all of segment 2 contribute, rebased to v.
        let c = flat_commutation(120, 0.001, 0.04);
        let solves = vec![seg_solve(0, 60, 18.0), seg_solve(60, 120, 25.0)];
        let v = 30;
        let r = compute_segmented_deficiency_addition(&c, &solves, 15.0, v);
        let want = hand_pv(&c, 3.0, 0, 60, v) + hand_pv(&c, 10.0, 60, 120, v);
        assert!(
            (r.addition - want).abs() < 1e-9,
            "addition {} vs hand {}",
            r.addition,
            want
        );
        // Segment 1's PV covers only its post-v months.
        assert!((r.per_segment[0].pv_shortfall - hand_pv(&c, 3.0, 0, 60, v)).abs() < 1e-9);
    }

    #[test]
    fn segmented_valuation_past_all_segments_is_zero() {
        let c = flat_commutation(120, 0.001, 0.04);
        let solves = vec![seg_solve(0, 120, 20.0)];
        // v beyond the path: zero result, but the per-segment audit still
        // reports the (state-independent) deficient flag.
        let r = compute_segmented_deficiency_addition(&c, &solves, 5.0, 120);
        assert_eq!(r.addition, 0.0);
        assert!(r.per_segment[0].deficient);
        assert_eq!(r.per_segment[0].pv_shortfall, 0.0);
    }

    #[test]
    fn segmented_degenerate_short_segment_contributes_zero() {
        // A < 13-month segment gets the zero Alpha/Beta solve — its β = 0
        // sits at or below any non-negative gate, so it contributes 0.
        let c = flat_commutation(120, 0.001, 0.04);
        let solves = vec![seg_solve(0, 6, 0.0), seg_solve(6, 120, 20.0)];
        let r = compute_segmented_deficiency_addition(&c, &solves, 15.0, 0);
        assert!(!r.per_segment[0].deficient);
        assert_eq!(r.per_segment[0].pv_shortfall, 0.0);
        let want = hand_pv(&c, 5.0, 6, 120, 0);
        assert!((r.addition - want).abs() < 1e-9);
    }

    #[test]
    fn segmented_addition_weakly_increases_as_gate_falls() {
        // Lowering the gate premium can only add shortfall — the addition
        // is monotone non-increasing in the gate.
        let c = flat_commutation(240, 0.002, 0.04);
        let solves = vec![seg_solve(0, 120, 18.0), seg_solve(120, 240, 22.0)];
        let mut prev = f64::NEG_INFINITY;
        for gate in [25.0, 22.0, 20.0, 18.0, 10.0, 0.0] {
            let r = compute_segmented_deficiency_addition(&c, &solves, gate, 12);
            assert!(
                r.addition >= prev - 1e-12,
                "addition {} at gate {} fell below {} at the higher gate",
                r.addition,
                gate,
                prev
            );
            prev = r.addition;
        }
    }

    #[test]
    fn segmented_per_segment_sums_to_addition() {
        let c = flat_commutation(240, 0.0015, 0.0425);
        let solves = vec![
            seg_solve(0, 12, 0.0),
            seg_solve(12, 120, 19.0),
            seg_solve(120, 240, 23.0),
        ];
        let r = compute_segmented_deficiency_addition(&c, &solves, 16.0, 24);
        let sum: f64 = r.per_segment.iter().map(|d| d.pv_shortfall).sum();
        assert!((r.addition - sum).abs() < 1e-12);
    }
}
