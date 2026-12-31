// AUTO-GENERATED from `actuarial-math/src/gpu/rila_kernel_ir.rs` — DO NOT EDIT BY HAND.
// Regenerate via:
//   cargo test -p actuarial-math --lib gpu::rila_kernel_ir::tests::regenerate_rila_kernel_files -- --ignored

#![allow(clippy::all, unused_parens, unused_mut, unused_assignments)]

use super::rila_kernel_ir::{
    RILA_FLAG_AG54_ACTIVE, RILA_FLAG_FLOOR_ACTIVE, RILA_FLAG_HAS_CAP,
    RILA_FLAG_HAS_TERM_START_MVR, RILA_FLAG_ROP_ACTIVE, RILA_FLAG_STRATEGY_MASK, RilaPolicyF64,
};

const INFORCE_FLOOR: f64 = crate::policy_month::conventions::INFORCE_FLOOR;

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn rila_erf_f64(x_in: f64) -> f64 {
    let sign = if (x_in < 0.0_f64) { -1.0_f64 } else { 1.0_f64 };
    let x = (x_in).abs();
    let t = (1.0_f64 / (1.0_f64 + (0.3275911_f64 * x)));
    let y = (1.0_f64 - ((((((((((1.061405429_f64 * t) - 1.453152027_f64) * t) + 1.421413741_f64) * t) - 0.284496736_f64) * t) + 0.254829592_f64) * t) * crate::common::det_math::exp(((-(x)) * x))));
    return (sign * y);
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn rila_norm_cdf_f64(x: f64) -> f64 {
    return (0.5_f64 * (1.0_f64 + rila_erf_f64((x * 0.7071067811865476_f64))));
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn rila_bs_call_f64(s: f64, k: f64, tau: f64, r: f64, q: f64, sigma: f64) -> f64 {
    if (k <= 0.0_f64) {
        return ((s * crate::common::det_math::exp(((-(q)) * (tau).max(0.0_f64))))).max(0.0_f64);
    }
    if (((tau <= 0.0_f64) || (sigma <= 0.0_f64)) || (s <= 0.0_f64)) {
        let t = (tau).max(0.0_f64);
        return (((s * crate::common::det_math::exp(((-(q)) * t))) - (k * crate::common::det_math::exp(((-(r)) * t))))).max(0.0_f64);
    }
    let sqrt_t = (tau).sqrt();
    let d1 = ((crate::common::det_math::ln((s / k)) + (((r - q) + (0.5_f64 * (sigma * sigma))) * tau)) / (sigma * sqrt_t));
    let d2 = (d1 - (sigma * sqrt_t));
    return ((((s * crate::common::det_math::exp(((-(q)) * tau))) * rila_norm_cdf_f64(d1)) - ((k * crate::common::det_math::exp(((-(r)) * tau))) * rila_norm_cdf_f64(d2)))).max(0.0_f64);
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn rila_bs_put_f64(s: f64, k: f64, tau: f64, r: f64, q: f64, sigma: f64) -> f64 {
    if (k <= 0.0_f64) {
        return 0.0_f64;
    }
    if (((tau <= 0.0_f64) || (sigma <= 0.0_f64)) || (s <= 0.0_f64)) {
        let t = (tau).max(0.0_f64);
        return (((k * crate::common::det_math::exp(((-(r)) * t))) - (s * crate::common::det_math::exp(((-(q)) * t))))).max(0.0_f64);
    }
    let sqrt_t = (tau).sqrt();
    let d1 = ((crate::common::det_math::ln((s / k)) + (((r - q) + (0.5_f64 * (sigma * sigma))) * tau)) / (sigma * sqrt_t));
    let d2 = (d1 - (sigma * sqrt_t));
    return ((((k * crate::common::det_math::exp(((-(r)) * tau))) * rila_norm_cdf_f64((-(d2)))) - ((s * crate::common::det_math::exp(((-(q)) * tau))) * rila_norm_cdf_f64((-(d1)))))).max(0.0_f64);
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn rila_bs_binary_call_f64(s: f64, k: f64, tau: f64, r: f64, q: f64, sigma: f64) -> f64 {
    if ((tau <= 0.0_f64) || (sigma <= 0.0_f64)) {
        return if (s >= k) { 1.0_f64 } else { 0.0_f64 };
    }
    if (s <= 0.0_f64) {
        return if (k <= 0.0_f64) { crate::common::det_math::exp(((-(r)) * tau)) } else { 0.0_f64 };
    }
    if (k <= 0.0_f64) {
        return crate::common::det_math::exp(((-(r)) * tau));
    }
    let sqrt_t = (tau).sqrt();
    let d2 = ((crate::common::det_math::ln((s / k)) + (((r - q) - (0.5_f64 * (sigma * sigma))) * tau)) / (sigma * sqrt_t));
    return (crate::common::det_math::exp(((-(r)) * tau)) * rila_norm_cdf_f64(d2));
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn rila_credit_rate_f64(strat_kind: u32, has_cap: bool, cap_step_edge: f64, buf_flr: f64, r: f64) -> f64 {
    if (strat_kind == 0_u32) {
        if (r >= 0.0_f64) {
            return if has_cap { (r).min(cap_step_edge) } else { r };
        }
        return ((r + buf_flr)).min(0.0_f64);
    } else {
        if (strat_kind == 1_u32) {
            if (r >= 0.0_f64) {
                return if has_cap { (r).min(cap_step_edge) } else { r };
            }
            return (r).max((-(buf_flr)));
        } else {
            if (strat_kind == 2_u32) {
                if (r >= 0.0_f64) {
                    return cap_step_edge;
                }
                return ((r + buf_flr)).min(0.0_f64);
            } else {
                if (r >= (-(buf_flr))) {
                    return cap_step_edge;
                }
                return (r + buf_flr);
            }
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn rila_derivative_proxy_f64(strat_kind: u32, has_cap: bool, cap_step_edge: f64, buf_flr: f64, s: f64, i_s: f64, tau: f64, r: f64, q: f64, sig: f64) -> (f64, f64) {
    if (i_s <= 0.0_f64) {
        return (0.0_f64, 0.0_f64);
    }
    if (strat_kind == 0_u32) {
        let c_atm = rila_bs_call_f64(s, i_s, tau, r, q, sig);
        let c_cap = if has_cap { rila_bs_call_f64(s, (i_s * (1.0_f64 + cap_step_edge)), tau, r, q, sig) } else { 0.0_f64 };
        let p_buf = rila_bs_put_f64(s, (i_s * (1.0_f64 - buf_flr)), tau, r, q, sig);
        return ((((c_atm - c_cap) - p_buf) / i_s), ((((c_atm).abs() + (c_cap).abs()) + (p_buf).abs()) / i_s));
    } else {
        if (strat_kind == 1_u32) {
            let c_atm = rila_bs_call_f64(s, i_s, tau, r, q, sig);
            let c_cap = if has_cap { rila_bs_call_f64(s, (i_s * (1.0_f64 + cap_step_edge)), tau, r, q, sig) } else { 0.0_f64 };
            let p_atm = rila_bs_put_f64(s, i_s, tau, r, q, sig);
            let p_flr = rila_bs_put_f64(s, (i_s * (1.0_f64 - buf_flr)), tau, r, q, sig);
            return (((((c_atm - c_cap) - p_atm) + p_flr) / i_s), (((((c_atm).abs() + (c_cap).abs()) + (p_atm).abs()) + (p_flr).abs()) / i_s));
        } else {
            if (strat_kind == 2_u32) {
                let q_step = ((cap_step_edge * i_s) * rila_bs_binary_call_f64(s, i_s, tau, r, q, sig));
                let p_buf = rila_bs_put_f64(s, (i_s * (1.0_f64 - buf_flr)), tau, r, q, sig);
                return (((q_step - p_buf) / i_s), (((q_step).abs() + (p_buf).abs()) / i_s));
            } else {
                let k_buf = (i_s * (1.0_f64 - buf_flr));
                let q_edge = ((cap_step_edge * i_s) * rila_bs_binary_call_f64(s, k_buf, tau, r, q, sig));
                let p_buf = rila_bs_put_f64(s, k_buf, tau, r, q, sig);
                return (((q_edge - p_buf) / i_s), (((q_edge).abs() + (p_buf).abs()) / i_s));
            }
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn rila_derivative_proxy_beta_f64(strat_kind: u32, has_cap: bool, cap_step_edge: f64, buf_flr: f64, s: f64, i_s: f64, tau: f64, r: f64, q: f64, sig: f64) -> f64 {
    return (rila_derivative_proxy_f64(strat_kind, has_cap, cap_step_edge, buf_flr, s, i_s, tau, r, q, sig)).0;
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn rila_ag54_interim_value_f64(strat_kind: u32, has_cap: bool, cap_step_edge: f64, buf_flr: f64, ia: f64, initial_beta: f64, index_level: f64, term_start_level: f64, months_elapsed: u32, term_months: u32, transfer_period_months: u32, mvr_0: f64, mvr_t: f64, div_yield: f64, vol: f64, kappa: f64) -> f64 {
    if ((ia <= 0.0_f64) || (term_months == 0_u32)) {
        return 0.0_f64;
    }
    if ((((transfer_period_months > 0_u32) && (months_elapsed > 0_u32)) && (months_elapsed <= transfer_period_months)) && (months_elapsed < term_months)) {
        return ia;
    }
    let rem_m = if (term_months > months_elapsed) { (term_months - months_elapsed) } else { 0_u32 };
    let tau = (f64::from(rem_m) / 12.0_f64);
    let term_years = (f64::from(term_months) / 12.0_f64);
    let b_t = ((initial_beta * ia) * (tau / term_years));
    let mut rate_factor: f64 = 1.0_f64;
    if ((((mvr_0 - mvr_t)).abs() >= INFORCE_FLOOR) && (tau > 0.0_f64)) {
        rate_factor = crate::common::det_math::pow(((1.0_f64 + mvr_0) / (1.0_f64 + mvr_t)), tau);
    }
    let f_t = ((ia - b_t) * rate_factor);
    let dp = rila_derivative_proxy_f64(strat_kind, has_cap, cap_step_edge, buf_flr, index_level, term_start_level, tau, mvr_t, div_yield, vol);
    let d_t = (ia * (dp).0);
    let tc_t = if (tau <= 0.0_f64) { 0.0_f64 } else { ((kappa * ia) * (dp).1) };
    return (((f_t + d_t) - tc_t)).max(0.0_f64);
}

#[inline]
fn rila_sc_rate_f64(p: &RilaPolicyF64, year: u32) -> f64 {
    if (1..=8).contains(&year) {
        p.sc[(year - 1) as usize]
    } else {
        0.0
    }
}

/// Generated `f64` mirror of `rila_inner_loop.wgsl::main` for one `(policy, scenario)` pair.
pub fn project_rila_pair_ncf_f64_into(
    policy: &RilaPolicyF64,
    equity_returns: &[f64],
    mvr_path: Option<&[f64]>,
    mortality_table: &[f64],
    lapse_table: &[f64],
    out_ncf: &mut [f64],
) {
    let max_months = (policy.remaining_months as usize)
        .min(equity_returns.len())
        .min(out_ncf.len());
    let age0 = policy.attained_age_months;
    let mut cur_month = policy.policy_month.max(1);
    let term_months = policy.term_months;
    let mut term_elapsed = policy.term_elapsed_months;
    let transfer_period_months = policy.transfer_period_months;
    let flags = policy.flags;
    let mvr_slice: &[f64] = mvr_path.unwrap_or(&[]);
    let term_years_f = (f64::from(term_months) / 12.0_f64);
    let strat_kind = (flags & RILA_FLAG_STRATEGY_MASK);
    let has_cap = ((flags & RILA_FLAG_HAS_CAP) != 0_u32);
    let ag54_active = ((flags & RILA_FLAG_AG54_ACTIVE) != 0_u32);
    let rop_active = ((flags & RILA_FLAG_ROP_ACTIVE) != 0_u32);
    let floor_active = ((flags & RILA_FLAG_FLOOR_ACTIVE) != 0_u32);
    let mut has_term_start_mvr: bool = ((flags & RILA_FLAG_HAS_TERM_START_MVR) != 0_u32);
    let mut av: f64 = policy.account_value;
    let mut term_start_av: f64 = policy.term_start_av;
    let mut term_start_idx: f64 = policy.term_start_level;
    let mut cur_idx: f64 = policy.current_index_level;
    let mut init_beta: f64 = policy.initial_beta;
    let mut term_start_mvr: f64 = policy.term_start_mvr;
    let mut rop_base: f64 = policy.rop_base;
    let mut mgsv: f64 = policy.mgsv;
    let mut free_wd_base: f64 = policy.free_wd_base;
    let mut free_wd_rem: f64 = policy.free_wd_remaining;
    let mut inforce: f64 = 1.0_f64;

    for m in 0..max_months {
        let m_u32 = m as u32;
        let rate_idx = m_u32;
        let monthly_r = equity_returns[m];
        let mut mvr_t: f64 = policy.ag54_mvr_default;
        if (mvr_slice.len() as u32 > rate_idx) {
            let cand = mvr_slice[(rate_idx) as usize];
            if (cand > -1.0_f64) {
                mvr_t = cand;
            }
        }
        let age_idx = ((age0 + m_u32)).min(1439_u32);
        let mut q_m: f64 = 0.0_f64;
        if (mortality_table.len() as u32 > 0_u32) {
            q_m = mortality_table[((age_idx).min((mortality_table.len() as u32 - 1_u32))) as usize];
        }
        let mut w_m: f64 = 0.0_f64;
        if (lapse_table.len() as u32 > 0_u32) {
            let dur_idx = ((cur_month - 1_u32)).min((lapse_table.len() as u32 - 1_u32));
            w_m = lapse_table[(dur_idx) as usize];
        }
        if (((term_elapsed == 0_u32) && !(has_term_start_mvr)) && ag54_active) {
            term_start_mvr = mvr_t;
            has_term_start_mvr = true;
            if (((term_start_mvr - policy.ag54_mvr_default)).abs() > 0.0000001_f64) {
                init_beta = rila_derivative_proxy_beta_f64(strat_kind, has_cap, policy.cap_or_step_or_edge, policy.buffer_or_floor, term_start_idx, term_start_idx, term_years_f, term_start_mvr, policy.ag54_div_yield, policy.ag54_vol);
            }
        }
        // 1. Single premium consideration (month 1) and anniversary allowance reset.
        let year = (((cur_month - 1_u32) / 12_u32) + 1_u32);
        let anniversary = (((cur_month - 1_u32) % 12_u32) == 0_u32);
        let consideration = if (cur_month == 1_u32) { policy.single_premium } else { 0.0_f64 };
        if (consideration > 0.0_f64) {
            av = (av + consideration);
            term_start_av = (term_start_av + consideration);
        } else {
            if (((term_start_av <= 0.0_f64) && (av > 0.0_f64)) && (term_elapsed == 0_u32)) {
                term_start_av = av;
            }
        }
        if anniversary {
            free_wd_base = av;
            free_wd_rem = (policy.free_withdrawal_pct * free_wd_base);
        }
        if ((consideration > 0.0_f64) && rop_active) {
            rop_base = (rop_base + consideration);
        }
        if ((consideration > 0.0_f64) && floor_active) {
            mgsv = (mgsv + (0.875_f64 * consideration));
        }
        // 2. Monthly index evolution and term-end strategy crediting.
        cur_idx = ((cur_idx * (1.0_f64 + monthly_r))).max(0.0_f64);
        term_elapsed = (term_elapsed + 1_u32);
        let is_term_end = (term_elapsed >= term_months);
        if is_term_end {
            let r_term = if (term_start_idx > 0.0_f64) { ((cur_idx / term_start_idx) - 1.0_f64) } else { 0.0_f64 };
            let g_rate = rila_credit_rate_f64(strat_kind, has_cap, policy.cap_or_step_or_edge, policy.buffer_or_floor, r_term);
            av = ((term_start_av * (1.0_f64 + g_rate))).max(0.0_f64);
        }
        // 3. Settlement basis & elective withdrawal.
        let mut settlement_basis: f64 = av;
        if (!(is_term_end) && ag54_active) {
            settlement_basis = rila_ag54_interim_value_f64(strat_kind, has_cap, policy.cap_or_step_or_edge, policy.buffer_or_floor, term_start_av, init_beta, cur_idx, term_start_idx, term_elapsed, term_months, transfer_period_months, term_start_mvr, mvr_t, policy.ag54_div_yield, policy.ag54_vol, policy.ag54_kappa);
        }
        let sc_rate = rila_sc_rate_f64(policy, year);
        let wd_allowed = (is_term_end || ag54_active);
        let mut w_amt: f64 = 0.0_f64;
        let mut wd_charge: f64 = 0.0_f64;
        if ((wd_allowed && (policy.withdrawal_utilization > 0.0_f64)) && (settlement_basis > 0.0_f64)) {
            let req_wd = (policy.withdrawal_utilization * free_wd_rem);
            w_amt = ((req_wd).min(settlement_basis)).max(0.0_f64);
            let exc_wd = ((w_amt - free_wd_rem)).max(0.0_f64);
            wd_charge = (sc_rate * exc_wd);
            if (w_amt > 0.0_f64) {
                let wd_scale = ((1.0_f64 - (w_amt / settlement_basis))).max(0.0_f64);
                term_start_av = (term_start_av * wd_scale);
                rop_base = (rop_base * wd_scale);
                if (is_term_end || !(ag54_active)) {
                    av = ((av - w_amt)).max(0.0_f64);
                } else {
                    av = term_start_av;
                }
                free_wd_rem = ((free_wd_rem - w_amt)).max(0.0_f64);
            }
        }
        let settlement_after = ((settlement_basis - w_amt)).max(0.0_f64);
        let mut death_benefit: f64 = settlement_after;
        let sc_excess = ((settlement_after - free_wd_rem)).max(0.0_f64);
        let mut surrender_value: f64 = ((settlement_after - (sc_rate * sc_excess))).max(0.0_f64);
        if rop_active {
            death_benefit = (death_benefit).max(rop_base);
        }
        if floor_active {
            mgsv = (((mgsv - w_amt)).max(0.0_f64) * (1.0_f64 + policy.nonforfeiture_rate_monthly));
            death_benefit = (death_benefit).max(mgsv);
            surrender_value = (surrender_value).max(mgsv);
        }
        // 5. Term-end reset, exhaustion, decrements, and NCF emission.
        if is_term_end {
            term_start_av = av;
            term_start_idx = cur_idx;
            term_elapsed = 0_u32;
        }
        let exhausted = ((av <= 0.0_f64) && (rop_base <= 0.0_f64));
        let mut maturity_benefit: f64 = 0.0_f64;
        if ((exhausted && floor_active) && (mgsv > 0.0_f64)) {
            maturity_benefit = mgsv;
        }
        let deaths = (inforce * q_m);
        let after_death = (inforce - deaths);
        let lapses = (after_death * w_m);
        let eom = (after_death - lapses);
        let inflow = (inforce * (consideration + wd_charge));
        let outflow = (((inforce * w_amt) + (deaths * death_benefit)) + ((lapses * surrender_value) + (eom * maturity_benefit)));
        out_ncf[m] += ((inflow - outflow) * policy.weight);
        inforce = eom;
        cur_month = (cur_month + 1_u32);
        if (exhausted || (inforce <= INFORCE_FLOOR)) {
            break;
        }
        if (is_term_end && ag54_active) {
            term_start_mvr = mvr_t;
            has_term_start_mvr = true;
            init_beta = rila_derivative_proxy_beta_f64(strat_kind, has_cap, policy.cap_or_step_or_edge, policy.buffer_or_floor, term_start_idx, term_start_idx, term_years_f, term_start_mvr, policy.ag54_div_yield, policy.ag54_vol);
        }
    }
}
