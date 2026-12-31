//! Balance-sheet offset primitives for the recipe framework's slot 7.
//!
//! Offsets are signed additions applied *after* the floor stack to
//! produce Net Statutory Liability (NSL). Same arithmetic shape as
//! floors (a `max()`-stack vs a `sum()`-stack) but they roll up to
//! different lines on the regulatory blank — keeping floors and offsets
//! in separate slots gives the audit output the right shape for free.
//!
//! ## Phase 5 scope
//!
//! - **`DeferredPremiumAsset { modal_factor }`** — the unearned portion
//!   of the current modal premium, treated as an asset on the balance
//!   sheet (negative liability). Per the guide's Stage 8:
//!
//!   ```text
//!   DPA = -((premiums_per_year - month_in_year) / premiums_per_year) × gross_annual_premium
//!   ```
//!
//!   For a monthly-pay policy in month 4: `(12 − 4) / 12 = 0.667`, so
//!   `DPA = -0.667 × annual_premium` (a $755.54 credit on a $1,133.31
//!   annual premium, matching the guide's worked example).
//!
//! Future phases extend with `UnearnedPremiumReserve` (term products),
//! `Modco` (modified-coinsurance treaties), and `Coinsurance` (ceded
//! reserve credits).

use crate::reserve_recipe::{ModalFactor, OffsetKind, OffsetsSpec};

/// Per-policy context required to evaluate the offset stack at a given
/// valuation date.
#[derive(Debug, Clone, Copy)]
pub struct OffsetContext {
    /// Gross annual premium charged on the policy.
    pub gross_annual_premium: f64,
    /// Number of premium payments per year (1 = annual, 4 = quarterly,
    /// 12 = monthly). Drives the `LevelModal` factor `1 / premium_mode`.
    pub premium_mode: u32,
    /// Current 0-indexed month within the policy year (0 through
    /// `premium_mode - 1` for the months when premiums fall, or any
    /// 0-11 month within a calendar year). The DPA's "fraction unearned"
    /// is `(premium_mode − month_in_year) / premium_mode`.
    pub month_in_year: u32,
}

/// Compute the deferred premium asset (DPA) as a signed offset.
///
/// Returns a *negative* number representing the unearned portion of the
/// modal premium, treated as an asset on the balance sheet.
///
/// `DPA = -(premium_mode − month_in_year) / premium_mode × gross_annual_premium`
///
/// Edge cases:
/// - `premium_mode = 0` → returns `0.0` (defensive; degenerate config).
/// - `month_in_year >= premium_mode` → fraction clamps to `0.0`, DPA = 0.
/// - `gross_annual_premium <= 0` → DPA = 0 (no premium = no unearned).
pub fn compute_dpa(ctx: &OffsetContext, modal_factor: &ModalFactor) -> f64 {
    if ctx.premium_mode == 0 || ctx.gross_annual_premium <= 0.0 {
        return 0.0;
    }
    let factor = match modal_factor {
        ModalFactor::LevelModal => 1.0 / ctx.premium_mode as f64,
        ModalFactor::Custom { factor } => *factor,
    };
    // The guide writes:
    //   dpa_factor = (premiums_per_year - month_in_year) / premiums_per_year
    //   modal_gross = gross_annual × modal_factor
    //   DPA = -dpa_factor × modal_gross × premiums_per_year
    //       = -dpa_factor × gross_annual × modal_factor × premiums_per_year
    // For the LevelModal case (modal_factor = 1/premium_mode), the
    // `modal_factor × premium_mode` collapses to 1, leaving:
    //   DPA = -dpa_factor × gross_annual
    // We keep the explicit form here so Custom factors compose correctly.
    let pm = ctx.premium_mode as f64;
    let m_in_y = ctx.month_in_year.min(ctx.premium_mode) as f64;
    let dpa_factor = (pm - m_in_y) / pm;
    -dpa_factor * ctx.gross_annual_premium * factor * pm
}

/// Evaluate a single offset.
pub fn evaluate_offset(offset: &OffsetKind, ctx: &OffsetContext) -> f64 {
    match offset {
        OffsetKind::None => 0.0,
        OffsetKind::DeferredPremiumAsset { modal_factor } => compute_dpa(ctx, modal_factor),
    }
}

/// Result of applying a full offset stack.
#[derive(Debug, Clone, PartialEq)]
pub struct OffsetResult {
    /// Total offset (sum of stack contributions). Typically negative
    /// since DPA reduces the liability.
    pub total: f64,
    /// Per-offset values, in stack order. Captures the audit-line shape
    /// the trace viewer renders.
    pub values: Vec<f64>,
}

/// Apply an ordered offset stack. Returns the sum of all offsets plus
/// per-offset values for audit. Unlike floors (max-stack), offsets sum.
pub fn apply_offset_stack(spec: &OffsetsSpec, ctx: &OffsetContext) -> OffsetResult {
    let mut values = Vec::with_capacity(spec.stack.len());
    let mut total = 0.0;
    for offset in &spec.stack {
        let v = evaluate_offset(offset, ctx);
        values.push(v);
        total += v;
    }
    OffsetResult { total, values }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(annual: f64, mode: u32, month: u32) -> OffsetContext {
        OffsetContext {
            gross_annual_premium: annual,
            premium_mode: mode,
            month_in_year: month,
        }
    }

    // ── DPA math primitive ────────────────────────────────────────────

    #[test]
    fn dpa_at_issue_full_year_unearned() {
        // Month 0 of a monthly-pay policy: nothing earned yet, DPA = -annual.
        let result = compute_dpa(&ctx(1200.0, 12, 0), &ModalFactor::LevelModal);
        assert!((result - (-1200.0)).abs() < 1e-9);
    }

    #[test]
    fn dpa_at_year_end_zero_unearned() {
        // Month 12 (= premium_mode): all earned, DPA = 0.
        let result = compute_dpa(&ctx(1200.0, 12, 12), &ModalFactor::LevelModal);
        assert!(result.abs() < 1e-9);
    }

    #[test]
    fn dpa_monthly_mode_month_4_matches_guide() {
        // The guide's worked example: gross_annual = 1133.31, monthly
        // pay (mode=12), month 4. Expected DPA = -755.54.
        let result = compute_dpa(&ctx(1133.31, 12, 4), &ModalFactor::LevelModal);
        let expected = -((12.0 - 4.0) / 12.0) * 1133.31;
        assert!((result - expected).abs() < 1e-9);
        // Sanity: matches the guide's value to the cent.
        assert!((result - (-755.54)).abs() < 0.01);
    }

    #[test]
    fn dpa_quarterly_mode_progresses_in_steps() {
        // Quarterly mode (4 payments). DPA decreases as quarters progress.
        // Note: month_in_year is interpreted in policy-year months 0-11
        // for monthly mode, but for quarterly we use payment index 0-3.
        // The compute_dpa signature treats month_in_year as the count of
        // payments already received; for quarterly that's 0..3.
        let m0 = compute_dpa(&ctx(1200.0, 4, 0), &ModalFactor::LevelModal);
        let m1 = compute_dpa(&ctx(1200.0, 4, 1), &ModalFactor::LevelModal);
        let m2 = compute_dpa(&ctx(1200.0, 4, 2), &ModalFactor::LevelModal);
        let m3 = compute_dpa(&ctx(1200.0, 4, 3), &ModalFactor::LevelModal);
        let m4 = compute_dpa(&ctx(1200.0, 4, 4), &ModalFactor::LevelModal);
        assert!((m0 - (-1200.0)).abs() < 1e-9);
        assert!((m1 - (-900.0)).abs() < 1e-9); // 3/4 unearned
        assert!((m2 - (-600.0)).abs() < 1e-9); // 2/4 unearned
        assert!((m3 - (-300.0)).abs() < 1e-9); // 1/4 unearned
        assert!(m4.abs() < 1e-9); // fully earned
    }

    #[test]
    fn dpa_annual_mode_only_at_issue() {
        // Annual pay (mode=1): only month 0 has unearned DPA, all other
        // months immediately fully earned.
        let m0 = compute_dpa(&ctx(1200.0, 1, 0), &ModalFactor::LevelModal);
        let m1 = compute_dpa(&ctx(1200.0, 1, 1), &ModalFactor::LevelModal);
        assert!((m0 - (-1200.0)).abs() < 1e-9);
        assert!(m1.abs() < 1e-9);
    }

    #[test]
    fn dpa_custom_modal_factor_overrides_level() {
        // Custom factor of 0.5 (e.g. 6-month pay treated as 1/2-year).
        let result = compute_dpa(&ctx(1200.0, 2, 1), &ModalFactor::Custom { factor: 0.5 });
        // dpa_factor = (2 - 1) / 2 = 0.5
        // DPA = -0.5 × 1200 × 0.5 × 2 = -600
        assert!((result - (-600.0)).abs() < 1e-9);
    }

    #[test]
    fn dpa_zero_premium_returns_zero() {
        let result = compute_dpa(&ctx(0.0, 12, 4), &ModalFactor::LevelModal);
        assert_eq!(result, 0.0);
    }

    #[test]
    fn dpa_zero_mode_returns_zero_defensively() {
        // Degenerate: premium_mode = 0 (paid-up policy). Don't NaN.
        let result = compute_dpa(&ctx(1200.0, 0, 0), &ModalFactor::LevelModal);
        assert_eq!(result, 0.0);
    }

    #[test]
    fn dpa_clamps_when_month_exceeds_mode() {
        // Defensive: if caller passes month > mode, treat as fully earned.
        let result = compute_dpa(&ctx(1200.0, 12, 99), &ModalFactor::LevelModal);
        assert_eq!(result, 0.0);
    }

    // ── Offset stack ──────────────────────────────────────────────────

    #[test]
    fn empty_offset_stack_returns_zero_total() {
        let spec = OffsetsSpec::default();
        let result = apply_offset_stack(&spec, &ctx(1200.0, 12, 4));
        assert_eq!(result.total, 0.0);
        assert!(result.values.is_empty());
    }

    #[test]
    fn none_placeholder_offset_evaluates_to_zero() {
        let spec = OffsetsSpec {
            stack: vec![OffsetKind::None],
        };
        let result = apply_offset_stack(&spec, &ctx(1200.0, 12, 4));
        assert_eq!(result.total, 0.0);
        assert_eq!(result.values, vec![0.0]);
    }

    #[test]
    fn single_dpa_offset_produces_negative_total() {
        let spec = OffsetsSpec {
            stack: vec![OffsetKind::DeferredPremiumAsset {
                modal_factor: ModalFactor::LevelModal,
            }],
        };
        let result = apply_offset_stack(&spec, &ctx(1133.31, 12, 4));
        assert!(result.total < 0.0);
        assert_eq!(result.values.len(), 1);
        // Matches the guide: DPA ≈ -755.54.
        assert!((result.total - (-755.54)).abs() < 0.01);
    }

    #[test]
    fn multiple_offsets_sum_in_stack_order() {
        let spec = OffsetsSpec {
            stack: vec![
                OffsetKind::DeferredPremiumAsset {
                    modal_factor: ModalFactor::LevelModal,
                },
                OffsetKind::None,
                OffsetKind::DeferredPremiumAsset {
                    modal_factor: ModalFactor::Custom { factor: 0.0 },
                },
            ],
        };
        let result = apply_offset_stack(&spec, &ctx(1200.0, 12, 4));
        // First DPA: -800. None: 0. Second DPA with factor=0: 0. Total = -800.
        assert!((result.total - (-800.0)).abs() < 1e-9);
        assert_eq!(result.values.len(), 3);
    }
}
