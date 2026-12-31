//! Lapse-prevention premium top-up computation.
//!
//! Computes, on each projection month, the additional premium above the stated
//! premium that a policyholder would need to pay to avoid the policy lapsing.
//! This "top-up" is additive to whatever [`PremiumStrategy`] is in use — it
//! does not replace the strategy and does not feed back into the strategy's
//! ratchet.
//!
//! Each lapse mechanism uses a backward-walk linear solve: pin the ending value
//! at the lapse threshold plus ε = $0.01, walk the cycle steps backwards
//! (each step is linear in premium), and solve `premium × A = B` in one
//! division. No iteration is needed in the common case; a bounded regime re-solve
//! (at most 3 attempts) handles premium expense bracket crossings.
//!
//! [`PremiumStrategy`]: super::types::PremiumStrategy

use serde::{Deserialize, Serialize};

use super::context::CycleContext;
use super::nlg::{
    CgBucketSpec, CgBucketState, NlgType, NoLapseGuaranteeSpec, ShadowAccountSpec,
    ShadowAccountState,
};
use super::product::UniversalLifeProduct;
use super::state::PolicyState;

use super::engine_assumptions::FlexibleAssumptions;

/// Small positive margin above the lapse threshold used in all backward-walk
/// solves. Ensures the solved premium leaves the ending value strictly above
/// the threshold, preventing an exact-zero end state that would trigger the
/// termination check the following month.
const EPSILON: f64 = 0.01;

/// Maximum regime re-solve iterations per mechanism per month (REQ-051).
///
/// Handles the standard two-bracket UL expense schedule in at most 2 iterations.
/// Capped at 3 for safety on unusual multi-bracket products.
const MAX_REGIME_ITERATIONS: usize = 3;

/// Maximum number of shadow accounts supported per policy (mirrors
/// [`nlg::MAX_SHADOW_ACCOUNTS`]).
///
/// [`nlg::MAX_SHADOW_ACCOUNTS`]: super::nlg::MAX_SHADOW_ACCOUNTS
const MAX_SHADOW_ACCOUNTS: usize = super::nlg::MAX_SHADOW_ACCOUNTS;

// ============================================================================
// LapsePreventionConfig
// ============================================================================

/// Configuration for the lapse-prevention premium top-up feature.
///
/// When [`Some(cfg)`] on [`FlexibleAssumptions`], the engine computes, on each
/// projection month, the additional premium the policyholder would need to pay
/// above their stated premium to avoid the policy lapsing that month.
/// This "top-up" is additive: the existing [`PremiumStrategy`] setting is
/// unchanged, and the strategy's ratchet (for `NlgMinimum`) is not affected.
///
/// Feature off: set `FlexibleAssumptions.lapse_prevention = None` (default).
/// Feature on: provide a `LapsePreventionConfig` with the desired cap.
///
/// # TOML shape
///
/// ```toml
/// [lapse_prevention]
/// max_annual_top_up = 10000.0   # optional; omit or set to null for uncapped
/// ```
///
/// [`Some(cfg)`]: Some
/// [`PremiumStrategy`]: super::types::PremiumStrategy
/// [`FlexibleAssumptions`]: super::engine_assumptions::FlexibleAssumptions
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LapsePreventionConfig {
    /// Maximum additional premium that may be applied in any single year,
    /// expressed as an annual dollar amount. Applied per-month as
    /// `max_annual_top_up / 12`.
    ///
    /// `None` = uncapped (full gap is always applied). Useful for
    /// illustration and pricing analysis where the actuarial user wants
    /// the theoretical minimum-premium stream without a budget constraint.
    ///
    /// When the cap is binding, the caller in the engine layer emits a
    /// diagnostic event so the user can identify policies where lapse
    /// prevention was budget-constrained. The hook returns
    /// `(top_up, raw_gap)` to allow the caller to derive the shortfall
    /// and emit a `DiagnosticCategory::LapsePreventionCapBinding` event
    /// without creating a dependency from `actuarial-math` into
    /// `insurance-core` (impl-prsolve-005).
    #[serde(default)]
    pub max_annual_top_up: Option<f64>,
}

impl LapsePreventionConfig {
    /// Validate that `max_annual_top_up`, when specified, is finite and non-negative.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(cap) = self.max_annual_top_up
            && (!cap.is_finite() || cap < 0.0)
        {
            return Err(format!(
                "lapse_prevention.max_annual_top_up must be finite and >= 0.0 (got {cap})"
            ));
        }
        Ok(())
    }
}

// ============================================================================
// Internal backward-walk linear solve
// ============================================================================

/// Solve for the additional gross premium needed so that ending AV ≥ target_eom,
/// using the backward-walk linear-equation form.
///
/// # Linear equation derivation
///
/// The cycle steps from ApplyPremium through CreditInterest produce:
/// ```text
/// AV_eom = (AV_bom + premium - COI(premium) - expense_pct × premium - flat_charges) × (1 + i)
///        = premium × (1 - coi_rate_per_av - expense_pct) × (1 + i)
///          + (AV_bom - flat_charges - coi_from_bom) × (1 + i)
/// ```
///
/// Setting AV_eom = target_eom and solving:
/// ```text
/// A = (1 - coi_rate_per_dollar - expense_pct) × (1 + i_monthly)
/// B = target_eom - (AV_bom - flat_charges - coi_from_bom) × (1 + i_monthly)
/// premium_needed = B / A
/// gap = max(0.0, premium_needed - stated_premium)
/// ```
///
/// Returns the gap (additional premium needed). Returns 0.0 when A ≤ 0
/// (degenerate regime where no premium satisfies the constraint).
#[expect(clippy::too_many_arguments)]
fn solve_one_regime(
    av_bom: f64,
    death_benefit: f64,
    stated_premium: f64,
    i_monthly: f64,
    coi_rate_per_1000: f64,
    expense_pct: f64,
    flat_charges: f64,
    target_eom: f64,
) -> f64 {
    let coi_from_bom = coi_rate_per_1000 * (death_benefit - av_bom).max(0.0) / 1000.0;
    let coi_rate_per_dollar = coi_rate_per_1000 / 1000.0;

    let a = (1.0 - coi_rate_per_dollar - expense_pct) * (1.0 + i_monthly);
    if a <= 0.0 {
        return 0.0;
    }
    let b = target_eom - (av_bom - flat_charges - coi_from_bom) * (1.0 + i_monthly);
    let premium_needed = b / a;
    (premium_needed - stated_premium).max(0.0)
}

// ============================================================================
// Plain-CV gap
// ============================================================================

/// Compute the additional gross premium needed this month so the policy's
/// cash value (AV minus surrender charge minus loan balance) is non-negative
/// after this month's cycle.
///
/// Returns 0.0 when the policy would not lapse without top-up, or when the
/// degenerate regime coefficient A ≤ 0.
///
/// # Formula (backward-walk linear solve)
///
/// Pin AV_eom = surrender_charge + loan_balance + ε.
/// Walk the cycle backwards: CreditInterest → DeductExpenseCharges →
/// DeductCOI → ApplyPremium. Each step is linear in premium, yielding:
///
/// ```text
/// A = (1 - coi_rate_per_dollar - expense_pct) × (1 + i_monthly)
/// B = target_eom - (AV_bom - flat_charges - coi_from_bom) × (1 + i_monthly)
/// premium_needed = B / A
/// gap = max(0, premium_needed - stated_premium)
/// ```
///
/// where:
/// - `coi_from_bom = coi_rate × (DB - AV_bom) / 1000` — premium-independent COI
/// - `expense_pct` — PercentOfPremium expense rate (first regime)
/// - `flat_charges` — all non-premium-dependent charges
/// - `ε = 0.01` — small positive margin above lapse threshold
///
/// The `expense_pct` and `flat_charges` are sourced from the [`CycleContext`]
/// already built for this month — no prior-month approximation needed.
///
/// ## Regime detection (REQ-051)
///
/// When `premium_needed` from the first solve exceeds `target_premium` and
/// the over-target expense rate differs, re-solves within the new regime's
/// coefficients. At most [`MAX_REGIME_ITERATIONS`] solves total.
///
/// # Preconditions
///
/// - `i_monthly >= 0.0`
/// - `surrender_charge >= 0.0`
/// - `loan_balance >= 0.0`
/// - `expense_pct_to_target` in `[0.0, 1.0)`
///
/// # "gap = 0.0" meaning
///
/// The policy has sufficient AV at the stated premium to remain in force
/// this month without a top-up.
#[expect(clippy::too_many_arguments)]
pub fn plain_cv_gap(
    av_bom: f64,
    death_benefit: f64,
    stated_premium: f64,
    i_monthly: f64,
    coi_rate_per_1000: f64,
    expense_pct_to_target: f64,
    expense_pct_over_target: f64,
    target_premium: f64,
    flat_charges: f64,
    surrender_charge: f64,
    loan_balance: f64,
) -> f64 {
    let target_eom = surrender_charge + loan_balance + EPSILON;

    let mut current_expense_pct = expense_pct_to_target;
    let mut gap = solve_one_regime(
        av_bom,
        death_benefit,
        stated_premium,
        i_monthly,
        coi_rate_per_1000,
        current_expense_pct,
        flat_charges,
        target_eom,
    );

    // Regime detection: if solved premium crosses the target_premium boundary
    // and a different over-target rate applies, re-solve (REQ-051).
    let mut iterations = 1;
    while iterations < MAX_REGIME_ITERATIONS {
        let solved_premium = stated_premium + gap;
        let applicable_pct = if solved_premium > target_premium {
            expense_pct_over_target
        } else {
            expense_pct_to_target
        };

        if (applicable_pct - current_expense_pct).abs() < f64::EPSILON {
            break; // No regime change; solution is stable.
        }

        current_expense_pct = applicable_pct;
        gap = solve_one_regime(
            av_bom,
            death_benefit,
            stated_premium,
            i_monthly,
            coi_rate_per_1000,
            current_expense_pct,
            flat_charges,
            target_eom,
        );
        iterations += 1;
    }

    gap
}

// ============================================================================
// Premium-funding NLG gap
// ============================================================================

/// Compute the additional gross premium needed so the NLG accumulated premium
/// value meets or exceeds the schedule threshold for the current policy year.
///
/// Returns 0.0 when the NLG test passes without top-up, or when this is
/// a non-payment month for a `PremiumDate`-frequency NLG.
///
/// # Formula (backward-walk linear solve)
///
/// The NLG accumulated value rollforward in `step_evaluate_no_lapse_guarantee` is:
/// ```text
/// accumulated_after = nlg_accumulated_value × accum_factor + (stated_premium + gap)
/// ```
///
/// Pin `accumulated_after = threshold + ε`, solve for `gap`:
/// ```text
/// gap = max(0, threshold + ε - nlg_accumulated_value × accum_factor - stated_premium)
/// ```
///
/// where `accum_factor = 1.0` when `accumulate_with_interest` is false,
/// or `1.0 + accumulation_rate_monthly` when true.
///
/// This is a direct backward-walk linear solve: interest accrues on the
/// prior accumulated value before adding the current month's premium, so
/// solving for `gap` matches the forward step exactly in one step.
///
/// # "gap = 0.0" meaning
///
/// The stated premium alone is sufficient for the NLG test to pass this month,
/// or this is a non-payment month when test_frequency_is_premium_date is true.
pub fn premium_funding_nlg_gap(
    nlg_accumulated_value: f64,
    threshold: f64,
    stated_premium: f64,
    accumulate_with_interest: bool,
    accumulation_rate_monthly: f64,
    is_payment_month: bool,
    test_frequency_is_premium_date: bool,
) -> f64 {
    // Gate: PremiumDate frequency only tests on payment months (REQ-014).
    if test_frequency_is_premium_date && !is_payment_month {
        return 0.0;
    }
    let accum_factor = if accumulate_with_interest {
        1.0 + accumulation_rate_monthly
    } else {
        1.0
    };
    let gap = threshold + EPSILON - nlg_accumulated_value * accum_factor - stated_premium;
    gap.max(0.0)
}

// ============================================================================
// Shadow-account NLG gap (PR-2)
// ============================================================================

/// Compute the additional gross premium needed so that all shadow account values
/// remain non-negative (≥ ε) after this month's shadow mini-cycle.
///
/// Returns 0.0 when all shadow accounts pass without top-up, or when all
/// failing accounts are within their grace period window.
///
/// # Formula (backward-walk linear solve, per account)
///
/// The shadow mini-cycle applies premium, deducts shadow charges (expense_pct
/// and flat), deducts shadow COI (on NAAR using the BOM AV), then credits
/// shadow interest. Each step is linear in premium, yielding per account i:
///
/// ```text
/// A_i = (1 - shadow_expense_pct_i - shadow_coi_rate_per_dollar_i) × (1 + shadow_i_i)
/// B_i = ε - (shadow_av_bom_i - shadow_flat_charges_i - shadow_coi_from_bom_i)
///           × (1 + shadow_i_i)
/// premium_needed_i = B_i / A_i
/// gap_i = max(0, premium_needed_i - stated_premium)
///         when shadow_av_bom_i requires top-up (not in grace period)
///       = 0.0  otherwise
/// ```
///
/// where:
/// - `shadow_coi_from_bom_i = shadow_coi_rate_i × (DB - shadow_av_bom_i) / 1000`
/// - `shadow_coi_rate_per_dollar_i = shadow_coi_rate_i / 1000`
/// - `ε = 0.01`
///
/// No "net allocation factor" is derived or needed — the backward-walk produces
/// the coefficients directly from the shadow mini-cycle parameters.
/// (Decision: impl-prsolve-003. The original `derive_net_allocation` approach
/// is explicitly NOT implemented; the backward-walk eliminates the
/// flat-charge interpretation ambiguity and removes any "unit premium" simulation.)
///
/// Shadow parameters are sourced from the [`CycleContext`] slices already built
/// for this month — no prior-month approximation.
///
/// ## Binding constraint (REQ-018)
///
/// Returns `max(gap_1, ..., gap_n)` — the NLG passes only when ALL shadow
/// accounts are non-negative; the binding gap is the largest.
///
/// ## Grace period (REQ-020)
///
/// When `grace_period_months > 0` for an account and
/// `consecutive_negative_months < grace_period_months`, that account is still
/// within its grace window and does NOT contribute a top-up requirement.
///
/// ## Degenerate coefficient (A_i ≤ 0)
///
/// When A_i ≤ 0 (extremely high shadow COI + expense pct), the account is
/// skipped (returns 0.0 for that account) rather than panicking. This guards
/// against pathological product configurations.
///
/// # Preconditions
///
/// - `shadow_specs.len() == shadow_states.len() <= MAX_SHADOW_ACCOUNTS = 4`
/// - Shadow COI rates, expense pcts, flat charges, and interest rates are
///   sourced from [`CycleContext`] slices (same indices as `shadow_specs`).
///
/// # "gap = 0.0" meaning
///
/// All shadow accounts are non-negative after this month's mini-cycle at the
/// stated premium, or all negative accounts are within their grace windows.
#[expect(clippy::too_many_arguments)]
pub fn shadow_account_nlg_gap(
    shadow_specs: &[ShadowAccountSpec],
    shadow_states: &[ShadowAccountState],
    shadow_coi_rates: &[f64],
    shadow_expense_pcts: &[f64],
    shadow_flat_charges: &[f64],
    shadow_interest_rates: &[f64],
    stated_premium: f64,
    death_benefit: f64,
) -> f64 {
    let n = shadow_specs
        .len()
        .min(shadow_states.len())
        .min(MAX_SHADOW_ACCOUNTS);

    let mut max_gap = 0.0_f64;

    for i in 0..n {
        let spec = &shadow_specs[i];
        let state = &shadow_states[i];
        let shadow_av_bom = state.account_value;

        // Grace period exclusion (REQ-020): if the shadow AV is negative but
        // still within the grace window, skip this account — the NLG has not
        // yet failed and no top-up is required.
        if shadow_av_bom < 0.0 {
            let consecutive = state.consecutive_negative_months;
            if consecutive < spec.grace_period_months {
                // Still within grace window — no top-up for this account.
                continue;
            }
            // Grace period exhausted (or grace_period_months == 0) — compute gap.
        } else {
            // Shadow AV is non-negative; no gap needed for this account.
            continue;
        }

        let shadow_coi_rate = shadow_coi_rates.get(i).copied().unwrap_or(0.0);
        let shadow_expense_pct = shadow_expense_pcts.get(i).copied().unwrap_or(0.0);
        let shadow_flat = shadow_flat_charges.get(i).copied().unwrap_or(0.0);
        let shadow_i = shadow_interest_rates.get(i).copied().unwrap_or(0.0);

        // Backward-walk: pin shadow AV_eom = ε, solve for premium_needed_i.
        //
        // shadow_coi_from_bom = coi_rate × (DB - shadow_av_bom) / 1000
        // (no .max(0) on shadow_av_bom per REQ-016 formula; the linearization
        // is accurate when the solved premium brings AV positive before interest)
        let shadow_coi_from_bom = shadow_coi_rate * (death_benefit - shadow_av_bom) / 1000.0;
        let shadow_coi_rate_per_dollar = shadow_coi_rate / 1000.0;

        let a_i = (1.0 - shadow_expense_pct - shadow_coi_rate_per_dollar) * (1.0 + shadow_i);
        if a_i <= 0.0 {
            // Degenerate regime (extremely high shadow COI + expense). Skip account
            // rather than panic (see DOC-002 precondition note).
            continue;
        }

        let b_i = EPSILON - (shadow_av_bom - shadow_flat - shadow_coi_from_bom) * (1.0 + shadow_i);

        let premium_needed_i = b_i / a_i;
        let gap_i = (premium_needed_i - stated_premium).max(0.0);

        if gap_i > max_gap {
            max_gap = gap_i;
        }
    }

    max_gap
}

// ============================================================================
// CG-bucket NLG gap (PR-3 — T-3.2)
// ============================================================================

/// Compute the net premium reaching the CG target bucket after applying the
/// two-bracket expense-charge schedule.
///
/// This is the forward computation: given a gross premium, how much net premium
/// goes into the CG bucket? The inverse of this function (via the two-bracket
/// inversion in [`cg_bucket_nlg_gap`]) is what the backward walk uses.
///
/// The expense-charge schedule splits at `target_premium`:
/// - For the portion ≤ `target_premium`: rate = `spec.premium_expense_pct_to_target`
/// - For the excess above `target_premium`: rate = `spec.premium_expense_pct_over_target`
fn net_premium_to_cg(gross: f64, target_premium: f64, spec: &CgBucketSpec) -> f64 {
    let to_target = gross.min(target_premium);
    let over_target = (gross - target_premium).max(0.0);
    to_target * (1.0 - spec.premium_expense_pct_to_target)
        + over_target * (1.0 - spec.premium_expense_pct_over_target)
}

/// Compute the additional gross premium needed at the policy anniversary so the
/// CG total (CG1 + CG2 + CG3) is non-negative at end of the anniversary month.
///
/// Returns 0.0 on non-anniversary months (REQ-022).
///
/// # Formula (backward-walk linear solve)
///
/// Pin CG_total_eom = ε = 0.01.
/// Walk the CG cycle backwards: the premium is deposited at the start of
/// the anniversary month; the in-cycle steps before the NLG test are
/// (1) premium-expense charge + routing, (2) waterfall deduction of
/// `d_net` (admin + monthly expense + annual fee + cg_coi), and
/// (3) per-bucket interest credit (approximated as 0 in deficit cases).
///
/// **Growth factor = (1+r)^0 = 1.0 exactly** because remaining_months = 0 on
/// the anniversary month (the NLG test fires at end of the same month the
/// top-up is deposited). This is not an approximation; it is the exact
/// degenerate case. No compounding steps between premium deposit and test.
/// (Decision: impl-prsolve-004.)
///
/// The backward walk from the target CG total to the required gross premium:
/// ```text
/// cg_deficit = -(CG1 + CG2 + CG3) + ε + d_net   [positive in deficit cases]
/// stated_net = net_premium_to_cg(stated_premium, target_premium, cg_spec)
///
/// IF stated_net >= cg_deficit:
///     gap = 0.0                           [stated premium covers the deficit]
/// ELSE:
///     remaining_net = cg_deficit - stated_net
///     Two-bracket inversion of the expense-charge function:
///       stated_portion_to_target = min(stated_premium, target_premium)
///       remaining_to_target_room = (target_premium - stated_portion_to_target).max(0)
///       net_from_to_target_room  = remaining_to_target_room × (1 - pct_to_target)
///       IF remaining_net <= net_from_to_target_room:
///           gap = remaining_net / (1 - pct_to_target)
///       ELSE:
///           still_needed = remaining_net - net_from_to_target_room
///           gap = remaining_to_target_room + still_needed / (1 - pct_over_target)
/// ```
///
/// # `d_net` (current-month CG deductions)
///
/// `d_net` is the sum of cycle deductions that occur AFTER premium routing and
/// BEFORE the NLG test in the engine's CG cycle: `monthly_admin_fee` +
/// `monthly_expense_charge` (when in duration) + `annual_charge` (when this is
/// the configured month) + `cg_coi`. Callers compute it from `cg_spec`,
/// `policy_year`, `month_in_year`, `face_amount`, and `cg_coi_rate`. Pass 0.0
/// when these deductions are known to be zero (e.g. fixtures, isolated unit
/// tests of the premium-expense bracket inversion).
///
/// # COI table switching (REQ-025)
///
/// The COI switching rule (Table A when CG3 = 0, Table B when CG3 ≠ 0) selects
/// the active COI rate that the caller passes in via `cg_coi_rate`. The
/// backward walk treats the resulting `cg_coi` as a constant added to `d_net`;
/// it does not re-derive the rate.
///
/// # Routing branch (REQ-023)
///
/// The `negative_at_last_anniversary` flag selects CG2 vs CG3 as the target
/// bucket. Both branches apply identical expense-charge inversion arithmetic —
/// the routing does not affect the gap computation. Routing of the actual premium
/// is handled by `CgBucketState::route_premium` in the forward cycle step.
///
/// # Preconditions
///
/// - `month_in_year == 0` is the anniversary month (0-indexed within policy year).
/// - `cg_spec.premium_expense_pct_to_target` in `[0.0, 1.0)`.
/// - `cg_spec.premium_expense_pct_over_target` in `[0.0, 1.0)`.
/// - `d_net >= 0.0`.
///
/// # "gap = 0.0" meaning
///
/// The CG total is already non-negative at the stated premium, or this is
/// not an anniversary month.
pub fn cg_bucket_nlg_gap(
    cg_state: &CgBucketState,
    cg_spec: &CgBucketSpec,
    stated_premium: f64,
    target_premium: f64,
    month_in_year: u32,
    d_net: f64,
) -> f64 {
    // REQ-022: only fire on anniversary months (0-indexed).
    if month_in_year != 0 {
        return 0.0;
    }

    let cg_total = cg_state.total();
    if cg_total >= 0.0 && d_net <= 0.0 {
        return 0.0; // CG is healthy and no in-cycle deductions to recoup.
    }

    // Net premium that must reach the bucket so EOM CG = ε after all
    // current-month deductions: `(BOM + net) - d_net = ε` → `net = ε - BOM + d_net`.
    let cg_deficit = (-cg_total + EPSILON + d_net).max(0.0);
    if cg_deficit <= 0.0 {
        return 0.0;
    }

    // Net premium reaching the bucket from the stated premium alone.
    let stated_net = net_premium_to_cg(stated_premium, target_premium, cg_spec);

    if stated_net >= cg_deficit {
        return 0.0; // Stated premium covers the deficit.
    }

    let remaining_net = cg_deficit - stated_net;

    // Two-bracket inversion of the expense-charge function (REQ-024, REQ-051).
    //
    // We know the stated premium has already filled the to-target bracket up to
    // min(stated_premium, target_premium). The remaining to-target capacity is
    // the gap between what the stated premium used and the target_premium ceiling.
    let stated_portion_to_target = stated_premium.min(target_premium);
    let remaining_to_target_room = (target_premium - stated_portion_to_target).max(0.0);
    let net_from_to_target_room =
        remaining_to_target_room * (1.0 - cg_spec.premium_expense_pct_to_target);

    if remaining_net <= net_from_to_target_room {
        // Gap fits entirely in the to-target bracket.
        remaining_net / (1.0 - cg_spec.premium_expense_pct_to_target)
    } else {
        // Saturate the to-target bracket room, then overflow into over-target bracket.
        let still_needed = remaining_net - net_from_to_target_room;
        let over_target_gross = still_needed / (1.0 - cg_spec.premium_expense_pct_over_target);
        remaining_to_target_room + over_target_gross
    }
}

/// Extract CG-bucket NLG gap from projection state.
///
/// Reads the CG bucket state and spec, derives `d_net` (the in-cycle CG
/// deductions that occur between premium routing and the NLG test), and
/// delegates to [`cg_bucket_nlg_gap`]. The anniversary-month gating (REQ-022)
/// is enforced here — `cg_bucket_nlg_gap` itself also checks, but the adapter
/// handles the `None` case for `cg_bucket_state`.
///
/// `d_net` includes:
/// - `cg_spec.monthly_admin_fee` (always);
/// - `cg_spec.monthly_expense_charge` when `policy_year <= expense_charge_duration_years`;
/// - `cg_spec.annual_charge` when `annual_charge_month == month_in_year + 1`
///   (i.e. the configured fee month coincides with the solver's anniversary);
/// - CG COI approximated as `(face / db_discount / 1000) * cg_coi_rate` —
///   exact in deficit cases (cg_total < 0) where the NAAR floor `face / db_discount`
///   binds; slight overestimate when the top-up over-corrects, which is safe
///   (asks for marginally more top-up than strictly needed).
fn cg_gap_from_state(
    state: &PolicyState,
    cg_spec: &CgBucketSpec,
    product: &UniversalLifeProduct,
    context: &CycleContext,
    stated_premium: f64,
    month_in_year: u32,
    policy_year: u32,
) -> f64 {
    // If the CG state hasn't been initialised yet (shouldn't happen in a valid
    // projection, but guard defensively), return 0.0 rather than panicking.
    let cg_state = match state.cg_bucket_state.as_ref() {
        Some(s) => s,
        None => return 0.0,
    };

    let admin_fee = cg_spec.monthly_admin_fee;
    let expense_charge = if policy_year <= cg_spec.expense_charge_duration_years {
        cg_spec.monthly_expense_charge
    } else {
        0.0
    };
    let annual_charge = if cg_spec.annual_charge > 0.0
        && cg_spec.annual_charge_month >= 1
        && cg_spec.annual_charge_month <= 12
        && cg_spec.annual_charge_month == month_in_year + 1
    {
        cg_spec.annual_charge
    } else {
        0.0
    };
    let cg_naar_approx = (context.face_amount / cg_spec.db_discount_factor).max(0.0);
    let cg_coi = (cg_naar_approx / 1000.0) * context.cg_coi_rate;
    let d_net = admin_fee + expense_charge + annual_charge + cg_coi;

    // Match the forward CG step (`steps.rs:219`): expense-bracket target is modal.
    let modal_target_premium = product.target_premium / product.premium_mode.max(1) as f64;
    cg_bucket_nlg_gap(
        cg_state,
        cg_spec,
        stated_premium,
        modal_target_premium,
        month_in_year,
        d_net,
    )
}

// ============================================================================
// Cap logic
// ============================================================================

/// Apply the configured cap to a raw gap amount.
///
/// Returns `(capped_top_up, is_cap_binding)`:
/// - `capped_top_up`: the amount to apply (≤ raw gap, ≤ monthly cap).
/// - `is_cap_binding`: `true` when `max_annual_top_up / 12 < raw_gap`,
///   signaling to the caller that it should emit a `LapsePreventionCapBinding`
///   diagnostic.
///
/// # Cap semantics
///
/// The cap is specified as an annual dollar amount (`max_annual_top_up`).
/// Applied per-month as `annual / 12`. `None` means uncapped.
///
/// # Note: diagnostic emission
///
/// The cap-binding signal is returned as a boolean rather than emitting a
/// diagnostic directly. This prevents `actuarial-math` from depending on
/// `insurance-core::DiagnosticCollector` (which would be circular). The
/// caller in the engine layer or ALM orchestrator emits the diagnostic.
/// Decision: impl-prsolve-005.
fn apply_cap(raw_gap: f64, cfg: &LapsePreventionConfig) -> (f64, bool) {
    match cfg.max_annual_top_up {
        None => (raw_gap, false),
        Some(annual) => {
            let monthly_cap = annual / 12.0;
            if raw_gap > monthly_cap {
                (monthly_cap, true)
            } else {
                (raw_gap, false)
            }
        }
    }
}

// ============================================================================
// Gap selection (dispatch across mechanisms)
// ============================================================================

/// Select the binding gap across all applicable lapse mechanisms.
///
/// Dispatches to the appropriate gap function based on what NLG type (if any)
/// the product has. When a product has both a plain-CV lapse risk and an NLG,
/// the maximum gap across mechanisms is used (REQ-029).
fn select_gap(
    state: &PolicyState,
    product: &UniversalLifeProduct,
    assumptions: &FlexibleAssumptions,
    stated_premium: f64,
    context: &CycleContext,
    month_in_year: u32,
    policy_year: u32,
) -> f64 {
    let loan_balance = state.loan_owed();

    // Plain-CV gap: always computed (every product has a CV floor).
    // Use state.death_benefit (end-of-prior-period value) for the backward-walk
    // NAAR computation. context.death_benefit is 0.0 at hook-fire time because
    // CalculateDeathBenefit is a Phase-2 cycle step that has not yet run.
    let cv_gap = plain_cv_gap(
        state.account_value,
        state.death_benefit,
        stated_premium,
        context.credited_rate,
        context.coi_rate,
        context.expense_pct_of_premium(),
        context.expense_pct_of_premium(), // over-target rate: same as to-target unless product has two-bracket spec
        product.target_premium,
        context.flat_charges_this_month(),
        context.surrender_charge,
        loan_balance,
    );

    // NLG gap: dispatch based on NLG type.
    let nlg_gap = compute_nlg_gap(
        state,
        product,
        assumptions,
        stated_premium,
        context,
        month_in_year,
        policy_year,
    );

    // Binding gap is the maximum across mechanisms (REQ-029).
    cv_gap.max(nlg_gap)
}

/// Compute the NLG-specific gap, if applicable.
///
/// Returns 0.0 when:
/// - The product has no NLG configuration.
/// - The NLG is disabled.
///
/// Dispatch priority: CG-bucket (when `nlg_spec.cg_buckets.is_some()`) takes
/// precedence over the flat shadow-account path, per design.md §3.7. The
/// `nlg_spec.nlg_type` is still `ShadowAccount` for CG products — `cg_buckets`
/// is an overlay on top of that type, not a separate `NlgType` variant.
fn compute_nlg_gap(
    state: &PolicyState,
    product: &UniversalLifeProduct,
    assumptions: &FlexibleAssumptions,
    stated_premium: f64,
    context: &CycleContext,
    month_in_year: u32,
    policy_year: u32,
) -> f64 {
    let nlg_spec = match product.nlg.as_ref().filter(|n| n.enabled) {
        Some(s) => s,
        None => return 0.0,
    };

    // CG-bucket products are identified by nlg_spec.cg_buckets.is_some() (REQ-021).
    // They take dispatch priority before the NlgType match, because the forward
    // cycle also branches on cg_buckets presence before the flat shadow path.
    if let Some(cg_spec) = &nlg_spec.cg_buckets {
        return cg_gap_from_state(
            state,
            cg_spec,
            product,
            context,
            stated_premium,
            month_in_year,
            policy_year,
        );
    }

    match &nlg_spec.nlg_type {
        NlgType::PremiumFunding => premium_funding_gap_from_state(
            state,
            product,
            assumptions,
            nlg_spec,
            stated_premium,
            context,
            month_in_year,
            policy_year,
        ),
        NlgType::Hybrid { early_years } => {
            // Hybrid: premium-funding phase when policy_year <= early_years;
            // shadow-account phase beyond (REQ-019).
            if policy_year <= *early_years {
                premium_funding_gap_from_state(
                    state,
                    product,
                    assumptions,
                    nlg_spec,
                    stated_premium,
                    context,
                    month_in_year,
                    policy_year,
                )
            } else {
                // Shadow-account phase (REQ-019).
                shadow_gap_from_state(state, product, nlg_spec, stated_premium, context)
            }
        }
        NlgType::ShadowAccount => {
            shadow_gap_from_state(state, product, nlg_spec, stated_premium, context)
        }
    }
}

/// Extract premium-funding NLG gap from projection state.
///
/// Looks up the NLG schedule threshold for this policy year and delegates
/// to [`premium_funding_nlg_gap`].
#[expect(clippy::too_many_arguments)]
fn premium_funding_gap_from_state(
    state: &PolicyState,
    product: &UniversalLifeProduct,
    assumptions: &FlexibleAssumptions,
    nlg_spec: &NoLapseGuaranteeSpec,
    stated_premium: f64,
    context: &CycleContext,
    month_in_year: u32,
    policy_year: u32,
) -> f64 {
    let threshold = context.nlg_required_threshold;

    // Determine whether this is a payment month for PremiumDate-gated NLGs.
    let payment_interval = 12 / product.premium_mode;
    let is_payment_month = month_in_year.is_multiple_of(payment_interval);

    use super::product_config::NlgTestFrequency;
    let test_frequency_is_premium_date = nlg_spec.test_frequency == NlgTestFrequency::PremiumDate;

    // Suppress unused-variable warnings for parameters consumed in future PRs.
    let _ = (product, assumptions, state, policy_year);

    premium_funding_nlg_gap(
        state.nlg_accumulated_value,
        threshold,
        stated_premium,
        nlg_spec.accumulate_with_interest,
        nlg_spec.accumulation_rate_monthly,
        is_payment_month,
        test_frequency_is_premium_date,
    )
}

/// Extract shadow-account NLG gap from projection state.
///
/// Reads shadow account specs, states, and pre-computed backward-walk parameters
/// from the `CycleContext` and delegates to [`shadow_account_nlg_gap`].
fn shadow_gap_from_state(
    state: &PolicyState,
    product: &UniversalLifeProduct,
    _nlg_spec: &NoLapseGuaranteeSpec,
    stated_premium: f64,
    context: &CycleContext,
) -> f64 {
    let shadow_specs = product
        .nlg
        .as_ref()
        .map(|nlg| nlg.shadow_accounts.as_slice())
        .unwrap_or(&[]);

    if shadow_specs.is_empty() {
        return 0.0;
    }

    shadow_account_nlg_gap(
        shadow_specs,
        &state.shadow_account_states,
        context.shadow_coi_rates_slice(),
        context.shadow_expense_pcts_slice(),
        context.shadow_flat_charges_slice(),
        context.shadow_interest_rates_slice(),
        stated_premium,
        state.death_benefit,
    )
}

// ============================================================================
// Public hook: compute_lapse_prevention_top_up
// ============================================================================

/// The keep-in-force reserve premium for this month
/// (`GuaranteedPolicyPremium::KeepInForce`): the least premium that keeps
/// the policy in force, chosen by what protects it now, and solved with no
/// stated premium.
///
/// - **Basic guarantee in its period:** its Minimum Monthly Premium, which
///   keeps the test met (plus an active enhanced guarantee's funding gap,
///   if larger).
/// - **Enhanced guarantee active:** that guarantee's funding gap alone. It
///   protects a negative account value, so the cash value need not be kept.
/// - **Otherwise:** what keeps the cash value above zero.
///
/// Unlike [`compute_lapse_prevention_top_up`] this needs no
/// `lapse_prevention` configuration: it is the reserve's funding assumption,
/// not a policyholder behaviour.
pub fn keep_in_force_premium(
    state: &PolicyState,
    product: &UniversalLifeProduct,
    assumptions: &FlexibleAssumptions,
    context: &CycleContext,
    month_in_year: u32,
    policy_year: u32,
) -> f64 {
    let enhanced = product.nlg.as_ref().is_some_and(|n| n.enabled) && state.nlg_active;
    let enhanced_gap = if enhanced {
        compute_nlg_gap(
            state,
            product,
            assumptions,
            0.0,
            context,
            month_in_year,
            policy_year,
        )
        .max(0.0)
    } else {
        0.0
    };
    if let Some(basic) = state
        .basic_nlg
        .as_ref()
        .filter(|b| context.policy_month <= b.period_months)
    {
        return basic.minimum_monthly_premium.max(enhanced_gap);
    }
    if enhanced {
        return enhanced_gap;
    }
    let loan_balance = state.loan_owed();
    plain_cv_gap(
        state.account_value,
        state.death_benefit,
        0.0,
        context.credited_rate,
        context.coi_rate,
        context.expense_pct_of_premium(),
        context.expense_pct_of_premium(),
        product.target_premium,
        context.flat_charges_this_month(),
        context.surrender_charge,
        loan_balance,
    )
    .max(0.0)
}

/// Compute the lapse-prevention premium top-up for one projection month.
///
/// Called by all four UL projection loops immediately after
/// `build_cycle_context` and before `run_cycle_with_context`. The caller
/// adds the result to `premium_this_month` to get `effective_premium`, and
/// stores the result in `MonthlyPeriod.lapse_prevention_top_up`.
///
/// # Return value
///
/// Returns `(top_up, raw_gap)`:
/// - `top_up`: the additional premium amount to apply this month (≥ 0.0).
///   This is the capped amount actually applied to the cycle. Zero when the
///   feature is off, when no top-up is needed, or when the raw gap is zero.
/// - `raw_gap`: the backward-walk gap before the cap is applied (≥ 0.0).
///   Zero when the feature is off, when no top-up is needed, or when the
///   gap select returns ≤ 0.
///
/// The cap is binding when `raw_gap > top_up` (i.e. `raw_gap > monthly_cap`).
/// In that case:
///   - `top_up` is the monthly cap (`max_annual_top_up / 12`)
///   - shortfall = `raw_gap - top_up`
///
/// The caller should emit a `DiagnosticCategory::LapsePreventionCapBinding`
/// event when `raw_gap > top_up + f64::EPSILON`. The diagnostic is emitted
/// in the caller, not here, to avoid a circular crate dependency
/// (impl-prsolve-005).
///
/// # Hook ordering (Q6)
///
/// The hook fires AFTER `build_cycle_context` (so `CycleContext` parameters
/// are available for the backward walk) and BEFORE `run_cycle_with_context`.
/// The top-up is purely additive and does NOT feed back into the premium
/// strategy's ratchet.
///
/// # Parameters
///
/// - `state`: current policy state (AV, NLG accumulated value, etc.).
/// - `product`: product specification (face amount, charges, NLG spec).
/// - `assumptions`: projection assumptions including the lapse-prevention config.
/// - `stated_premium`: the premium from the active strategy this month
///   (before top-up). This is `premium_this_month` in the projection loop.
/// - `context`: the pre-built cycle context for this month. Provides COI rate,
///   expense pct, flat charges, credited rate — all backward-walk parameters.
/// - `month_in_year`: 0-indexed month within the current policy year.
/// - `policy_year`: current policy year (1-indexed).
pub fn compute_lapse_prevention_top_up(
    state: &PolicyState,
    product: &UniversalLifeProduct,
    assumptions: &FlexibleAssumptions,
    stated_premium: f64,
    context: &CycleContext,
    month_in_year: u32,
    policy_year: u32,
) -> (f64, f64) {
    let cfg = match &assumptions.lapse_prevention {
        Some(c) => c,
        None => return (0.0, 0.0),
    };

    let raw_gap = select_gap(
        state,
        product,
        assumptions,
        stated_premium,
        context,
        month_in_year,
        policy_year,
    );

    if raw_gap <= 0.0 {
        return (0.0, 0.0);
    }

    let (top_up, _) = apply_cap(raw_gap, cfg);
    (top_up, raw_gap)
}

// ============================================================================
// Unit tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // -------------------------------------------------------------------------
    // plain_cv_gap tests (TST-001, TST-010 plain-CV)
    // -------------------------------------------------------------------------

    /// Hand-compute backward-walk coefficients for a healthy policy to confirm
    /// gap = 0.0 (TST-010 plain-CV case).
    ///
    /// Setup:
    ///   AV_bom = 50_000, DB = 200_000, stated_premium = 500
    ///   i_monthly = 0.004, coi_rate_per_1000 = 0.5
    ///   expense_pct = 0.05, flat_charges = 10.0
    ///   surrender_charge = 0.0, loan_balance = 0.0
    ///
    /// target_eom = 0.0 + 0.0 + 0.01 = 0.01
    /// coi_from_bom = 0.5 × (200_000 - 50_000) / 1000 = 75.0
    /// A = (1 - 0.0005 - 0.05) × 1.004 = 0.9495 × 1.004 ≈ 0.9533
    /// B = 0.01 - (50_000 - 10.0 - 75.0) × 1.004
    ///   = 0.01 - 49_915 × 1.004 ≈ 0.01 - 50_114.66 ≈ -50_114.65
    /// premium_needed = B / A ≈ -52_568 → well below stated_premium → gap = 0.0
    #[test]
    fn plain_cv_gap_healthy_policy_returns_zero() {
        let gap = plain_cv_gap(
            50_000.0,  // av_bom
            200_000.0, // death_benefit
            500.0,     // stated_premium
            0.004,     // i_monthly
            0.5,       // coi_rate_per_1000
            0.05,      // expense_pct_to_target
            0.05,      // expense_pct_over_target
            3_000.0,   // target_premium
            10.0,      // flat_charges
            0.0,       // surrender_charge
            0.0,       // loan_balance
        );
        assert_eq!(gap, 0.0, "Healthy policy should need no top-up");
    }

    /// TST-001: near-lapse policy — hand-computed backward-walk expected value.
    ///
    /// Setup (near-lapse, low AV):
    ///   AV_bom = 100.0, DB = 100_000, stated_premium = 0.0
    ///   i_monthly = 0.004, coi_rate_per_1000 = 2.0
    ///   expense_pct = 0.05, flat_charges = 20.0
    ///   surrender_charge = 0.0, loan_balance = 0.0
    ///
    /// target_eom = 0.0 + 0.0 + 0.01 = 0.01
    /// coi_from_bom = 2.0 × (100_000 - 100) / 1000 = 2.0 × 99.9 = 199.80
    /// coi_rate_per_dollar = 2.0 / 1000 = 0.002
    /// A = (1 - 0.002 - 0.05) × 1.004 = 0.948 × 1.004 ≈ 0.951792
    /// B = 0.01 - (100 - 20.0 - 199.80) × 1.004
    ///   = 0.01 - (-119.80) × 1.004
    ///   = 0.01 + 120.2792 ≈ 120.2892
    /// premium_needed = 120.2892 / 0.951792 ≈ 126.38
    /// gap = max(0, 126.38 - 0.0) = 126.38
    #[test]
    fn plain_cv_gap_near_lapse_produces_correct_gap() {
        let gap = plain_cv_gap(
            100.0,     // av_bom
            100_000.0, // death_benefit
            0.0,       // stated_premium
            0.004,     // i_monthly
            2.0,       // coi_rate_per_1000
            0.05,      // expense_pct_to_target
            0.05,      // expense_pct_over_target
            3_000.0,   // target_premium
            20.0,      // flat_charges
            0.0,       // surrender_charge
            0.0,       // loan_balance
        );

        // Hand-computed: ~126.38; allow 0.01 tolerance
        assert!(
            (gap - 126.38).abs() < 0.1,
            "Expected gap ≈ 126.38, got {gap}"
        );
    }

    /// TST-001 forward-equivalence check: apply gap to cycle and verify AV_eom ≥ ε.
    ///
    /// Using same parameters as plain_cv_gap_near_lapse_produces_correct_gap.
    /// Simulate one cycle step:
    ///   total_premium = stated + gap
    ///   COI_total = coi_rate × (DB - AV_bom - total_premium) / 1000
    ///   AV_after_charges = AV_bom + total_premium - COI_total - flat - expense_pct × total_premium
    ///   AV_eom = AV_after_charges × (1 + i_monthly)
    ///   Assert: AV_eom ≥ ε = 0.01
    #[test]
    fn plain_cv_gap_forward_equivalence_check() {
        let av_bom = 100.0_f64;
        let db = 100_000.0_f64;
        let stated = 0.0_f64;
        let i = 0.004_f64;
        let coi_per_1000 = 2.0_f64;
        let expense_pct = 0.05_f64;
        let flat = 20.0_f64;
        let sc = 0.0_f64;
        let loan = 0.0_f64;

        let gap = plain_cv_gap(
            av_bom,
            db,
            stated,
            i,
            coi_per_1000,
            expense_pct,
            expense_pct,
            3_000.0,
            flat,
            sc,
            loan,
        );
        let total_premium = stated + gap;

        // Simulate cycle:
        let naar = (db - av_bom - total_premium).max(0.0);
        let coi = coi_per_1000 * naar / 1000.0;
        let expense = expense_pct * total_premium + flat;
        let av_after = av_bom + total_premium - coi - expense;
        let av_eom = av_after * (1.0 + i);
        let cash_value = av_eom - sc - loan;

        assert!(
            cash_value >= EPSILON - 1e-6,
            "Forward-equivalence failed: CV_eom = {cash_value:.6} < ε = {EPSILON}"
        );
    }

    /// Surrender charge raises the target AV floor, so gap should increase.
    #[test]
    fn plain_cv_gap_with_surrender_charge() {
        let gap_no_sc = plain_cv_gap(
            100.0, 100_000.0, 0.0, 0.004, 2.0, 0.05, 0.05, 3_000.0, 20.0, 0.0, 0.0,
        );
        let gap_with_sc = plain_cv_gap(
            100.0, 100_000.0, 0.0, 0.004, 2.0, 0.05, 0.05, 3_000.0, 20.0, 500.0, 0.0,
        );
        assert!(
            gap_with_sc > gap_no_sc,
            "Surrender charge should increase the gap (higher target floor)"
        );
    }

    /// Loan balance raises the target AV floor, so gap should increase.
    #[test]
    fn plain_cv_gap_with_loan_balance() {
        let gap_no_loan = plain_cv_gap(
            100.0, 100_000.0, 0.0, 0.004, 2.0, 0.05, 0.05, 3_000.0, 20.0, 0.0, 0.0,
        );
        let gap_with_loan = plain_cv_gap(
            100.0, 100_000.0, 0.0, 0.004, 2.0, 0.05, 0.05, 3_000.0, 20.0, 0.0, 1_000.0,
        );
        assert!(
            gap_with_loan > gap_no_loan,
            "Loan balance should increase the gap (higher target floor)"
        );
    }

    /// Degenerate coefficient (A ≤ 0): function must not panic and returns 0.0.
    ///
    /// A ≤ 0 when coi_rate_per_dollar + expense_pct ≥ 1.0.
    /// Example: coi_rate_per_1000 = 700, expense_pct = 0.4 → coi_per_dollar = 0.7
    /// A = (1 - 0.7 - 0.4) × (1 + i) = -0.1 × ... < 0
    #[test]
    fn plain_cv_gap_degenerate_coefficient() {
        let gap = plain_cv_gap(
            100.0, 100_000.0, 0.0, 0.004, 700.0, // coi_rate_per_1000 → 0.70 per dollar
            0.40,  // expense_pct → A = (1 - 0.70 - 0.40) × ... = -0.10 × ... < 0
            0.40, 3_000.0, 20.0, 0.0, 0.0,
        );
        assert_eq!(gap, 0.0, "Degenerate A ≤ 0 must return 0.0 without panic");
    }

    // -------------------------------------------------------------------------
    // premium_funding_nlg_gap tests (TST-002, TST-003, TST-010 premium-funding)
    // -------------------------------------------------------------------------

    /// TST-002: no-interest case.
    ///
    /// nlg_accumulated_value = 800, threshold = 1000, stated_premium = 150
    /// accumulate_with_interest = false, accum_factor = 1.0
    /// Expected: (1000.01 - 800) / 1.0 - 150 = 200.01 / 1.0 - 150 = 50.01
    #[test]
    fn premium_funding_gap_no_interest_produces_correct_gap() {
        let gap = premium_funding_nlg_gap(
            800.0,  // nlg_accumulated_value
            1000.0, // threshold
            150.0,  // stated_premium
            false,  // accumulate_with_interest
            0.0,    // accumulation_rate_monthly (unused)
            true,   // is_payment_month
            false,  // test_frequency_is_premium_date
        );
        assert!(
            (gap - 50.01).abs() < 1e-4,
            "Expected gap ≈ 50.01, got {gap}"
        );
    }

    /// TST-002 forward-equivalence: 800 + (150 + 50.01) × 1.0 ≈ 1000.01.
    #[test]
    fn premium_funding_gap_forward_equivalence() {
        let gap = premium_funding_nlg_gap(800.0, 1000.0, 150.0, false, 0.0, true, false);
        let accumulated_after = 800.0 + (150.0 + gap) * 1.0;
        assert!(
            (accumulated_after - 1000.01).abs() < 1e-4,
            "Forward-equivalence: accumulated_after = {accumulated_after:.4}, expected ≈ 1000.01"
        );
    }

    /// TST-003: with-interest case (aligned with forward step `V * (1 + r) + P`).
    ///
    /// nlg_accumulated_value = 800, threshold = 1000, stated_premium = 150
    /// accumulate_with_interest = true, accumulation_rate_monthly = 0.003
    /// accum_factor = 1.003
    /// Expected: 1000.01 - 800 * 1.003 - 150 = 1000.01 - 802.40 - 150 = 47.61
    #[test]
    fn premium_funding_gap_with_interest_produces_correct_gap() {
        let gap = premium_funding_nlg_gap(
            800.0,  // nlg_accumulated_value
            1000.0, // threshold
            150.0,  // stated_premium
            true,   // accumulate_with_interest
            0.003,  // accumulation_rate_monthly
            true,   // is_payment_month
            false,  // test_frequency_is_premium_date
        );
        let expected = 1000.0 + EPSILON - 800.0 * 1.003 - 150.0;
        assert!(
            (gap - expected).abs() < 1e-12,
            "Expected gap = {expected:.6}, got {gap}"
        );
        // Forward-step round-trip: V_after = V * (1 + r) + (P + gap) == threshold + EPSILON.
        let forward_after = 800.0 * 1.003 + (150.0 + gap);
        assert!(
            (forward_after - (1000.0 + EPSILON)).abs() < 1e-12,
            "Forward-step equivalence failed: {forward_after}"
        );
    }

    /// REQ-014: non-payment month with PremiumDate frequency → gap = 0.0.
    #[test]
    fn premium_funding_gap_non_payment_month_returns_zero() {
        let gap = premium_funding_nlg_gap(
            800.0,  // nlg_accumulated_value
            1000.0, // threshold
            0.0,    // stated_premium
            false,  // accumulate_with_interest
            0.0,    // accumulation_rate_monthly
            false,  // is_payment_month = false
            true,   // test_frequency_is_premium_date = true → gate fires
        );
        assert_eq!(
            gap, 0.0,
            "Non-payment month should return 0.0 for PremiumDate NLG"
        );
    }

    /// TST-010 (premium-funding healthy): accumulated > threshold → gap = 0.0.
    #[test]
    fn premium_funding_gap_healthy_policy_returns_zero() {
        let gap = premium_funding_nlg_gap(
            1100.0, // nlg_accumulated_value > threshold
            1000.0, // threshold
            0.0,    // stated_premium
            false, 0.0, true, false,
        );
        assert_eq!(gap, 0.0, "Healthy NLG policy should need no top-up");
    }

    // -------------------------------------------------------------------------
    // shadow_account_nlg_gap tests (TST-004, TST-005, TST-010 shadow)
    // -------------------------------------------------------------------------

    /// TST-004: single shadow account, known deficit — hand-computed backward-walk.
    ///
    /// Setup (TST-004 revised setup per tasks.md — avoids the degenerate case
    /// from the original spec that used COI rate 0.002 / DB $500K):
    ///   shadow_av_bom = -200.0
    ///   shadow_expense_pct = 0.05
    ///   shadow_coi_rate = 0.0002 per $1000 (monthly)
    ///   death_benefit = 100_000.0
    ///   shadow_flat_charges = 0.0
    ///   shadow_interest = 0.004 (monthly)
    ///   stated_premium = 50.0
    ///   ε = 0.01
    ///
    /// Hand-computed backward-walk:
    ///   shadow_coi_from_bom = 0.0002 × (100_000 − (−200)) / 1000
    ///                       = 0.0002 × 100.2 = 0.02004
    ///   shadow_coi_rate_per_dollar = 0.0002 / 1000 = 2e-7
    ///   A_1 = (1 − 0.05 − 2e-7) × (1 + 0.004) = 0.949999... × 1.004 ≈ 0.95380
    ///   B_1 = 0.01 − ((−200) − 0 − 0.02004) × 1.004
    ///       = 0.01 − (−200.02004) × 1.004
    ///       = 0.01 + 200.82008 ≈ 200.83
    ///   premium_needed = 200.83 / 0.95380 ≈ 210.56
    ///   gap = max(0, 210.56 − 50.0) = 160.56
    ///
    /// Forward-equivalence: apply (50 + 160.56) = 210.56 to shadow mini-cycle:
    ///   shadow_av_after_premium  = −200 + 210.56 = 10.56
    ///   shadow_charges           = 0.05 × 210.56 = 10.528
    ///   shadow_av_after_expenses = 10.56 − 10.528 = 0.032
    ///   shadow_naar              = (100_000 − 0.032) / 1000 ≈ 99.9997
    ///   shadow_coi               = 0.0002 × 99.9997 / 1000 ≈ 0.00002
    ///   shadow_av_after_coi      ≈ 0.032 − 0.00002 = 0.031980
    ///   interest                 = 0.031980 × 0.004 = 0.000128
    ///   shadow_av_eom            ≈ 0.032108 ≥ ε = 0.01  ✓
    #[test]
    fn shadow_gap_single_account_produces_correct_gap() {
        let shadow_av_bom = -200.0_f64;
        let shadow_expense_pct = 0.05_f64;
        let shadow_coi_rate = 0.0002_f64; // per $1000 monthly
        let death_benefit = 100_000.0_f64;
        let shadow_flat = 0.0_f64;
        let shadow_interest = 0.004_f64;
        let stated_premium = 50.0_f64;

        // Build minimal ShadowAccountSpec and ShadowAccountState
        let spec = ShadowAccountSpec {
            name: "primary".into(),
            charges: vec![], // charges are passed via the context slices
            coi_table_name: "test_coi".into(),
            coi_rate_convention: super::super::types::CoiRateConvention::Monthly,
            credited_rate_schedule: vec![shadow_interest * 12.0], // annual
            grace_period_months: 0,
        };
        let state = ShadowAccountState {
            account_value: shadow_av_bom,
            consecutive_negative_months: 0,
            passing: false,
        };

        let gap = shadow_account_nlg_gap(
            &[spec],
            &[state],
            &[shadow_coi_rate],
            &[shadow_expense_pct],
            &[shadow_flat],
            &[shadow_interest],
            stated_premium,
            death_benefit,
        );

        // Hand-computed expected: ≈ 160.56; allow 0.5 tolerance
        let expected = 160.56_f64;
        assert!(
            (gap - expected).abs() < 0.5,
            "TST-004: Expected gap ≈ {expected:.2}, got {gap:.4}"
        );

        // Forward-equivalence check: run shadow mini-cycle with (stated + gap)
        // and assert shadow_AV_eom ≥ ε.
        let total_premium = stated_premium + gap;
        let shadow_av_after_premium = shadow_av_bom + total_premium;
        let shadow_charges = shadow_expense_pct * total_premium + shadow_flat;
        let shadow_av_after_expenses = shadow_av_after_premium - shadow_charges;
        // NAAR uses post-expense AV clamped at 0 (matching engine behavior)
        let shadow_naar = (death_benefit - shadow_av_after_expenses.max(0.0)).max(0.0) / 1000.0;
        let shadow_coi_charge = shadow_coi_rate * shadow_naar / 1000.0;
        let shadow_av_after_coi = shadow_av_after_expenses - shadow_coi_charge;
        // Interest only on positive AV (matching engine: interest = (av * rate).max(0.0))
        let interest = (shadow_av_after_coi * shadow_interest).max(0.0);
        let shadow_av_eom = shadow_av_after_coi + interest;

        assert!(
            shadow_av_eom >= EPSILON - 1e-4,
            "TST-004 forward-equivalence: shadow_AV_eom = {shadow_av_eom:.6} < ε = {EPSILON}"
        );
    }

    /// TST-005: two shadow accounts with different deficits — binding gap is the max.
    ///
    /// Account A: shadow_av = -200, expense_pct = 0.05, coi = 0.0002, flat = 0, i = 0.004
    ///   → gap_A ≈ 160.56 (same as TST-004)
    ///
    /// Account B: shadow_av = -50, expense_pct = 0.08, coi = 0.0003, flat = 5.0, i = 0.003
    ///   shadow_coi_from_bom_B = 0.0003 × (100_000 − (−50)) / 1000
    ///                         = 0.0003 × 100.05 = 0.030015
    ///   shadow_coi_per_dollar_B = 0.0003 / 1000 = 3e-7
    ///   A_B = (1 − 0.08 − 3e-7) × (1 + 0.003) = 0.92 × 1.003 ≈ 0.92276
    ///   B_B = 0.01 − ((−50) − 5.0 − 0.030015) × 1.003
    ///       = 0.01 − (−55.030015) × 1.003
    ///       = 0.01 + 55.185 ≈ 55.195
    ///   premium_needed_B = 55.195 / 0.92276 ≈ 59.81
    ///   gap_B = max(0, 59.81 − 50.0) = 9.81
    ///
    /// max(gap_A, gap_B) = max(160.56, 9.81) = 160.56 (account A is binding)
    #[test]
    fn shadow_gap_multiple_accounts_returns_max() {
        let stated_premium = 50.0_f64;
        let death_benefit = 100_000.0_f64;

        // Account A (same as TST-004)
        let spec_a = ShadowAccountSpec {
            name: "primary".into(),
            charges: vec![],
            coi_table_name: "test_coi_a".into(),
            coi_rate_convention: super::super::types::CoiRateConvention::Monthly,
            credited_rate_schedule: vec![0.048], // 0.4% monthly × 12
            grace_period_months: 0,
        };
        let state_a = ShadowAccountState {
            account_value: -200.0,
            consecutive_negative_months: 0,
            passing: false,
        };

        // Account B (smaller deficit, different coefficients)
        let spec_b = ShadowAccountSpec {
            name: "secondary".into(),
            charges: vec![],
            coi_table_name: "test_coi_b".into(),
            coi_rate_convention: super::super::types::CoiRateConvention::Monthly,
            credited_rate_schedule: vec![0.036], // 0.3% monthly × 12
            grace_period_months: 0,
        };
        let state_b = ShadowAccountState {
            account_value: -50.0,
            consecutive_negative_months: 0,
            passing: false,
        };

        // Hand-computed per-account gaps (see test doc above)
        let expected_gap_a = 160.56_f64;
        let expected_gap_b = 9.81_f64;

        let gap = shadow_account_nlg_gap(
            &[spec_a, spec_b],
            &[state_a, state_b],
            &[0.0002, 0.0003], // shadow COI rates per $1000
            &[0.05, 0.08],     // shadow expense pcts
            &[0.0, 5.0],       // shadow flat charges
            &[0.004, 0.003],   // shadow monthly interest rates
            stated_premium,
            death_benefit,
        );

        // Binding gap should be account A's gap
        let expected = expected_gap_a.max(expected_gap_b);
        assert!(
            (gap - expected).abs() < 1.0,
            "TST-005: Expected gap ≈ {expected:.2} (max of {expected_gap_a:.2}, {expected_gap_b:.2}), got {gap:.4}"
        );

        // Account A's gap should dominate
        assert!(
            gap > expected_gap_b,
            "TST-005: Binding gap {gap:.2} should exceed account B's gap {expected_gap_b:.2}"
        );
    }

    /// TST-010 (shadow healthy): all shadow AVs positive → gap = 0.0.
    #[test]
    fn shadow_gap_healthy_account_returns_zero() {
        let spec = ShadowAccountSpec {
            name: "primary".into(),
            charges: vec![],
            coi_table_name: "test_coi".into(),
            coi_rate_convention: super::super::types::CoiRateConvention::Monthly,
            credited_rate_schedule: vec![0.048],
            grace_period_months: 0,
        };
        let state = ShadowAccountState {
            account_value: 500.0, // positive — no gap needed
            consecutive_negative_months: 0,
            passing: true,
        };

        let gap = shadow_account_nlg_gap(
            &[spec],
            &[state],
            &[0.0002],
            &[0.05],
            &[0.0],
            &[0.004],
            100.0, // stated_premium
            100_000.0,
        );
        assert_eq!(
            gap, 0.0,
            "TST-010: healthy shadow AV should produce zero gap"
        );
    }

    /// REQ-020: grace period excludes account — negative AV but still within grace window.
    ///
    /// Setup: grace_period_months = 3, consecutive_negative_months = 2.
    /// The account has been negative for 2 months; it has 1 more month of grace.
    /// Expected: gap = 0.0 (within grace window).
    #[test]
    fn shadow_gap_grace_period_excludes_negative_account() {
        let spec = ShadowAccountSpec {
            name: "primary".into(),
            charges: vec![],
            coi_table_name: "test_coi".into(),
            coi_rate_convention: super::super::types::CoiRateConvention::Monthly,
            credited_rate_schedule: vec![0.048],
            grace_period_months: 3,
        };
        let state = ShadowAccountState {
            account_value: -200.0,          // negative — normally would need top-up
            consecutive_negative_months: 2, // within 3-month grace window
            passing: true,
        };

        let gap = shadow_account_nlg_gap(
            &[spec],
            &[state],
            &[0.0002],
            &[0.05],
            &[0.0],
            &[0.004],
            50.0,
            100_000.0,
        );
        assert_eq!(gap, 0.0, "REQ-020: within grace window, gap should be 0.0");
    }

    /// REQ-020: grace period expired — negative AV after grace window exhausted.
    ///
    /// Same setup as above but consecutive_negative_months = 3 (equals grace_period_months).
    /// The grace window is exhausted; top-up IS required.
    /// Expected: gap > 0.0.
    #[test]
    fn shadow_gap_grace_expired_produces_gap() {
        let spec = ShadowAccountSpec {
            name: "primary".into(),
            charges: vec![],
            coi_table_name: "test_coi".into(),
            coi_rate_convention: super::super::types::CoiRateConvention::Monthly,
            credited_rate_schedule: vec![0.048],
            grace_period_months: 3,
        };
        let state = ShadowAccountState {
            account_value: -200.0,
            consecutive_negative_months: 3, // equals grace_period_months → grace exhausted
            passing: false,
        };

        let gap = shadow_account_nlg_gap(
            &[spec],
            &[state],
            &[0.0002],
            &[0.05],
            &[0.0],
            &[0.004],
            50.0,
            100_000.0,
        );
        assert!(
            gap > 0.0,
            "REQ-020: grace exhausted, gap should be > 0.0, got {gap}"
        );
    }

    /// Degenerate coefficient (A_i ≤ 0): function must not panic; skips the account.
    ///
    /// With shadow_expense_pct = 0.70 and shadow_coi_rate = 400 per $1000:
    ///   coi_rate_per_dollar = 0.40
    ///   A = (1 - 0.70 - 0.40) × (1 + i) = -0.10 × ... < 0
    /// The degenerate account is skipped; returned gap = 0.0.
    #[test]
    fn shadow_gap_degenerate_coefficient_returns_zero() {
        let spec = ShadowAccountSpec {
            name: "primary".into(),
            charges: vec![],
            coi_table_name: "test_coi".into(),
            coi_rate_convention: super::super::types::CoiRateConvention::Monthly,
            credited_rate_schedule: vec![0.048],
            grace_period_months: 0,
        };
        let state = ShadowAccountState {
            account_value: -200.0,
            consecutive_negative_months: 0,
            passing: false,
        };

        // shadow_coi_rate = 400 per $1000 → coi_per_dollar = 0.40; + expense_pct = 0.70 → A < 0
        let gap = shadow_account_nlg_gap(
            &[spec],
            &[state],
            &[400.0], // coi_rate per $1000 → 0.40 per dollar
            &[0.70],  // expense_pct → A = (1 - 0.40 - 0.70) × (1 + i) < 0
            &[0.0],
            &[0.004],
            50.0,
            100_000.0,
        );
        assert_eq!(
            gap, 0.0,
            "Degenerate A_i ≤ 0: account should be skipped, gap = 0.0"
        );
    }

    // -------------------------------------------------------------------------
    // compute_lapse_prevention_top_up / cap enforcement tests (TST-009)
    // -------------------------------------------------------------------------

    /// TST-009: cap enforcement — gap exceeds cap.
    ///
    /// Raw gap ~ 126.38 (from near-lapse scenario).
    /// max_annual_top_up = Some(600.0) → monthly cap = 50.0.
    /// Expected result: 50.0.
    #[test]
    fn hook_applies_cap_when_gap_exceeds_cap() {
        let (top_up, is_cap_binding) = apply_cap(
            126.38,
            &LapsePreventionConfig {
                max_annual_top_up: Some(600.0),
            },
        );
        assert!(
            (top_up - 50.0).abs() < 1e-6,
            "Expected capped top-up = 50.0, got {top_up}"
        );
        assert!(is_cap_binding, "Cap should be reported as binding");
    }

    /// Gap below cap: full gap is returned, cap not binding.
    #[test]
    fn hook_does_not_cap_when_gap_below_cap() {
        let (top_up, is_cap_binding) = apply_cap(
            30.0,
            &LapsePreventionConfig {
                max_annual_top_up: Some(600.0),
            },
        );
        assert!(
            (top_up - 30.0).abs() < 1e-6,
            "Expected full gap = 30.0, got {top_up}"
        );
        assert!(!is_cap_binding, "Cap should not be binding when gap < cap");
    }

    /// Uncapped (None): full gap returned, cap not binding.
    #[test]
    fn hook_uncapped_when_max_annual_top_up_is_none() {
        let (top_up, is_cap_binding) = apply_cap(
            999.99,
            &LapsePreventionConfig {
                max_annual_top_up: None,
            },
        );
        assert!(
            (top_up - 999.99).abs() < 1e-6,
            "Uncapped should return raw gap"
        );
        assert!(!is_cap_binding, "Uncapped should never be binding");
    }

    // -------------------------------------------------------------------------
    // cg_bucket_nlg_gap tests (T-3.1: TST-006, TST-007, TST-008, TST-010 CG)
    // -------------------------------------------------------------------------

    /// Shared CG bucket spec for TST-006 and TST-007 hand-computed scenarios.
    ///
    /// Parameters:
    ///   pct_to_target = 0.05, pct_over_target = 0.10, target_premium = 3000
    fn cg_spec_standard() -> super::super::nlg::CgBucketSpec {
        CgBucketSpec {
            cg1_rate_monthly: 0.0,
            cg2_rate_monthly: 0.0,
            cg3_rate_monthly: 0.0,
            monthly_admin_fee: 0.0,
            monthly_expense_charge: 0.0,
            expense_charge_duration_years: 0,
            premium_expense_pct_to_target: 0.05,
            premium_expense_pct_over_target: 0.10,
            db_discount_factor: 1.0,
            annual_charge: 0.0,
            annual_charge_month: 1,
            coi_table_a_name: "".to_string(),
            coi_table_b_name: "".to_string(),
        }
    }

    /// TST-006: CG2 routing path — `negative_at_last_anniversary = false`.
    ///
    /// Hand-computed expected values:
    ///   cg1=500, cg2=-800, cg3=0 → total=-300 → cg_deficit = 300.01
    ///   stated_premium=250, target_premium=3000
    ///   stated_net = 250 × (1 - 0.05) = 237.50
    ///   remaining_net = 300.01 - 237.50 = 62.51
    ///   stated_portion_to_target = min(250, 3000) = 250
    ///   remaining_to_target_room = 3000 - 250 = 2750
    ///   net_from_to_target_room = 2750 × 0.95 = 2612.50
    ///   62.51 ≤ 2612.50 → gap = 62.51 / 0.95 ≈ 65.80
    ///
    /// Forward-equivalence check:
    ///   net_premium_to_cg(250 + 65.80) = (315.80) × 0.95 = 300.01 ≈ cg_deficit ✓
    #[test]
    fn cg_gap_cg2_routing_produces_correct_gap() {
        let cg_state = CgBucketState {
            cg1: 500.0,
            cg2: -800.0,
            cg3: 0.0,
            negative_at_last_anniversary: false, // → CG2 routing
        };
        let spec = cg_spec_standard();
        let stated_premium = 250.0;
        let target_premium = 3000.0;

        let gap = cg_bucket_nlg_gap(&cg_state, &spec, stated_premium, target_premium, 0, 0.0);

        let expected = 62.51_f64 / 0.95;
        assert!(
            (gap - expected).abs() < 0.01,
            "TST-006 CG2 routing: expected gap ≈ {expected:.4}, got {gap:.4}"
        );

        // Forward-equivalence check: stated_net + gap_net = cg_deficit
        let total_gross = stated_premium + gap;
        let total_net = net_premium_to_cg(total_gross, target_premium, &spec);
        let cg_deficit = -cg_state.total() + EPSILON;
        assert!(
            (total_net - cg_deficit).abs() < 0.01,
            "TST-006 forward-equivalence: total_net {total_net:.4} should ≈ cg_deficit {cg_deficit:.4}"
        );
    }

    /// TST-007: CG3 routing path — `negative_at_last_anniversary = true`.
    ///
    /// Same setup as TST-006 (cg1=500, cg2=-800, cg3=0) but with
    /// `negative_at_last_anniversary = true`, which routes the top-up to CG3.
    ///
    /// Per design.md §3.6: routing does NOT affect gap arithmetic — the deficit
    /// is the same regardless of which bucket receives the premium. The gap
    /// value MUST equal the TST-006 result.
    #[test]
    fn cg_gap_cg3_routing_matches_cg2_arithmetic() {
        let cg_state_cg2 = CgBucketState {
            cg1: 500.0,
            cg2: -800.0,
            cg3: 0.0,
            negative_at_last_anniversary: false, // CG2 path
        };
        let cg_state_cg3 = CgBucketState {
            cg1: 500.0,
            cg2: -800.0,
            cg3: 0.0,
            negative_at_last_anniversary: true, // CG3 path
        };
        let spec = cg_spec_standard();
        let stated_premium = 250.0;
        let target_premium = 3000.0;

        let gap_cg2 =
            cg_bucket_nlg_gap(&cg_state_cg2, &spec, stated_premium, target_premium, 0, 0.0);
        let gap_cg3 =
            cg_bucket_nlg_gap(&cg_state_cg3, &spec, stated_premium, target_premium, 0, 0.0);

        assert!(
            (gap_cg2 - gap_cg3).abs() < 1e-10,
            "TST-007: CG2 routing gap ({gap_cg2:.6}) must equal CG3 routing gap ({gap_cg3:.6}).              Routing does not affect gap arithmetic — only the forward cycle route_premium call differs."
        );

        // Also verify the expected numeric value (same as TST-006).
        let expected = 62.51_f64 / 0.95;
        assert!(
            (gap_cg3 - expected).abs() < 0.01,
            "TST-007 expected gap ≈ {expected:.4}, got {gap_cg3:.4}"
        );
    }

    /// TST-008: non-anniversary month → gap must be exactly 0.0 (REQ-022).
    #[test]
    fn cg_gap_non_anniversary_month_returns_zero() {
        let cg_state = CgBucketState {
            cg1: 0.0,
            cg2: -500.0,
            cg3: 0.0,
            negative_at_last_anniversary: false,
        };
        let spec = cg_spec_standard();

        // month_in_year = 1 (non-anniversary)
        let gap = cg_bucket_nlg_gap(&cg_state, &spec, 250.0, 3000.0, 1, 0.0);
        assert_eq!(
            gap, 0.0,
            "TST-008: non-anniversary month (1) must return 0.0, got {gap}"
        );
    }

    /// TST-008 continued: month_in_year = 6 → still returns 0.0.
    #[test]
    fn cg_gap_month_in_year_6_returns_zero() {
        let cg_state = CgBucketState {
            cg1: 0.0,
            cg2: -500.0,
            cg3: 0.0,
            negative_at_last_anniversary: false,
        };
        let spec = cg_spec_standard();
        let gap = cg_bucket_nlg_gap(&cg_state, &spec, 250.0, 3000.0, 6, 0.0);
        assert_eq!(
            gap, 0.0,
            "TST-008: non-anniversary month (6) must return 0.0, got {gap}"
        );
    }

    /// TST-010 (CG case): healthy CG total → gap = 0.0.
    #[test]
    fn cg_gap_healthy_cg_returns_zero() {
        let cg_state = CgBucketState {
            cg1: 1000.0,
            cg2: 200.0,
            cg3: 0.0,
            negative_at_last_anniversary: false,
        };
        let spec = cg_spec_standard();
        let gap = cg_bucket_nlg_gap(&cg_state, &spec, 250.0, 3000.0, 0, 0.0);
        assert_eq!(
            gap, 0.0,
            "TST-010 CG: healthy CG total (1200.0) should return 0.0, got {gap}"
        );
    }

    /// Two-bracket inversion test: deficit requires spanning both expense brackets.
    ///
    /// Setup: stated_premium=2990 (near target=3000), forcing the gap to overflow
    /// from the to-target bracket into the over-target bracket.
    ///
    /// Hand-computed values:
    ///   cg1=0, cg2=-3000, cg3=0 → total=-3000 → cg_deficit = 3000.01
    ///   stated_net = 2990 × 0.95 = 2840.50
    ///   remaining_net = 3000.01 - 2840.50 = 159.51
    ///   stated_portion_to_target = min(2990, 3000) = 2990
    ///   remaining_to_target_room = 3000 - 2990 = 10
    ///   net_from_to_target_room = 10 × 0.95 = 9.50
    ///   159.51 > 9.50 → spans bracket
    ///   still_needed = 159.51 - 9.50 = 150.01
    ///   over_target_gross = 150.01 / 0.90 = 166.678
    ///   gap = 10 + 166.678 = 176.678
    ///
    /// Forward-equivalence:
    ///   net_premium_to_cg(2990 + 176.678, 3000, spec)
    ///   = 3000 × 0.95 + 166.678 × 0.90
    ///   = 2850 + 150.01 = 3000.01 ≈ cg_deficit ✓
    #[test]
    fn cg_gap_inversion_spans_both_brackets() {
        let cg_state = CgBucketState {
            cg1: 0.0,
            cg2: -3000.0,
            cg3: 0.0,
            negative_at_last_anniversary: false,
        };
        let spec = cg_spec_standard();
        let stated_premium = 2990.0;
        let target_premium = 3000.0;

        let gap = cg_bucket_nlg_gap(&cg_state, &spec, stated_premium, target_premium, 0, 0.0);

        // Hand-computed expected: 10.0 + 150.01/0.90 = 10.0 + 166.678 = 176.678
        let expected = 10.0_f64 + (150.01_f64 / 0.90);
        assert!(
            (gap - expected).abs() < 0.01,
            "Two-bracket inversion: expected gap ≈ {expected:.4}, got {gap:.4}"
        );

        // Forward-equivalence check
        let total_gross = stated_premium + gap;
        let total_net = net_premium_to_cg(total_gross, target_premium, &spec);
        let cg_deficit = -cg_state.total() + EPSILON;
        assert!(
            (total_net - cg_deficit).abs() < 0.01,
            "Two-bracket forward-equivalence: total_net {total_net:.4} should ≈ cg_deficit {cg_deficit:.4}"
        );
    }

    /// `d_net` (in-cycle CG deductions) must be added to the deficit, otherwise
    /// the solved top-up undershoots and EOM CG < ε after the engine deducts
    /// admin/expense/annual/COI charges. Verifies the broader-fix invariant
    /// `total_net = -cg_total + EPSILON + d_net`.
    #[test]
    fn cg_gap_includes_d_net_in_deficit() {
        let cg_state = CgBucketState {
            cg1: 0.0,
            cg2: -100.0,
            cg3: 0.0,
            negative_at_last_anniversary: false,
        };
        let spec = cg_spec_standard();
        let stated_premium = 0.0;
        let target_premium = 3000.0;
        let d_net = 75.0; // admin + expense + annual + cg_coi for the month

        let gap = cg_bucket_nlg_gap(&cg_state, &spec, stated_premium, target_premium, 0, d_net);

        // Forward-equivalence: total_net must equal the deficit including d_net.
        let total_net = net_premium_to_cg(stated_premium + gap, target_premium, &spec);
        let cg_deficit = -cg_state.total() + EPSILON + d_net;
        assert!(
            (total_net - cg_deficit).abs() < 1e-6,
            "Forward-equivalence with d_net: total_net {total_net:.6} should ≈ cg_deficit {cg_deficit:.6}"
        );

        // Sanity: with d_net = 0 the gap is strictly smaller (the pre-fix
        // behavior, retained for callers that know d_net = 0).
        let gap_zero_d =
            cg_bucket_nlg_gap(&cg_state, &spec, stated_premium, target_premium, 0, 0.0);
        assert!(
            gap > gap_zero_d,
            "Including d_net must raise the gap: gap={gap}, gap_zero_d={gap_zero_d}"
        );
    }

    /// Healthy CG (no deficit) but non-zero `d_net` from an in-cycle annual fee:
    /// the solver must produce a gap large enough to cover the fee, not return
    /// 0 just because `cg_total >= 0`.
    #[test]
    fn cg_gap_fires_for_in_cycle_deductions_even_when_cg_positive() {
        let cg_state = CgBucketState {
            cg1: 50.0,
            cg2: 0.0,
            cg3: 0.0,
            negative_at_last_anniversary: false,
        };
        let spec = cg_spec_standard();
        let stated_premium = 0.0;
        let target_premium = 3000.0;
        let d_net = 200.0; // e.g. $200 annual fee firing on this anniversary

        let gap = cg_bucket_nlg_gap(&cg_state, &spec, stated_premium, target_premium, 0, d_net);

        // BOM 50 + net - 200 = 0.01 → net = 150.01.
        let total_net = net_premium_to_cg(stated_premium + gap, target_premium, &spec);
        let cg_deficit = -cg_state.total() + EPSILON + d_net;
        assert!(
            cg_deficit > 0.0,
            "deficit must be positive once d_net is included"
        );
        assert!(
            (total_net - cg_deficit).abs() < 1e-6,
            "total_net {total_net:.6} should ≈ deficit {cg_deficit:.6}"
        );
    }

    /// Issue #480 Item 2: when interest on `nlg_accumulated_value` alone lifts
    /// `V * (1 + r)` above `threshold + EPSILON`, the gap must be `0.0` even
    /// though `V < threshold` (the buggy `(threshold + EPS - V) / (1 + r)` formula
    /// falsely demanded a positive top-up).
    #[test]
    fn premium_funding_gap_zero_when_interest_covers_threshold() {
        // V = 995, r = 0.01 => V * (1 + r) = 1004.95 >= 1000.01 => gap == 0.0
        let gap = premium_funding_nlg_gap(995.0, 1000.0, 0.0, true, 0.01, true, false);
        assert_eq!(gap, 0.0);
    }

    /// Issue #480 Item 2: `cg_gap_from_state` must split the CG expense bracket
    /// at the MODAL target premium (`product.target_premium / premium_mode`),
    /// matching `step_evaluate_no_lapse_guarantee` (`steps.rs:219`).
    #[test]
    fn cg_gap_from_state_uses_modal_target_premium() {
        use crate::nlg::{NlgType, NoLapseGuaranteeSpec};
        use crate::product_config::NlgTestFrequency;
        use crate::{CycleStep, FlexibleAssumptions, FlexibleProductEngine, PolicyState};
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };

        let table =
            MortalityTable::ultimate_only((0..=100).map(|a| (a, 0.002)).collect(), 0, 100, 100);
        let mort = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
        );

        let mut cg_spec = cg_spec_standard();
        cg_spec.premium_expense_pct_to_target = 0.10;
        cg_spec.premium_expense_pct_over_target = 0.50; // distinct over-target rate so bracket mismatch is loud
        let mut product = UniversalLifeProduct::new("CG_MODAL_TEST", 40, 100_000.0, 1_200.0)
            .with_premium_mode(12);
        product.nlg = Some(NoLapseGuaranteeSpec {
            enabled: true,
            nlg_type: NlgType::ShadowAccount,
            catch_up_allowed: true,
            test_frequency: NlgTestFrequency::Monthly,
            accumulate_with_interest: false,
            accumulation_rate_monthly: 0.0,
            schedule_table_name: String::new(),
            shadow_accounts: Vec::new(),
            cg_buckets: Some(cg_spec.clone()),
            guarantee_months: None,
        });
        product.cycle_steps = vec![CycleStep::EvaluateNoLapseGuarantee];

        let mut state = PolicyState::from_ul_product(&product, 0.0);
        state.cg_bucket_state = Some(CgBucketState {
            cg1: -300.0,
            cg2: 0.0,
            cg3: 0.0,
            negative_at_last_anniversary: false,
        });

        let cg_coi_a = actuarial_math::common::rate_table::RateTableBuilder::new("CG_A_ZERO")
            .add_dimension("Issue_Age", 40, 40)
            .add_dimension("Policy_Year", 1, 1)
            .build(vec![0.0])
            .unwrap();
        let cg_coi_b = actuarial_math::common::rate_table::RateTableBuilder::new("CG_B_ZERO")
            .add_dimension("Attained_Age", 40, 40)
            .build(vec![0.0])
            .unwrap();
        let assumptions = FlexibleAssumptions::new(&mort, 0.04)
            .with_cg_coi_tables(&cg_coi_a, &cg_coi_b)
            .with_lapse_prevention(LapsePreventionConfig {
                max_annual_top_up: None,
            });
        let engine = FlexibleProductEngine::new();
        let ctx = engine
            .build_cycle_context_impl(&mut state, &product, &assumptions, 0.0, None)
            .unwrap();

        // Modal target = 1200 / 12 = 100. Deficit = 300.01.
        // To-target room = 100 * (1 - 0.10) = 90 net.
        // Remaining net = 210.01 => over-target gross = 210.01 / (1 - 0.50) = 420.02.
        // Total modal-target gap = 100 + 420.02 = 520.02 (annual target would give 300.01/0.9 = 333.34!).
        let gap = cg_gap_from_state(&state, &cg_spec, &product, &ctx, 0.0, 0, 1);
        let expected = 100.0 + (300.01 - 90.0) / 0.50;
        assert!(
            (gap - expected).abs() < 1e-9,
            "CG gap must use modal target (100), not annual (1200): got {gap}, expected {expected}"
        );
    }

    /// Issue #480 Item 2: shadow-account slices in `CycleContext` must be sized by
    /// `nlg.shadow_accounts.len()` (even when `shadow_coi_tables` is empty), must
    /// respect `charge.frequency` (Annual charges fire only in month 1 of each year),
    /// and must fail loudly if `shadow_accounts.len() > MAX_SHADOW_ACCOUNTS`.
    #[test]
    fn shadow_context_sizing_frequency_and_max_guard() {
        use crate::charges::{Charge, ChargeBasis, ChargeFrequency};
        use crate::nlg::{NlgType, NoLapseGuaranteeSpec, ShadowAccountSpec, ShadowAccountState};
        use crate::product_config::NlgTestFrequency;
        use crate::{FlexibleAssumptions, FlexibleProductEngine, PolicyState};
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };

        let table =
            MortalityTable::ultimate_only((0..=100).map(|a| (a, 0.002)).collect(), 0, 100, 100);
        let mort = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
        );

        let shadow_spec = ShadowAccountSpec {
            name: "s1".into(),
            credited_rate_schedule: vec![0.04],
            coi_table_name: String::new(),
            coi_rate_convention: crate::CoiRateConvention::Compound,
            charges: vec![
                Charge::new("monthly_admin", 10.0).with_frequency(ChargeFrequency::Monthly),
                Charge::new("annual_fee", 120.0).with_frequency(ChargeFrequency::Annual),
                Charge::new("prem_load", 0.05)
                    .with_basis(ChargeBasis::PercentOfPremium)
                    .with_frequency(ChargeFrequency::PerPremium),
            ],
            grace_period_months: 0,
        };

        let mut product = UniversalLifeProduct::new("SHADOW_FIX", 40, 100_000.0, 1_200.0);
        product.nlg = Some(NoLapseGuaranteeSpec {
            enabled: true,
            nlg_type: NlgType::ShadowAccount,
            catch_up_allowed: true,
            test_frequency: NlgTestFrequency::Monthly,
            accumulate_with_interest: false,
            accumulation_rate_monthly: 0.0,
            schedule_table_name: String::new(),
            shadow_accounts: vec![shadow_spec.clone(), shadow_spec.clone()],
            cg_buckets: None,
            guarantee_months: None,
        });

        let engine = FlexibleProductEngine::new();
        // Deliberately empty `shadow_coi_tables` (len 0) with 2 shadow accounts.
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);

        // Policy month 1 (anniversary): Annual fee (120) + Monthly admin (10) = 130.
        let mut state = PolicyState::from_ul_product(&product, 0.0);
        state.shadow_account_states = vec![
            ShadowAccountState {
                account_value: -50.0,
                consecutive_negative_months: 1,
                passing: false,
            },
            ShadowAccountState {
                account_value: -100.0,
                consecutive_negative_months: 1,
                passing: false,
            },
        ];
        let ctx_m1 = engine
            .build_cycle_context_impl(&mut state, &product, &assumptions, 0.0, None)
            .unwrap();
        assert_eq!(ctx_m1.shadow_expense_pcts_slice().len(), 2);
        assert_eq!(ctx_m1.shadow_flat_charges_slice().len(), 2);
        assert_eq!(ctx_m1.shadow_interest_rates_slice().len(), 2);
        assert!((ctx_m1.shadow_flat_charges_slice()[0] - 130.0).abs() < 1e-12);
        assert!((ctx_m1.shadow_expense_pcts_slice()[0] - 0.05).abs() < 1e-12);
        assert!(ctx_m1.shadow_interest_rates_slice()[0] > 0.0);

        // Policy month 2 (non-anniversary): Annual fee must NOT fire (flat = 10, not 130).
        state.policy_month = 2;
        state.attained_age_months = 40 * 12 + 1;
        let ctx_m2 = engine
            .build_cycle_context_impl(&mut state, &product, &assumptions, 0.0, None)
            .unwrap();
        assert!((ctx_m2.shadow_flat_charges_slice()[0] - 10.0).abs() < 1e-12);
        assert!((ctx_m2.shadow_expense_pcts_slice()[0] - 0.05).abs() < 1e-12);

        // Exceeding MAX_SHADOW_ACCOUNTS must error loudly instead of panicking.
        product.nlg.as_mut().unwrap().shadow_accounts = vec![shadow_spec; MAX_SHADOW_ACCOUNTS + 1];
        let err = engine
            .build_cycle_context_impl(&mut state, &product, &assumptions, 0.0, None)
            .unwrap_err();
        assert!(
            err.to_string().contains("MAX_SHADOW_ACCOUNTS"),
            "unexpected error: {err}"
        );
    }
}
