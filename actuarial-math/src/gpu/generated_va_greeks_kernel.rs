// AUTO-GENERATED from `actuarial-math/src/gpu/va_kernel_ir.rs` — DO NOT EDIT BY HAND.
// Regenerate via:
//   cargo test -p actuarial-math --lib gpu::va_kernel_ir::tests::regenerate_va_kernel_files -- --ignored

#![allow(clippy::all, unused_parens, unused_mut, unused_assignments)]

use crate::ad::Dual;
use super::va_greeks::{
VA_BALANCED_EQUITY_WEIGHT, VA_BALANCED_FI_WEIGHT, VA_LANE_ASSET_CLASS_DELTA,
VA_LANE_DELTA, VA_LANE_FEE, VA_LANE_MORTALITY, VA_LANE_RHO, VaDualMonthOutcome,
VaDualPathState, VaDualPolicySeeds,
};
use super::va_nested::VaPolicyF64;

use super::va_nested::{
    FLAG_ANNUITIZATION_MONTH_SHIFT, FLAG_ANNUITIZED, FLAG_DEPLETED, FLAG_HAS_WITHDRAWN,
    FLAG_RETIRED, VA_AV_DEPLETION_THRESHOLD as AV_DEPLETION_THRESHOLD,
};

const INFORCE_FLOOR: f64 = crate::policy_month::conventions::INFORCE_FLOOR;

use super::generated_va_kernel::va_state_is_live_f64;

#[inline(always)]
fn sum_sa_dual<const N: usize>(sa: &[Dual<f64, N>; 8]) -> Dual<f64, N> {
    let mut acc = Dual::<f64, N>::zero();
    for c in 0..7 {
        acc += sa[c];
    }
    acc
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn monthly_decrement_mult_deriv_f64(r_m: f64) -> f64 {
    if ((r_m > 0.0_f64) && (r_m < 1.0_f64)) {
        let s = (1.0_f64 - r_m);
        let s2 = (s * s);
        let s4 = (s2 * s2);
        let s8 = (s4 * s4);
        let s11 = ((s8 * s2) * s);
        let denom = (12.0_f64 * s11);
        if (denom > 0.0_f64) {
            let q_annual = (((r_m * (1.0_f64 + s)) * (1.0_f64 + s2)) * ((1.0_f64 + s4) + s8));
            return (q_annual / denom);
        }
    }
    return 0.0_f64;
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn lane_fee_me_d_f64(kind: u32, param: u32) -> f64 {
    let enabled = ((kind == VA_LANE_FEE) && ((param == 0_u32) || (param == 1_u32)));
    return (if enabled { (1.0_f64 / 12.0_f64) } else { 0.0_f64 });
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn lane_fee_rider_d_f64(kind: u32, param: u32, elected: bool) -> f64 {
    let enabled = (((kind == VA_LANE_FEE) && ((param == 0_u32) || (param == 2_u32))) && elected);
    return (if enabled { 1.0_f64 } else { 0.0_f64 });
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn lane_gmib_pv_d_f64(kind: u32, d_dr: f64, d_dmort: f64) -> f64 {
    if (kind == VA_LANE_RHO) {
        return d_dr;
    }
    if (kind == VA_LANE_MORTALITY) {
        return d_dmort;
    }
    return 0.0_f64;
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn lane_mort_seed_d_f64(kind: u32, d_val: f64) -> f64 {
    return (if (kind == VA_LANE_MORTALITY) { d_val } else { 0.0_f64 });
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn lane_delta_weight_f64(kind: u32, param: u32, c: u32) -> f64 {
    if (kind == VA_LANE_DELTA) {
        if (param == 0_u32) {
            return 1.0_f64;
        }
        if (((c == 0_u32) || (c == 3_u32)) || ((c == 4_u32) || (c == 6_u32))) {
            return 1.0_f64;
        }
        if (c == 2_u32) {
            return VA_BALANCED_EQUITY_WEIGHT;
        }
        return 0.0_f64;
    }
    if ((kind == VA_LANE_ASSET_CLASS_DELTA) && (param == c)) {
        return 1.0_f64;
    }
    return 0.0_f64;
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn lane_gbm_mask_f64(kind: u32, param: u32) -> f64 {
    return (if ((kind == VA_LANE_RHO) && (param == 1_u32)) { 1.0_f64 } else { 0.0_f64 });
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn gbm_rho_drift_tangent_f64(c: u32, r_c: f64, r_eq: f64, r_fi: f64, r_rf: f64) -> f64 {
    if (((c == 0_u32) || (c == 3_u32)) || ((c == 4_u32) || (c == 6_u32))) {
        return ((1.0_f64 + r_c) / 12.0_f64);
    }
    let denom = (12.0_f64 * (1.0_f64 + r_rf));
    if (denom > 0.0_f64) {
        if ((c == 1_u32) || (c == 5_u32)) {
            return ((1.0_f64 + r_c) / denom);
        }
        if (c == 2_u32) {
            let d_eq = ((1.0_f64 + r_eq) / 12.0_f64);
            let d_fi = ((1.0_f64 + r_fi) / denom);
            return ((VA_BALANCED_EQUITY_WEIGHT * d_eq) + (VA_BALANCED_FI_WEIGHT * d_fi));
        }
    }
    return 0.0_f64;
}

#[inline]
fn freq_falls_due(freq: u32, month: u32) -> bool {
    let since_issue = ((month).max(1_u32) - 1_u32);
    if (freq == 0_u32) {
        return true;
    }
    if (freq == 1_u32) {
        return ((since_issue % 3_u32) == 0_u32);
    }
    return ((since_issue % 12_u32) == 0_u32);
}

#[inline]
fn freq_per_year<const N: usize>(freq: u32) -> Dual<f64, N> {
    if (freq == 0_u32) {
        return Dual::<f64, N>::constant(12.0_f64);
    }
    if (freq == 1_u32) {
        return Dual::<f64, N>::constant(4.0_f64);
    }
    return Dual::<f64, N>::constant(1.0_f64);
}

#[inline]
fn rebalancing_falls_due(reb: u32, month: u32) -> bool {
    let since_issue = ((month).max(1_u32) - 1_u32);
    if (reb == 0_u32) {
        return true;
    }
    if (reb == 1_u32) {
        return ((since_issue % 3_u32) == 0_u32);
    }
    if (reb == 2_u32) {
        return ((since_issue % 12_u32) == 0_u32);
    }
    return (month == 1_u32);
}

#[inline]
fn sc_rate_for_year<const N: usize>(p: &VaPolicyF64, year: u32) -> Dual<f64, N> {
    return (if (year == 1_u32) { Dual::<f64, N>::constant(p.sc[0]) } else { (if (year == 2_u32) { Dual::<f64, N>::constant(p.sc[1]) } else { (if (year == 3_u32) { Dual::<f64, N>::constant(p.sc[2]) } else { (if (year == 4_u32) { Dual::<f64, N>::constant(p.sc[3]) } else { (if (year == 5_u32) { Dual::<f64, N>::constant(p.sc[4]) } else { (if (year == 6_u32) { Dual::<f64, N>::constant(p.sc[5]) } else { (if (year == 7_u32) { Dual::<f64, N>::constant(p.sc[6]) } else { (if (year == 8_u32) { Dual::<f64, N>::constant(p.sc[7]) } else { Dual::<f64, N>::constant(0.0_f64) }) }) }) }) }) }) }) });
}

#[inline]
fn apply_growth<const N: usize>(kind: u32, step_freq: u32, stop_age: u32, stop_on_wd: bool, rate: Dual<f64, N>, cap_mult: Dual<f64, N>, base: Dual<f64, N>, av: Dual<f64, N>, initial_base: Dual<f64, N>, month: u32, anniversary: bool, attained_age: u32, has_withdrawn: bool) -> Dual<f64, N> {
    if ((month <= 1_u32) || (kind == 0_u32)) {
        return base;
    }
    let stopped_age = ((stop_age > 0_u32) && (attained_age >= stop_age));
    if (kind == 1_u32) {
        if ((!(anniversary) || ((base).val <= (Dual::<f64, N>::constant(0.0_f64)).val)) || (stopped_age || (stop_on_wd && has_withdrawn))) {
            return base;
        }
        let mut next_b: Dual<f64, N> = (base * (Dual::<f64, N>::constant(1.0_f64) + rate));
        if (((cap_mult).val > (Dual::<f64, N>::constant(0.0_f64)).val) && ((initial_base).val > (Dual::<f64, N>::constant(0.0_f64)).val)) {
            next_b = (next_b).min((initial_base * cap_mult));
        }
        return (next_b).max(base);
    }
    if (kind == 2_u32) {
        if (!(freq_falls_due(step_freq, month)) || stopped_age) {
            return base;
        }
        return (base).max(av);
    }
    if !(anniversary) {
        return base;
    }
    let mut ru: Dual<f64, N> = base;
    if ((((base).val > (Dual::<f64, N>::constant(0.0_f64)).val) && !(stopped_age)) && !((stop_on_wd && has_withdrawn))) {
        ru = (base * (Dual::<f64, N>::constant(1.0_f64) + rate));
        if (((cap_mult).val > (Dual::<f64, N>::constant(0.0_f64)).val) && ((initial_base).val > (Dual::<f64, N>::constant(0.0_f64)).val)) {
            ru = (ru).min((initial_base * cap_mult));
        }
        ru = (ru).max(base);
    }
    if stopped_age {
        return ru;
    }
    return (ru).max(av);
}

/// Generated forward-mode AD (`Dual<f64, N>`) mirror of `step_va_month`
/// emitted from the same `VaKernelSpec` IR as `generated_va_kernel.rs`.
#[inline]
pub fn step_va_month_dual<const N: usize>(
    state: &mut VaDualPathState<N>,
    p: &VaPolicyF64,
    seeds: &VaDualPolicySeeds<N>,
    returns: &[Dual<f64, N>; 8],
    q_m: Dual<f64, N>,
    w_m_base: Dual<f64, N>,
) -> VaDualMonthOutcome<N> {
    let mut flags = state.flags;
    let bom = state.inforce;
    if !va_state_is_live_f64(flags, bom.val) {
        state.flags = flags | FLAG_RETIRED;
        state.inforce = Dual::zero();
        return VaDualMonthOutcome::default();
    }

    let month = state.policy_month;
    let year = (month - 1) / 12 + 1;
    let anniversary = (month - 1).is_multiple_of(12);
    let attained_age = state.attained_age_months / 12;

    let w0 = p.cfg0[0];
    let w1 = p.cfg0[1];
    let w2 = p.cfg0[2];
    let issue_age = w0 & 0xFF;
    let reb = (w0 >> 8) & 0xF;
    let lb_kind = (w0 >> 12) & 0xF;
    let gmdb_elected = ((w0 >> 16) & 1) != 0;
    let gmab_auto_renew = ((w0 >> 17) & 1) != 0;
    let gmdb_fee_basis = (w0 >> 18) & 1;
    let lb_fee_basis = (w0 >> 19) & 1;
    let gmdb_fee_freq = (w0 >> 20) & 3;
    let lb_fee_freq = (w0 >> 22) & 3;
    let gmdb_growth_kind = (w0 >> 24) & 3;
    let lb_growth_kind = (w0 >> 26) & 3;
    let gmdb_stop_on_wd = ((w0 >> 28) & 1) != 0;
    let lb_stop_on_wd = ((w0 >> 29) & 1) != 0;

    let gmdb_step_freq = w1 & 3;
    let lb_step_freq = (w1 >> 2) & 3;
    let gmdb_stop_age = (w1 >> 8) & 0xFF;
    let lb_stop_age = (w1 >> 16) & 0xFF;
    let wd_start_age = (w1 >> 24) & 0xFF;

    let for_life_min_age = w2 & 0xFF;
    let rider_term_months = (w2 >> 8) & 0xFFF;

    let mut sa = state.sa;
    let mut av = state.account_value;
    let mut gmdb_base = state.gmdb_base;
    let mut lb_base = state.lb_base;
    let mut gmwb_bal_or_gawa = state.gmwb_balance_or_gawa;
    let mut free_wd_base = state.free_wd_base;
    let mut free_wd_rem = state.free_wd_remaining;
    let mut gawa_rem_or_pay = state.gawa_rem_or_annuity_pay;
    let mut maturity_month = state.maturity_month;

    // 0. Post-annuitization payout phase (`GmibLifeAnnuity`, IR-emitted).
    if (flags & FLAG_ANNUITIZED) != 0 {
        let am = (flags >> FLAG_ANNUITIZATION_MONTH_SHIFT);
        let mut gmib_pay: Dual<f64, N> = Dual::<f64, N>::constant(0.0_f64);
        if ((month > am) && (((month - am) % 12_u32) == 0_u32)) {
            gmib_pay = gawa_rem_or_pay;
        }
        let eom = (bom * (Dual::<f64, N>::constant(1.0_f64) - q_m));
        let mut next_inforce: Dual<f64, N> = eom;
        if ((eom).val <= (Dual::<f64, N>::constant(INFORCE_FLOOR)).val) {
            next_inforce = Dual::<f64, N>::constant(0.0_f64);
            flags = (flags | FLAG_RETIRED);
        }
        let guarantee_claims = (eom * gmib_pay);
        let rider_fees = Dual::<f64, N>::constant(0.0_f64);
        let total_fees = Dual::<f64, N>::constant(0.0_f64);
        let expenses = (bom * Dual::<f64, N>::constant(p.maintenance_expense_monthly));
        state.inforce = next_inforce;
        state.flags = flags;
        state.policy_month = month + 1;
        state.attained_age_months += 1;
        return VaDualMonthOutcome {
            guarantee_claims,
            rider_fees,
            total_fees,
            expenses,
        };
    }

    let was_depleted = (flags & FLAG_DEPLETED) != 0;
    let has_wd = (flags & FLAG_HAS_WITHDRAWN) != 0;
    let mut initial_gmdb = Dual::<f64, N>::constant(p.initial_gmdb_base);
    let mut initial_lb = Dual::<f64, N>::constant(p.initial_lb_base);

    // 1. Consideration (month 1 single premium).
    if ((month == 1_u32) && ((Dual::<f64, N>::constant(p.single_premium)).val > (Dual::<f64, N>::constant(0.0_f64)).val)) {
        let prem = Dual::<f64, N>::constant(p.single_premium);
        av = (av + prem);
        for c in 0..7 {
            sa[c] += prem * p.alloc[c];
        }
        if gmdb_elected {
            gmdb_base = (gmdb_base + prem);
            if ((initial_gmdb).val <= (Dual::<f64, N>::constant(0.0_f64)).val) {
                initial_gmdb = gmdb_base;
            }
        }
        if (lb_kind != 0_u32) {
            lb_base = (lb_base + prem);
            if ((initial_lb).val <= (Dual::<f64, N>::constant(0.0_f64)).val) {
                initial_lb = lb_base;
            }
            if (lb_kind == 1_u32) {
                gmwb_bal_or_gawa = (gmwb_bal_or_gawa + prem);
            }
            if ((lb_kind >= 3_u32) && (maturity_month == 0_u32)) {
                maturity_month = rider_term_months;
            }
        }
    }
    // 2. Anniversary free-withdrawal reset.
    if anniversary {
        free_wd_base = av;
        free_wd_rem = (Dual::<f64, N>::constant(p.free_withdrawal_pct) * free_wd_base);
    }
    if (anniversary && (lb_kind == 2_u32)) {
        gawa_rem_or_pay = gmwb_bal_or_gawa;
    }
    // 3. Benefit-base growth (GMDB & living benefits).
    if gmdb_elected {
        gmdb_base = apply_growth::<N>(gmdb_growth_kind, gmdb_step_freq, gmdb_stop_age, gmdb_stop_on_wd, Dual::<f64, N>::constant(p.gmdb_rollup_rate), Dual::<f64, N>::constant(p.gmdb_cap_multiple), gmdb_base, av, initial_gmdb, month, anniversary, attained_age, has_wd);
    }
    if ((lb_kind != 0_u32) && ((lb_kind != 3_u32) || (maturity_month > 0_u32))) {
        let prev_lb = lb_base;
        lb_base = apply_growth::<N>(lb_growth_kind, lb_step_freq, lb_stop_age, lb_stop_on_wd, Dual::<f64, N>::constant(p.lb_rollup_rate), Dual::<f64, N>::constant(p.lb_cap_multiple), lb_base, av, initial_lb, month, anniversary, attained_age, has_wd);
        if (((lb_kind == 1_u32) && !(has_wd)) && (((lb_base).val > (prev_lb).val) && ((gmwb_bal_or_gawa).val > (Dual::<f64, N>::constant(0.0_f64)).val))) {
            gmwb_bal_or_gawa = (gmwb_bal_or_gawa + (lb_base - prev_lb));
        }
        if ((lb_kind == 2_u32) && (has_wd && ((lb_base).val > (prev_lb).val))) {
            gmwb_bal_or_gawa = (Dual::<f64, N>::constant(p.gawa_pct_initial) * lb_base);
            if anniversary {
                gawa_rem_or_pay = gmwb_bal_or_gawa;
            }
        }
    }
    // 4. Withdrawal (default elective withdrawal when not GMWB/GLWB).
    let av_before_wd = av;
    let mut gmwb_shortfall: Dual<f64, N> = Dual::<f64, N>::constant(0.0_f64);
    let mut w: Dual<f64, N> = Dual::<f64, N>::constant(0.0_f64);
    let mut guaranteed: Dual<f64, N> = Dual::<f64, N>::constant(0.0_f64);
    let mut excess: Dual<f64, N> = Dual::<f64, N>::constant(0.0_f64);
    if ((lb_kind != 1_u32) && (lb_kind != 2_u32)) {
        let requested = (Dual::<f64, N>::constant(p.withdrawal_utilization) * free_wd_rem);
        let wd = ((requested).min(av_before_wd)).max(Dual::<f64, N>::constant(0.0_f64));
        w = wd;
        excess = ((wd - free_wd_rem)).max(Dual::<f64, N>::constant(0.0_f64));
    }
    if (lb_kind == 1_u32) {
        let due_now = ((anniversary && (month > 1_u32)) && ((attained_age >= wd_start_age) && (((gmwb_bal_or_gawa).val > (Dual::<f64, N>::constant(0.001_f64)).val) && ((lb_base).val > (Dual::<f64, N>::constant(0.0_f64)).val))));
        if due_now {
            flags = (flags | FLAG_HAS_WITHDRAWN);
            let wag = (lb_base * seeds.wb_rate_or_gmib_rg);
            let wa = ((wag).min(gmwb_bal_or_gawa)).max(Dual::<f64, N>::constant(0.0_f64));
            gawa_rem_or_pay = wag;
            gmwb_bal_or_gawa = ((gmwb_bal_or_gawa - wa)).max(Dual::<f64, N>::constant(0.0_f64));
            if ((gmwb_bal_or_gawa).val < (Dual::<f64, N>::constant(0.001_f64)).val) {
                gmwb_bal_or_gawa = Dual::<f64, N>::constant(0.0_f64);
                lb_base = Dual::<f64, N>::constant(0.0_f64);
            }
            let from_av = ((wa).min(av_before_wd)).max(Dual::<f64, N>::constant(0.0_f64));
            gmwb_shortfall = ((wa - from_av)).max(Dual::<f64, N>::constant(0.0_f64));
            w = from_av;
            guaranteed = from_av;
        }
    }
    if (lb_kind == 2_u32) {
        let due = ((!(was_depleted) && anniversary) && ((attained_age >= wd_start_age) && ((lb_base).val > (Dual::<f64, N>::constant(0.0_f64)).val)));
        if due {
            if (((flags & FLAG_HAS_WITHDRAWN) == 0_u32) || ((gmwb_bal_or_gawa).val <= (Dual::<f64, N>::constant(0.0_f64)).val)) {
                gmwb_bal_or_gawa = (Dual::<f64, N>::constant(p.gawa_pct_initial) * lb_base);
                gawa_rem_or_pay = gmwb_bal_or_gawa;
                flags = (flags | FLAG_HAS_WITHDRAWN);
            }
            let wd = ((gawa_rem_or_pay).min(av_before_wd)).max(Dual::<f64, N>::constant(0.0_f64));
            w = wd;
            guaranteed = wd;
        }
    }
    let sc_rate = sc_rate_for_year::<N>(p, year);
    let wd_charge = (sc_rate * excess);
    av = (av - w);
    free_wd_rem = ((free_wd_rem - (w - guaranteed))).max(Dual::<f64, N>::constant(0.0_f64));
    if (gmdb_elected && ((av_before_wd).val > (Dual::<f64, N>::constant(0.0_f64)).val)) {
        gmdb_base = (gmdb_base * (Dual::<f64, N>::constant(1.0_f64) - (w / av_before_wd)));
    }
    if (lb_kind == 2_u32) {
        let cv_pre = (av_before_wd - guaranteed);
        let mut factor: Dual<f64, N> = Dual::<f64, N>::constant(1.0_f64);
        if (((excess).val > (Dual::<f64, N>::constant(0.0_f64)).val) && ((cv_pre).val > (Dual::<f64, N>::constant(0.0_f64)).val)) {
            factor = ((Dual::<f64, N>::constant(1.0_f64) - (excess / cv_pre))).max(Dual::<f64, N>::constant(0.0_f64));
        }
        lb_base = (((lb_base - guaranteed) * factor)).max(Dual::<f64, N>::constant(0.0_f64));
        gmwb_bal_or_gawa = (gmwb_bal_or_gawa * factor);
        gawa_rem_or_pay = ((gawa_rem_or_pay - guaranteed)).max(Dual::<f64, N>::constant(0.0_f64));
    }
    if (((lb_kind >= 3_u32) && (lb_kind <= 6_u32)) && (((av_before_wd).val > (Dual::<f64, N>::constant(0.0_f64)).val) && ((w).val > (Dual::<f64, N>::constant(0.0_f64)).val))) {
        lb_base = (lb_base * ((Dual::<f64, N>::constant(1.0_f64) - (w / av_before_wd))).max(Dual::<f64, N>::constant(0.0_f64)));
    }
    // 5. Separate-account growth & contract charges.
    let av_before_growth = av;
    let mut av_after_fund: Dual<f64, N> = Dual::<f64, N>::constant(0.0_f64);
    if reb == 0 {
        let mut factor = Dual::<f64, N>::zero();
        for c in 0..7 {
            factor += p.alloc[c] * (Dual::one() + returns[c]) * p.exp_factor[c];
        }
        av_after_fund = (av_before_growth * factor).max(Dual::zero());
        for c in 0..7 {
            sa[c] = av_after_fund * p.alloc[c];
        }
    } else {
        let s_sum: Dual<f64, N> = sum_sa_dual(&sa);
        if rebalancing_falls_due(reb, month) || s_sum.val <= 0.0 {
            for c in 0..7 {
                sa[c] = av_before_growth * p.alloc[c];
            }
        } else {
            let k = av_before_growth / s_sum;
            for c in 0..7 {
                sa[c] *= k;
            }
        }
        let mut grown_sum = Dual::<f64, N>::zero();
        for c in 0..7 {
            sa[c] = (sa[c] * ((Dual::one() + returns[c]) * p.exp_factor[c])).max(Dual::zero());
            grown_sum += sa[c];
        }
        av_after_fund = grown_sum.max(Dual::zero());
    }
    let charge_factor = (Dual::<f64, N>::constant(1.0_f64) - seeds.me_plus_admin_monthly);
    let av_after_charges = ((av_after_fund * charge_factor)).max(Dual::<f64, N>::constant(0.0_f64));
    let contract_charges = (av_after_fund - av_after_charges);
    av = av_after_charges;
    // 6. Rider fees.
    let mut gmdb_fee: Dual<f64, N> = Dual::<f64, N>::constant(0.0_f64);
    let mut lb_fee_active: bool = false;
    let mut lb_fee: Dual<f64, N> = Dual::<f64, N>::constant(0.0_f64);
    if ((gmdb_elected && ((seeds.gmdb_fee_rate).val > (Dual::<f64, N>::constant(0.0_f64)).val)) && freq_falls_due(gmdb_fee_freq, month)) {
        let base = (if (gmdb_fee_basis == 1_u32) { av } else { gmdb_base });
        gmdb_fee = (((seeds.gmdb_fee_rate / freq_per_year::<N>(gmdb_fee_freq)) * base)).min(av);
        av = (av - gmdb_fee);
    }
    if (lb_kind == 1_u32) {
        lb_fee_active = (((flags & FLAG_DEPLETED) == 0_u32) && (((lb_base).val > (Dual::<f64, N>::constant(0.0_f64)).val) || ((gmwb_bal_or_gawa).val > (Dual::<f64, N>::constant(0.0_f64)).val)));
    }
    if (lb_kind == 2_u32) {
        lb_fee_active = (((flags & FLAG_DEPLETED) == 0_u32) && ((lb_base).val > (Dual::<f64, N>::constant(0.0_f64)).val));
    }
    if (lb_kind == 3_u32) {
        lb_fee_active = (maturity_month > 0_u32);
    }
    if (lb_kind == 4_u32) {
        lb_fee_active = true;
    }
    if ((lb_kind == 5_u32) || (lb_kind == 6_u32)) {
        lb_fee_active = true;
    }
    if ((lb_fee_active && ((seeds.lb_fee_rate).val > (Dual::<f64, N>::constant(0.0_f64)).val)) && freq_falls_due(lb_fee_freq, month)) {
        let base = (if (lb_fee_basis == 1_u32) { av } else { lb_base });
        lb_fee = (((seeds.lb_fee_rate / freq_per_year::<N>(lb_fee_freq)) * base)).min(av);
        av = (av - lb_fee);
    }
    // 7. Depletion & GLWB/GMWB insurer payment.
    let mut glwb_payment: Dual<f64, N> = Dual::<f64, N>::constant(0.0_f64);
    if ((lb_kind == 1_u32) && (((flags & FLAG_DEPLETED) == 0_u32) && ((av).val <= (Dual::<f64, N>::constant(AV_DEPLETION_THRESHOLD)).val))) {
        flags = (flags | FLAG_DEPLETED);
    }
    if (lb_kind == 1_u32) {
        glwb_payment = gmwb_shortfall;
    }
    if ((lb_kind == 2_u32) && (((flags & FLAG_DEPLETED) == 0_u32) && ((av).val <= (Dual::<f64, N>::constant(AV_DEPLETION_THRESHOLD)).val))) {
        flags = (flags | FLAG_DEPLETED);
    }
    if ((lb_kind == 2_u32) && (was_depleted && anniversary)) {
        if (issue_age >= for_life_min_age) {
            glwb_payment = gmwb_bal_or_gawa;
        } else {
            let pay = (gmwb_bal_or_gawa).min(lb_base);
            lb_base = ((lb_base - pay)).max(Dual::<f64, N>::constant(0.0_f64));
            glwb_payment = pay;
        }
    }
    // Rescale subaccounts after charges & fees.
    if reb != 0 {
        let s_sum_r: Dual<f64, N> = sum_sa_dual(&sa);
        if s_sum_r.val > 0.0_f64 {
            let k_r = av / s_sum_r;
            for c in 0..7 {
                sa[c] *= k_r;
            }
        }
    } else {
        for c in 0..7 {
            sa[c] = av * p.alloc[c];
        }
    }
    // 8. GMAB maturity event.
    let mut gmab_topup: Dual<f64, N> = Dual::<f64, N>::constant(0.0_f64);
    let at_maturity = ((maturity_month > 0_u32) && (month >= maturity_month));
    if (at_maturity && (lb_kind == 3_u32)) {
        if ((av).val < (lb_base).val) {
            gmab_topup = (lb_base - av);
            av = lb_base;
            let s_sum_r: Dual<f64, N> = sum_sa_dual(&sa);
            if s_sum_r.val > 0.0001_f64 {
                let k_r = av / s_sum_r;
                for c in 0..7 {
                    sa[c] *= k_r;
                }
            } else {
                for c in 0..7 {
                    sa[c] = av * p.alloc[c];
                }
            }
            maturity_month = 0_u32;
        } else {
            if gmab_auto_renew {
                lb_base = av;
                maturity_month = (month + rider_term_months);
            } else {
                maturity_month = 0_u32;
            }
        }
    }
    // 9. Death benefit & surrender charge.
    let is_depleted = ((flags & FLAG_DEPLETED) != 0_u32);
    let mut death_benefit: Dual<f64, N> = av;
    if (is_depleted && (lb_kind != 1_u32)) {
        death_benefit = Dual::<f64, N>::constant(0.0_f64);
    } else {
        if gmdb_elected {
            death_benefit = (av).max(gmdb_base);
        }
    }
    let surrender_charge = (sc_rate * ((av - free_wd_rem)).max(Dual::<f64, N>::constant(0.0_f64)));
    let av_pre_mat = av;
    // 10. Maturity / annuitization / exhaustion.
    let mut maturity_benefit: Dual<f64, N> = Dual::<f64, N>::constant(0.0_f64);
    let mut gmib_payment: Dual<f64, N> = Dual::<f64, N>::constant(0.0_f64);
    let mut glwb_maturity_payment: Dual<f64, N> = Dual::<f64, N>::constant(0.0_f64);
    let mut retire_after: bool = false;
    let mut maturity_handled: bool = false;
    if (at_maturity && (lb_kind == 1_u32)) {
        glwb_maturity_payment = ((gmwb_bal_or_gawa - av)).max(Dual::<f64, N>::constant(0.0_f64));
        maturity_benefit = av;
        gmwb_bal_or_gawa = Dual::<f64, N>::constant(0.0_f64);
        lb_base = Dual::<f64, N>::constant(0.0_f64);
        retire_after = true;
        maturity_handled = true;
    }
    if (at_maturity && (lb_kind == 4_u32)) {
        maturity_benefit = (av).max(lb_base);
        retire_after = true;
        maturity_handled = true;
    }
    if (at_maturity && (lb_kind == 5_u32)) {
        let v_ib = (lb_base * seeds.gmib_pv_factor);
        gmib_payment = ((v_ib - av)).max(Dual::<f64, N>::constant(0.0_f64));
        maturity_benefit = av;
        retire_after = true;
        maturity_handled = true;
    }
    if (at_maturity && (lb_kind == 6_u32)) {
        let v_ib = (lb_base * seeds.gmib_pv_factor);
        if ((v_ib).val > (av).val) {
            let annual_pay = (lb_base * seeds.wb_rate_or_gmib_rg);
            flags = ((flags | FLAG_ANNUITIZED) | ((month & 65535_u32) << FLAG_ANNUITIZATION_MONTH_SHIFT));
            gawa_rem_or_pay = annual_pay;
            av = Dual::<f64, N>::constant(0.0_f64);
            for c in 0..7 {
                sa[c] = Dual::zero();
            }
            gmib_payment = annual_pay;
        } else {
            maturity_benefit = av;
            retire_after = true;
        }
        maturity_handled = true;
    }
    if !(maturity_handled) {
        let mut guarantee_owed: bool = false;
        if (lb_kind == 1_u32) {
            guarantee_owed = ((gmwb_bal_or_gawa).val > (Dual::<f64, N>::constant(0.001_f64)).val);
        } else {
            if (lb_kind == 2_u32) {
                guarantee_owed = (is_depleted && ((issue_age >= for_life_min_age) || ((lb_base).val > (Dual::<f64, N>::constant(0.0_f64)).val)));
            }
        }
        let lb_active_base = (if ((lb_kind == 3_u32) && (maturity_month == 0_u32)) { Dual::<f64, N>::constant(0.0_f64) } else { lb_base });
        if ((((av).val <= (Dual::<f64, N>::constant(0.0_f64)).val) && ((gmdb_base).val <= (Dual::<f64, N>::constant(0.0_f64)).val)) && (((lb_active_base).val <= (Dual::<f64, N>::constant(0.0_f64)).val) && !(guarantee_owed))) {
            retire_after = true;
        }
    }
    // 11. Decrements (deaths first, then lapses).
    let deaths = (bom * q_m);
    let after_death = (bom - deaths);
    let lapses = (after_death * w_m_base);
    let eom = (after_death - lapses);
    // 12. Guarantee claims & fees.
    let db_excess = ((death_benefit - av_pre_mat)).max(Dual::<f64, N>::constant(0.0_f64));
    let mat_excess = ((maturity_benefit - av_pre_mat)).max(Dual::<f64, N>::constant(0.0_f64));
    let guarantee_claims = (((deaths * db_excess) + (bom * (glwb_payment + gmab_topup))) + (eom * ((mat_excess + gmib_payment) + glwb_maturity_payment)));
    let rider_fees = (bom * (gmdb_fee + lb_fee));
    let total_fees = ((bom * ((contract_charges + gmdb_fee) + (lb_fee + wd_charge))) + (lapses * surrender_charge));
    let expenses = (bom * Dual::<f64, N>::constant(p.maintenance_expense_monthly));
    let mut next_inforce: Dual<f64, N> = eom;
    if (retire_after || ((eom).val <= (Dual::<f64, N>::constant(INFORCE_FLOOR)).val)) {
        next_inforce = Dual::<f64, N>::constant(0.0_f64);
        flags = (flags | FLAG_RETIRED);
    }

    state.sa = sa;
    state.account_value = av;
    state.gmdb_base = gmdb_base;
    state.lb_base = lb_base;
    state.gmwb_balance_or_gawa = gmwb_bal_or_gawa;
    state.free_wd_base = free_wd_base;
    state.free_wd_remaining = free_wd_rem;
    state.gawa_rem_or_annuity_pay = gawa_rem_or_pay;
    state.maturity_month = maturity_month;
    state.inforce = next_inforce;
    state.flags = flags;
    state.policy_month = month + 1;
    state.attained_age_months += 1;

    VaDualMonthOutcome {
        guarantee_claims,
        rider_fees,
        total_fees,
        expenses,
    }
}
