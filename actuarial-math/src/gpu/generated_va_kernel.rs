// AUTO-GENERATED from `actuarial-math/src/gpu/va_kernel_ir.rs` — DO NOT EDIT BY HAND.
// Regenerate via:
//   cargo test -p actuarial-math --lib gpu::va_kernel_ir::tests::regenerate_va_kernel_files -- --ignored

#![allow(clippy::all, unused_parens, unused_mut, unused_assignments)]

use super::va_nested::{VaMonthOutcome, VaPathStateF64, VaPolicyF64};

use super::va_nested::{
    FLAG_ANNUITIZATION_MONTH_SHIFT, FLAG_ANNUITIZED, FLAG_DEPLETED, FLAG_HAS_WITHDRAWN,
    FLAG_RETIRED, VA_AV_DEPLETION_THRESHOLD as AV_DEPLETION_THRESHOLD,
};

const INFORCE_FLOOR: f64 = crate::policy_month::conventions::INFORCE_FLOOR;

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn va_state_is_live_f64(flags: u32, inforce: f64) -> bool {
    return (((flags & FLAG_RETIRED) == 0_u32) && (inforce > INFORCE_FLOOR));
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn va_table_index_u32(offset: u32, cell: u32, stride: u32, policy_month: u32) -> u32 {
    let yr = ((((policy_month).max(1_u32) - 1_u32) / 12_u32)).min((stride - 1_u32));
    return ((offset + (cell * stride)) + yr);
}

#[inline]
pub(crate) fn lookup_va_table_f64(
table: &[f64],
offset: u32,
cell: u32,
stride: u32,
policy_month: u32,
) -> f64 {
    if ((stride == 0_u32) || (table.len() as u32 == 0_u32)) {
        return 0.0_f64;
    }
    return table[(va_table_index_u32(offset, cell, stride, policy_month)) as usize];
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
fn freq_per_year(freq: u32) -> f64 {
    if (freq == 0_u32) {
        return 12.0_f64;
    }
    if (freq == 1_u32) {
        return 4.0_f64;
    }
    return 1.0_f64;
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
fn sc_rate_for_year(p: &VaPolicyF64, year: u32) -> f64 {
    return (if (year == 1_u32) { p.sc[0] } else { (if (year == 2_u32) { p.sc[1] } else { (if (year == 3_u32) { p.sc[2] } else { (if (year == 4_u32) { p.sc[3] } else { (if (year == 5_u32) { p.sc[4] } else { (if (year == 6_u32) { p.sc[5] } else { (if (year == 7_u32) { p.sc[6] } else { (if (year == 8_u32) { p.sc[7] } else { 0.0_f64 }) }) }) }) }) }) }) });
}

#[inline]
fn apply_growth(kind: u32, step_freq: u32, stop_age: u32, stop_on_wd: bool, rate: f64, cap_mult: f64, base: f64, av: f64, initial_base: f64, month: u32, anniversary: bool, attained_age: u32, has_withdrawn: bool) -> f64 {
    if ((month <= 1_u32) || (kind == 0_u32)) {
        return base;
    }
    let stopped_age = ((stop_age > 0_u32) && (attained_age >= stop_age));
    if (kind == 1_u32) {
        if ((!(anniversary) || (base <= 0.0_f64)) || (stopped_age || (stop_on_wd && has_withdrawn))) {
            return base;
        }
        let mut next_b: f64 = (base * (1.0_f64 + rate));
        if ((cap_mult > 0.0_f64) && (initial_base > 0.0_f64)) {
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
    let mut ru: f64 = base;
    if (((base > 0.0_f64) && !(stopped_age)) && !((stop_on_wd && has_withdrawn))) {
        ru = (base * (1.0_f64 + rate));
        if ((cap_mult > 0.0_f64) && (initial_base > 0.0_f64)) {
            ru = (ru).min((initial_base * cap_mult));
        }
        ru = (ru).max(base);
    }
    if stopped_age {
        return ru;
    }
    return (ru).max(av);
}

/// Generated `f64` mirror of `va_inner_loop.wgsl::step_va_month`.
#[inline]
pub fn step_va_month_f64(
    state: &mut VaPathStateF64,
    p: &VaPolicyF64,
    returns: &[f64; 8],
    q_m: f64,
    w_m_base: f64,
) -> VaMonthOutcome {
    let mut flags = state.flags;
    let bom = state.inforce;
    if !va_state_is_live_f64(flags, bom) {
        state.flags = flags | FLAG_RETIRED;
        state.inforce = 0.0;
        return VaMonthOutcome::default();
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
        let mut gmib_pay: f64 = 0.0_f64;
        if ((month > am) && (((month - am) % 12_u32) == 0_u32)) {
            gmib_pay = gawa_rem_or_pay;
        }
        let eom = (bom * (1.0_f64 - q_m));
        let mut next_inforce: f64 = eom;
        if (eom <= INFORCE_FLOOR) {
            next_inforce = 0.0_f64;
            flags = (flags | FLAG_RETIRED);
        }
        let guarantee_claims = (eom * gmib_pay);
        let rider_fees = 0.0_f64;
        let total_fees = 0.0_f64;
        let expenses = (bom * p.maintenance_expense_monthly);
        state.inforce = next_inforce;
        state.flags = flags;
        state.policy_month = month + 1;
        state.attained_age_months += 1;
        return VaMonthOutcome {
            guarantee_claims,
            rider_fees,
            total_fees,
            expenses,
        };
    }

    let was_depleted = (flags & FLAG_DEPLETED) != 0;
    let has_wd = (flags & FLAG_HAS_WITHDRAWN) != 0;
    let mut initial_gmdb = p.initial_gmdb_base;
    let mut initial_lb = p.initial_lb_base;

    // 1. Consideration (month 1 single premium).
    if ((month == 1_u32) && (p.single_premium > 0.0_f64)) {
        let prem = p.single_premium;
        av = (av + prem);
        for c in 0..7 {
            sa[c] += prem * p.alloc[c];
        }
        if gmdb_elected {
            gmdb_base = (gmdb_base + prem);
            if (initial_gmdb <= 0.0_f64) {
                initial_gmdb = gmdb_base;
            }
        }
        if (lb_kind != 0_u32) {
            lb_base = (lb_base + prem);
            if (initial_lb <= 0.0_f64) {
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
        free_wd_rem = (p.free_withdrawal_pct * free_wd_base);
    }
    if (anniversary && (lb_kind == 2_u32)) {
        gawa_rem_or_pay = gmwb_bal_or_gawa;
    }
    // 3. Benefit-base growth (GMDB & living benefits).
    if gmdb_elected {
        gmdb_base = apply_growth(gmdb_growth_kind, gmdb_step_freq, gmdb_stop_age, gmdb_stop_on_wd, p.gmdb_rollup_rate, p.gmdb_cap_multiple, gmdb_base, av, initial_gmdb, month, anniversary, attained_age, has_wd);
    }
    if ((lb_kind != 0_u32) && ((lb_kind != 3_u32) || (maturity_month > 0_u32))) {
        let prev_lb = lb_base;
        lb_base = apply_growth(lb_growth_kind, lb_step_freq, lb_stop_age, lb_stop_on_wd, p.lb_rollup_rate, p.lb_cap_multiple, lb_base, av, initial_lb, month, anniversary, attained_age, has_wd);
        if (((lb_kind == 1_u32) && !(has_wd)) && ((lb_base > prev_lb) && (gmwb_bal_or_gawa > 0.0_f64))) {
            gmwb_bal_or_gawa = (gmwb_bal_or_gawa + (lb_base - prev_lb));
        }
        if ((lb_kind == 2_u32) && (has_wd && (lb_base > prev_lb))) {
            gmwb_bal_or_gawa = (p.gawa_pct_initial * lb_base);
            if anniversary {
                gawa_rem_or_pay = gmwb_bal_or_gawa;
            }
        }
    }
    // 4. Withdrawal (default elective withdrawal when not GMWB/GLWB).
    let av_before_wd = av;
    let mut gmwb_shortfall: f64 = 0.0_f64;
    let mut w: f64 = 0.0_f64;
    let mut guaranteed: f64 = 0.0_f64;
    let mut excess: f64 = 0.0_f64;
    if ((lb_kind != 1_u32) && (lb_kind != 2_u32)) {
        let requested = (p.withdrawal_utilization * free_wd_rem);
        let wd = ((requested).min(av_before_wd)).max(0.0_f64);
        w = wd;
        excess = ((wd - free_wd_rem)).max(0.0_f64);
    }
    if (lb_kind == 1_u32) {
        let due_now = ((anniversary && (month > 1_u32)) && ((attained_age >= wd_start_age) && ((gmwb_bal_or_gawa > 0.001_f64) && (lb_base > 0.0_f64))));
        if due_now {
            flags = (flags | FLAG_HAS_WITHDRAWN);
            let wag = (lb_base * p.wb_rate_or_gmib_rg);
            let wa = ((wag).min(gmwb_bal_or_gawa)).max(0.0_f64);
            gawa_rem_or_pay = wag;
            gmwb_bal_or_gawa = ((gmwb_bal_or_gawa - wa)).max(0.0_f64);
            if (gmwb_bal_or_gawa < 0.001_f64) {
                gmwb_bal_or_gawa = 0.0_f64;
                lb_base = 0.0_f64;
            }
            let from_av = ((wa).min(av_before_wd)).max(0.0_f64);
            gmwb_shortfall = ((wa - from_av)).max(0.0_f64);
            w = from_av;
            guaranteed = from_av;
        }
    }
    if (lb_kind == 2_u32) {
        let due = ((!(was_depleted) && anniversary) && ((attained_age >= wd_start_age) && (lb_base > 0.0_f64)));
        if due {
            if (((flags & FLAG_HAS_WITHDRAWN) == 0_u32) || (gmwb_bal_or_gawa <= 0.0_f64)) {
                gmwb_bal_or_gawa = (p.gawa_pct_initial * lb_base);
                gawa_rem_or_pay = gmwb_bal_or_gawa;
                flags = (flags | FLAG_HAS_WITHDRAWN);
            }
            let wd = ((gawa_rem_or_pay).min(av_before_wd)).max(0.0_f64);
            w = wd;
            guaranteed = wd;
        }
    }
    let sc_rate = sc_rate_for_year(p, year);
    let wd_charge = (sc_rate * excess);
    av = (av - w);
    free_wd_rem = ((free_wd_rem - (w - guaranteed))).max(0.0_f64);
    if (gmdb_elected && (av_before_wd > 0.0_f64)) {
        gmdb_base = (gmdb_base * (1.0_f64 - (w / av_before_wd)));
    }
    if (lb_kind == 2_u32) {
        let cv_pre = (av_before_wd - guaranteed);
        let mut factor: f64 = 1.0_f64;
        if ((excess > 0.0_f64) && (cv_pre > 0.0_f64)) {
            factor = ((1.0_f64 - (excess / cv_pre))).max(0.0_f64);
        }
        lb_base = (((lb_base - guaranteed) * factor)).max(0.0_f64);
        gmwb_bal_or_gawa = (gmwb_bal_or_gawa * factor);
        gawa_rem_or_pay = ((gawa_rem_or_pay - guaranteed)).max(0.0_f64);
    }
    if (((lb_kind >= 3_u32) && (lb_kind <= 6_u32)) && ((av_before_wd > 0.0_f64) && (w > 0.0_f64))) {
        lb_base = (lb_base * ((1.0_f64 - (w / av_before_wd))).max(0.0_f64));
    }
    // 5. Separate-account growth & contract charges.
    let av_before_growth = av;
    let mut av_after_fund: f64 = 0.0_f64;
    if reb == 0 {
        let mut factor = 0.0_f64;
        for c in 0..7 {
            factor += p.alloc[c] * (1.0 + returns[c]) * p.exp_factor[c];
        }
        av_after_fund = (av_before_growth * factor).max(0.0);
        for c in 0..7 {
            sa[c] = av_after_fund * p.alloc[c];
        }
    } else {
        let s_sum: f64 = sa.iter().take(7).sum();
        if rebalancing_falls_due(reb, month) || s_sum <= 0.0 {
            for c in 0..7 {
                sa[c] = av_before_growth * p.alloc[c];
            }
        } else {
            let k = av_before_growth / s_sum;
            for c in 0..7 {
                sa[c] *= k;
            }
        }
        let mut grown_sum = 0.0_f64;
        for c in 0..7 {
            sa[c] = (sa[c] * ((1.0 + returns[c]) * p.exp_factor[c])).max(0.0);
            grown_sum += sa[c];
        }
        av_after_fund = grown_sum.max(0.0);
    }
    let charge_factor = (1.0_f64 - p.me_plus_admin_monthly);
    let av_after_charges = ((av_after_fund * charge_factor)).max(0.0_f64);
    let contract_charges = (av_after_fund - av_after_charges);
    av = av_after_charges;
    // 6. Rider fees.
    let mut gmdb_fee: f64 = 0.0_f64;
    let mut lb_fee_active: bool = false;
    let mut lb_fee: f64 = 0.0_f64;
    if ((gmdb_elected && (p.gmdb_fee_rate > 0.0_f64)) && freq_falls_due(gmdb_fee_freq, month)) {
        let base = (if (gmdb_fee_basis == 1_u32) { av } else { gmdb_base });
        gmdb_fee = (((p.gmdb_fee_rate / freq_per_year(gmdb_fee_freq)) * base)).min(av);
        av = (av - gmdb_fee);
    }
    if (lb_kind == 1_u32) {
        lb_fee_active = (((flags & FLAG_DEPLETED) == 0_u32) && ((lb_base > 0.0_f64) || (gmwb_bal_or_gawa > 0.0_f64)));
    }
    if (lb_kind == 2_u32) {
        lb_fee_active = (((flags & FLAG_DEPLETED) == 0_u32) && (lb_base > 0.0_f64));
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
    if ((lb_fee_active && (p.lb_fee_rate > 0.0_f64)) && freq_falls_due(lb_fee_freq, month)) {
        let base = (if (lb_fee_basis == 1_u32) { av } else { lb_base });
        lb_fee = (((p.lb_fee_rate / freq_per_year(lb_fee_freq)) * base)).min(av);
        av = (av - lb_fee);
    }
    // 7. Depletion & GLWB/GMWB insurer payment.
    let mut glwb_payment: f64 = 0.0_f64;
    if ((lb_kind == 1_u32) && (((flags & FLAG_DEPLETED) == 0_u32) && (av <= AV_DEPLETION_THRESHOLD))) {
        flags = (flags | FLAG_DEPLETED);
    }
    if (lb_kind == 1_u32) {
        glwb_payment = gmwb_shortfall;
    }
    if ((lb_kind == 2_u32) && (((flags & FLAG_DEPLETED) == 0_u32) && (av <= AV_DEPLETION_THRESHOLD))) {
        flags = (flags | FLAG_DEPLETED);
    }
    if ((lb_kind == 2_u32) && (was_depleted && anniversary)) {
        if (issue_age >= for_life_min_age) {
            glwb_payment = gmwb_bal_or_gawa;
        } else {
            let pay = (gmwb_bal_or_gawa).min(lb_base);
            lb_base = ((lb_base - pay)).max(0.0_f64);
            glwb_payment = pay;
        }
    }
    // Rescale subaccounts after charges & fees.
    if reb != 0 {
        let s_sum_r: f64 = sa.iter().take(7).sum();
        if s_sum_r > 0.0_f64 {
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
    let mut gmab_topup: f64 = 0.0_f64;
    let at_maturity = ((maturity_month > 0_u32) && (month >= maturity_month));
    if (at_maturity && (lb_kind == 3_u32)) {
        if (av < lb_base) {
            gmab_topup = (lb_base - av);
            av = lb_base;
            let s_sum_r: f64 = sa.iter().take(7).sum();
            if s_sum_r > 0.0001_f64 {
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
    let mut death_benefit: f64 = av;
    if (is_depleted && (lb_kind != 1_u32)) {
        death_benefit = 0.0_f64;
    } else {
        if gmdb_elected {
            death_benefit = (av).max(gmdb_base);
        }
    }
    let surrender_charge = (sc_rate * ((av - free_wd_rem)).max(0.0_f64));
    let av_pre_mat = av;
    // 10. Maturity / annuitization / exhaustion.
    let mut maturity_benefit: f64 = 0.0_f64;
    let mut gmib_payment: f64 = 0.0_f64;
    let mut glwb_maturity_payment: f64 = 0.0_f64;
    let mut retire_after: bool = false;
    let mut maturity_handled: bool = false;
    if (at_maturity && (lb_kind == 1_u32)) {
        glwb_maturity_payment = ((gmwb_bal_or_gawa - av)).max(0.0_f64);
        maturity_benefit = av;
        gmwb_bal_or_gawa = 0.0_f64;
        lb_base = 0.0_f64;
        retire_after = true;
        maturity_handled = true;
    }
    if (at_maturity && (lb_kind == 4_u32)) {
        maturity_benefit = (av).max(lb_base);
        retire_after = true;
        maturity_handled = true;
    }
    if (at_maturity && (lb_kind == 5_u32)) {
        let v_ib = (lb_base * p.gmib_pv_factor);
        gmib_payment = ((v_ib - av)).max(0.0_f64);
        maturity_benefit = av;
        retire_after = true;
        maturity_handled = true;
    }
    if (at_maturity && (lb_kind == 6_u32)) {
        let v_ib = (lb_base * p.gmib_pv_factor);
        if (v_ib > av) {
            let annual_pay = (lb_base * p.wb_rate_or_gmib_rg);
            flags = ((flags | FLAG_ANNUITIZED) | ((month & 65535_u32) << FLAG_ANNUITIZATION_MONTH_SHIFT));
            gawa_rem_or_pay = annual_pay;
            av = 0.0_f64;
            for c in 0..7 {
                sa[c] = 0.0;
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
            guarantee_owed = (gmwb_bal_or_gawa > 0.001_f64);
        } else {
            if (lb_kind == 2_u32) {
                guarantee_owed = (is_depleted && ((issue_age >= for_life_min_age) || (lb_base > 0.0_f64)));
            }
        }
        let lb_active_base = (if ((lb_kind == 3_u32) && (maturity_month == 0_u32)) { 0.0_f64 } else { lb_base });
        if (((av <= 0.0_f64) && (gmdb_base <= 0.0_f64)) && ((lb_active_base <= 0.0_f64) && !(guarantee_owed))) {
            retire_after = true;
        }
    }
    // 11. Decrements (deaths first, then lapses).
    let deaths = (bom * q_m);
    let after_death = (bom - deaths);
    let lapses = (after_death * w_m_base);
    let eom = (after_death - lapses);
    // 12. Guarantee claims & fees.
    let db_excess = ((death_benefit - av_pre_mat)).max(0.0_f64);
    let mat_excess = ((maturity_benefit - av_pre_mat)).max(0.0_f64);
    let guarantee_claims = (((deaths * db_excess) + (bom * (glwb_payment + gmab_topup))) + (eom * ((mat_excess + gmib_payment) + glwb_maturity_payment)));
    let rider_fees = (bom * (gmdb_fee + lb_fee));
    let total_fees = ((bom * ((contract_charges + gmdb_fee) + (lb_fee + wd_charge))) + (lapses * surrender_charge));
    let expenses = (bom * p.maintenance_expense_monthly);
    let mut next_inforce: f64 = eom;
    if (retire_after || (eom <= INFORCE_FLOOR)) {
        next_inforce = 0.0_f64;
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

    VaMonthOutcome {
        guarantee_claims,
        rider_fees,
        total_fees,
        expenses,
    }
}
