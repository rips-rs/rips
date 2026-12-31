// AUTO-GENERATED from `actuarial-math/src/gpu/iul_kernel_ir.rs` — DO NOT EDIT BY HAND.
// Regenerate via:
//   cargo test -p actuarial-math --lib gpu::iul_kernel_ir::tests::regenerate_iul_kernel_files -- --ignored

#![allow(clippy::all, unused_parens, unused_mut, unused_assignments)]

use super::iul_kernel_ir::{
    IUL_FLAG_CHARGE_PRO_RATA, IUL_FLAG_CREDIT_BEFORE_COI, IUL_FLAG_DB_INCREASING,
    IUL_FLAG_ELIGIBLE_AVG_MONTHLY, IUL_FLAG_MATURES_AT_HORIZON, IUL_MAX_TERM_MONTHS, IulPolicyF64,
};

const INFORCE_FLOOR: f64 = crate::policy_month::conventions::INFORCE_FLOOR;

#[inline]
fn iul_sc_rate_f64(p: &IulPolicyF64, year: u32) -> f64 {
    if (1..=8).contains(&year) {
        p.sc[(year - 1) as usize]
    } else {
        0.0
    }
}

/// Generated `f64` mirror of `iul_inner_loop.wgsl::main` for one `(policy, scenario)` pair.
pub fn project_iul_pair_ncf_f64_into(
    policy: &IulPolicyF64,
    index_returns: &[f64],
    mortality_table: &[f64],
    lapse_table: &[f64],
    coi_table: &[f64],
    out_ncf: &mut [f64],
) {
    let pol_rem_months = policy.remaining_months;
    let max_months = (pol_rem_months as usize)
        .min(index_returns.len())
        .min(out_ncf.len()) as u32;
    let age0 = policy.attained_age_months;
    let mut cur_month = policy.policy_month.max(1);
    let prem_interval = policy.premium_interval_months.max(1);
    let t0 = policy.strat0_term_months.clamp(1, IUL_MAX_TERM_MONTHS);
    let t1 = policy.strat1_term_months.min(IUL_MAX_TERM_MONTHS);
    let buy_in_delay = policy.buy_in_delay_months;
    let flags = policy.flags;
    let db_increasing = ((flags & IUL_FLAG_DB_INCREASING) != 0_u32);
    let charge_pro_rata = ((flags & IUL_FLAG_CHARGE_PRO_RATA) != 0_u32);
    let eligible_avg_monthly = ((flags & IUL_FLAG_ELIGIBLE_AVG_MONTHLY) != 0_u32);
    let credit_before_coi = ((flags & IUL_FLAG_CREDIT_BEFORE_COI) != 0_u32);
    let matures_at_horizon = ((flags & IUL_FLAG_MATURES_AT_HORIZON) != 0_u32);
    let face_per_thousand = (policy.face_amount / 1000.0_f64);
    let mut holding_av: f64 = policy.holding_av;
    let mut pending_sweep: f64 = if (buy_in_delay > 0_u32) { policy.holding_av } else { 0.0_f64 };
    let mut inforce: f64 = 1.0_f64;
    let mut idx_cur: f64 = 1.0_f64;
    let mut idx_hist = [1.0_f64; 25];
    let mut s0_val = [0.0_f64; 24];
    let mut s0_dep = [0.0_f64; 24];
    let mut s0_avg = [0.0_f64; 24];
    let mut s1_val = [0.0_f64; 24];
    let mut s1_dep = [0.0_f64; 24];
    let mut s1_avg = [0.0_f64; 24];

    for m in 0..(max_months as usize) {
        let m_u32 = m as u32;
        let idx_r = index_returns[m];
        let age_idx = ((age0 + m_u32)).min(1439_u32);
        let mut q_m: f64 = 0.0_f64;
        if (mortality_table.len() as u32 > 0_u32) {
            q_m = mortality_table[((age_idx).min((mortality_table.len() as u32 - 1_u32))) as usize];
        }
        let mut coi_rate: f64 = q_m;
        if (coi_table.len() as u32 > 0_u32) {
            coi_rate = coi_table[((age_idx).min((coi_table.len() as u32 - 1_u32))) as usize];
        }
        let mut w_m: f64 = 0.0_f64;
        if (lapse_table.len() as u32 > 0_u32) {
            w_m = lapse_table[(((cur_month - 1_u32)).min((lapse_table.len() as u32 - 1_u32))) as usize];
        }
        // 1. BOP account value, surrender charge, and optional standard-cycle BOP lapse.
        let mut av_bop: f64 = holding_av;
        for k in 0..(t0) {
            av_bop = (av_bop + s0_val[(k) as usize]);
        }
        for k in 0..(t1) {
            av_bop = (av_bop + s1_val[(k) as usize]);
        }
        let year = (((cur_month - 1_u32) / 12_u32) + 1_u32);
        let sc_rate = iul_sc_rate_f64(policy, year);
        let sc_charge_bop = ((av_bop).max(0.0_f64) * sc_rate);
        let mut lapse_payout: f64 = 0.0_f64;
        let mut month_new_deposit: f64 = 0.0_f64;
        if !(credit_before_coi) {
            let csv_bop = ((av_bop - sc_charge_bop)).max(0.0_f64);
            lapse_payout = ((w_m * csv_bop) * inforce);
            inforce = (inforce * (1.0_f64 - w_m));
        }
        // 2. Modal premium into fixed holding bucket.
        let prem_due = if (((cur_month - 1_u32) % prem_interval) == 0_u32) { policy.premium_monthly } else { 0.0_f64 };
        let premium_inflow = (prem_due * inforce);
        holding_av = (holding_av + prem_due);
        month_new_deposit = (month_new_deposit + prem_due);
        let exp_charge = ((((av_bop).max(0.0_f64) * policy.expense_av_monthly) + policy.expense_per_policy_monthly) + ((policy.expense_per_unit_monthly * face_per_thousand) + (prem_due * policy.premium_load_pct)));
        {
            let ch_amt = exp_charge;
            if (ch_amt > 0.0_f64) {
                let mut seg_sum: f64 = 0.0_f64;
                for k in 0..(t0) {
                    seg_sum = (seg_sum + s0_val[(k) as usize]);
                }
                for k in 0..(t1) {
                    seg_sum = (seg_sum + s1_val[(k) as usize]);
                }
                let tot_av = (holding_av + seg_sum);
                if (tot_av <= ch_amt) {
                    holding_av = (tot_av - ch_amt);
                    for k in 0..(t0) {
                        s0_val[(k) as usize] = 0.0_f64;
                    }
                    for k in 0..(t1) {
                        s1_val[(k) as usize] = 0.0_f64;
                    }
                } else {
                    if charge_pro_rata {
                        let keep = ((tot_av - ch_amt) / (tot_av).max(0.000000000001_f64));
                        holding_av = (holding_av * keep);
                        for k in 0..(t0) {
                            s0_val[(k) as usize] = (s0_val[(k) as usize] * keep);
                        }
                        for k in 0..(t1) {
                            s1_val[(k) as usize] = (s1_val[(k) as usize] * keep);
                        }
                    } else {
                        if (holding_av >= ch_amt) {
                            holding_av = (holding_av - ch_amt);
                        } else {
                            let mut rem: f64 = (ch_amt - (holding_av).max(0.0_f64));
                            holding_av = (holding_av).min(0.0_f64);
                            if (seg_sum > 0.0_f64) {
                                for step in 0..(24_u32) {
                                    let back = (24_u32 - step);
                                    if (rem <= 0.0_f64) {
                                        break;
                                    }
                                    if (m_u32 >= back) {
                                        if (back <= t0) {
                                            let k0 = (((m_u32 + 1_u32) - back) % t0);
                                            let take0 = ((s0_val[(k0) as usize]).max(0.0_f64)).min(rem);
                                            s0_val[(k0) as usize] = (s0_val[(k0) as usize] - take0);
                                            rem = (rem - take0);
                                        }
                                        if (((rem > 0.0_f64) && (t1 > 0_u32)) && (back <= t1)) {
                                            let k1 = (((m_u32 + 1_u32) - back) % t1);
                                            let take1 = ((s1_val[(k1) as usize]).max(0.0_f64)).min(rem);
                                            s1_val[(k1) as usize] = (s1_val[(k1) as usize] - take1);
                                            rem = (rem - take1);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // 3a. Accumulation cycle: credit fixed holding before COI.
        if credit_before_coi {
            {
                let eff_hold_r = (policy.holding_rate_monthly).max(policy.guaranteed_rate_monthly);
                holding_av = (holding_av + ((holding_av * eff_hold_r)).max(0.0_f64));
            }
        }
        // 4. Death benefit (LevelA vs IncreasingB + corridor) & COI deduction.
        let mut av_pre_coi: f64 = holding_av;
        for k in 0..(t0) {
            av_pre_coi = (av_pre_coi + s0_val[(k) as usize]);
        }
        for k in 0..(t1) {
            av_pre_coi = (av_pre_coi + s1_val[(k) as usize]);
        }
        let av_pos = (av_pre_coi).max(0.0_f64);
        let death_benefit = if db_increasing { (policy.face_amount + av_pos) } else { ((av_pos * policy.corridor_factor)).max(policy.face_amount) };
        let disc_db = (death_benefit / ((1.0_f64 + policy.coi_discount_rate_monthly)).max(0.000001_f64));
        let naar = ((disc_db - av_pos)).max(0.0_f64);
        let coi_charge = (coi_rate * naar);
        {
            let ch_amt = coi_charge;
            if (ch_amt > 0.0_f64) {
                let mut seg_sum: f64 = 0.0_f64;
                for k in 0..(t0) {
                    seg_sum = (seg_sum + s0_val[(k) as usize]);
                }
                for k in 0..(t1) {
                    seg_sum = (seg_sum + s1_val[(k) as usize]);
                }
                let tot_av = (holding_av + seg_sum);
                if (tot_av <= ch_amt) {
                    holding_av = (tot_av - ch_amt);
                    for k in 0..(t0) {
                        s0_val[(k) as usize] = 0.0_f64;
                    }
                    for k in 0..(t1) {
                        s1_val[(k) as usize] = 0.0_f64;
                    }
                } else {
                    if charge_pro_rata {
                        let keep = ((tot_av - ch_amt) / (tot_av).max(0.000000000001_f64));
                        holding_av = (holding_av * keep);
                        for k in 0..(t0) {
                            s0_val[(k) as usize] = (s0_val[(k) as usize] * keep);
                        }
                        for k in 0..(t1) {
                            s1_val[(k) as usize] = (s1_val[(k) as usize] * keep);
                        }
                    } else {
                        if (holding_av >= ch_amt) {
                            holding_av = (holding_av - ch_amt);
                        } else {
                            let mut rem: f64 = (ch_amt - (holding_av).max(0.0_f64));
                            holding_av = (holding_av).min(0.0_f64);
                            if (seg_sum > 0.0_f64) {
                                for step in 0..(24_u32) {
                                    let back = (24_u32 - step);
                                    if (rem <= 0.0_f64) {
                                        break;
                                    }
                                    if (m_u32 >= back) {
                                        if (back <= t0) {
                                            let k0 = (((m_u32 + 1_u32) - back) % t0);
                                            let take0 = ((s0_val[(k0) as usize]).max(0.0_f64)).min(rem);
                                            s0_val[(k0) as usize] = (s0_val[(k0) as usize] - take0);
                                            rem = (rem - take0);
                                        }
                                        if (((rem > 0.0_f64) && (t1 > 0_u32)) && (back <= t1)) {
                                            let k1 = (((m_u32 + 1_u32) - back) % t1);
                                            let take1 = ((s1_val[(k1) as usize]).max(0.0_f64)).min(rem);
                                            s1_val[(k1) as usize] = (s1_val[(k1) as usize] - take1);
                                            rem = (rem - take1);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // 5. Standard IUL cycle: credit fixed holding after COI.
        if !(credit_before_coi) {
            {
                let eff_hold_r = (policy.holding_rate_monthly).max(policy.guaranteed_rate_monthly);
                holding_av = (holding_av + ((holding_av * eff_hold_r)).max(0.0_f64));
            }
        }
        // 6. EOP mortality, optional EOP lapse (accumulation cycle), segment maturity/sweep, maturity endowment, and NCF.
        let mut av_pre_eop_mat: f64 = holding_av;
        for k in 0..(t0) {
            av_pre_eop_mat = (av_pre_eop_mat + s0_val[(k) as usize]);
        }
        for k in 0..(t1) {
            av_pre_eop_mat = (av_pre_eop_mat + s1_val[(k) as usize]);
        }
        let death_claims = ((q_m * death_benefit) * inforce);
        inforce = (inforce * (1.0_f64 - q_m));
        if credit_before_coi {
            let csv_eop_l = ((av_pre_eop_mat - sc_charge_bop)).max(0.0_f64);
            lapse_payout = ((w_m * csv_eop_l) * inforce);
            inforce = (inforce * (1.0_f64 - w_m));
        }
        if eligible_avg_monthly {
            for k in 0..(t0) {
                if (s0_dep[(k) as usize] > 0.0_f64) {
                    s0_avg[(k) as usize] = (s0_avg[(k) as usize] + s0_val[(k) as usize]);
                }
            }
            for k in 0..(t1) {
                if (s1_dep[(k) as usize] > 0.0_f64) {
                    s1_avg[(k) as usize] = (s1_avg[(k) as usize] + s1_val[(k) as usize]);
                }
            }
        }
        {
            // Advance cumulative equity index level & record ring buffer.
            idx_cur = ((idx_cur * (1.0_f64 + idx_r))).max(0.0_f64);
            let hist_pos = ((m_u32 + 1_u32) % 25_u32);
            idx_hist[(hist_pos) as usize] = idx_cur;
            // 1. Mature strategy 0 & 1 cohorts landing on this month.
            let mut matured_tot: f64 = 0.0_f64;
            let slot0 = ((m_u32 + 1_u32) % t0);
            if (((m_u32 + 1_u32) >= t0) && (s0_dep[(slot0) as usize] > 0.0_f64)) {
                let open_pos0 = ((((m_u32 + 1_u32) + 25_u32) - t0) % 25_u32);
                let open_idx0 = idx_hist[(open_pos0) as usize];
                let ret0 = if (open_idx0 > 0.0_f64) { ((idx_cur / open_idx0) - 1.0_f64) } else { 0.0_f64 };
                let elig0 = if (eligible_avg_monthly && (s0_avg[(slot0) as usize] > 0.0_f64)) { (s0_avg[(slot0) as usize] / (t0) as f64) } else { s0_dep[(slot0) as usize] };
                let rate0 = ((policy.strat0_par * ret0)).clamp(policy.strat0_floor, policy.strat0_cap);
                let mat0 = ((s0_val[(slot0) as usize] + (elig0 * rate0))).max(0.0_f64);
                matured_tot = (matured_tot + mat0);
                s0_val[(slot0) as usize] = 0.0_f64;
                s0_dep[(slot0) as usize] = 0.0_f64;
                s0_avg[(slot0) as usize] = 0.0_f64;
            }
            if (t1 > 0_u32) {
                let slot1 = ((m_u32 + 1_u32) % t1);
                if (((m_u32 + 1_u32) >= t1) && (s1_dep[(slot1) as usize] > 0.0_f64)) {
                    let open_pos1 = ((((m_u32 + 1_u32) + 25_u32) - t1) % 25_u32);
                    let open_idx1 = idx_hist[(open_pos1) as usize];
                    let ret1 = if (open_idx1 > 0.0_f64) { ((idx_cur / open_idx1) - 1.0_f64) } else { 0.0_f64 };
                    let elig1 = if (eligible_avg_monthly && (s1_avg[(slot1) as usize] > 0.0_f64)) { (s1_avg[(slot1) as usize] / (t1) as f64) } else { s1_dep[(slot1) as usize] };
                    let rate1 = ((policy.strat1_par * ret1)).clamp(policy.strat1_floor, policy.strat1_cap);
                    let mat1 = ((s1_val[(slot1) as usize] + (elig1 * rate1))).max(0.0_f64);
                    matured_tot = (matured_tot + mat1);
                    s1_val[(slot1) as usize] = 0.0_f64;
                    s1_dep[(slot1) as usize] = 0.0_f64;
                    s1_avg[(slot1) as usize] = 0.0_f64;
                }
            }
            holding_av = (holding_av + matured_tot);
            month_new_deposit = (month_new_deposit + matured_tot);
            // 3. Sweep eligible holding funds into new index segments.
            let mut sweep_amt: f64 = 0.0_f64;
            if (buy_in_delay == 0_u32) {
                sweep_amt = (holding_av).max(0.0_f64);
            } else {
                sweep_amt = ((pending_sweep).max(0.0_f64)).min((holding_av).max(0.0_f64));
                pending_sweep = month_new_deposit;
            }
            if (sweep_amt > 0.0_f64) {
                holding_av = (holding_av - sweep_amt);
                let dep0 = (sweep_amt * policy.strat0_alloc);
                if (dep0 > 0.0_f64) {
                    s0_val[(slot0) as usize] = dep0;
                    s0_dep[(slot0) as usize] = dep0;
                    s0_avg[(slot0) as usize] = 0.0_f64;
                }
                if (t1 > 0_u32) {
                    let slot1_w = ((m_u32 + 1_u32) % t1);
                    let dep1 = (sweep_amt * policy.strat1_alloc);
                    if (dep1 > 0.0_f64) {
                        s1_val[(slot1_w) as usize] = dep1;
                        s1_dep[(slot1_w) as usize] = dep1;
                        s1_avg[(slot1_w) as usize] = 0.0_f64;
                    }
                }
            }
        }
        let mut av_eop: f64 = holding_av;
        for k in 0..(t0) {
            av_eop = (av_eop + s0_val[(k) as usize]);
        }
        for k in 0..(t1) {
            av_eop = (av_eop + s1_val[(k) as usize]);
        }
        let mut benefits: f64 = (death_claims + lapse_payout);
        let terminated = ((av_eop <= 0.0_f64) || (inforce <= INFORCE_FLOOR));
        if (((!(terminated) && matures_at_horizon) && ((m_u32 + 1_u32) == max_months)) && (max_months == pol_rem_months)) {
            benefits = (benefits + ((av_eop).max(0.0_f64) * inforce));
        }
        out_ncf[m] += ((premium_inflow - benefits) * policy.weight);
        cur_month = (cur_month + 1_u32);
        if terminated {
            break;
        }
    }
}
