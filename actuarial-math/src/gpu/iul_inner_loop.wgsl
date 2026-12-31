// AUTO-GENERATED from `actuarial-math/src/gpu/iul_kernel_ir.rs` — DO NOT EDIT BY HAND.
// Regenerate via:
//   cargo test -p actuarial-math --lib gpu::iul_kernel_ir::tests::regenerate_iul_kernel_files -- --ignored
//
// Indexed Universal Life (`KernelId::Iul`, #446 D6) compute shader:
// zero-atomic 256-wide `var<workgroup>` shared-memory tree reduction + VRAM-only Neumaier compensation.

const INFORCE_FLOOR: f32 = 1e-12;
const IUL_MAX_TERM_MONTHS: u32 = 24u;
const IUL_FLAG_DB_INCREASING: u32 = 1u;
const IUL_FLAG_CHARGE_PRO_RATA: u32 = 2u;
const IUL_FLAG_ELIGIBLE_AVG_MONTHLY: u32 = 4u;
const IUL_FLAG_CREDIT_BEFORE_COI: u32 = 8u;
const IUL_FLAG_MATURES_AT_HORIZON: u32 = 16u;

struct IulPolicy {
    holding_av: f32,
    face_amount: f32,
    premium_monthly: f32,
    weight: f32,
    holding_rate_monthly: f32,
    guaranteed_rate_monthly: f32,
    expense_av_monthly: f32,
    expense_per_policy_monthly: f32,
    expense_per_unit_monthly: f32,
    premium_load_pct: f32,
    corridor_factor: f32,
    coi_discount_rate_monthly: f32,
    strat0_cap: f32,
    strat0_par: f32,
    strat0_floor: f32,
    strat0_alloc: f32,
    strat1_cap: f32,
    strat1_par: f32,
    strat1_floor: f32,
    strat1_alloc: f32,
    sc0: vec4<f32>,
    sc1: vec4<f32>,
    u0: vec4<u32>,
    u1: vec4<u32>,
}

struct IulParams {
    num_policies: u32,
    num_scenarios: u32,
    max_months: u32,
    num_tiles: u32,
    policy_offset: u32,
    lapse_len: u32,
    coi_len: u32,
    mort_len: u32,
}

@group(0) @binding(0) var<storage, read> policies: array<IulPolicy>;
@group(0) @binding(1) var<storage, read> scenario_index_returns: array<f32>;
@group(0) @binding(2) var<storage, read> mortality_table: array<f32>;
@group(0) @binding(3) var<storage, read> lapse_table: array<f32>;
@group(0) @binding(4) var<storage, read> coi_table: array<f32>;
@group(0) @binding(5) var<storage, read_write> agg_ncf: array<f32>;
@group(0) @binding(6) var<storage, read_write> agg_comp: array<f32>;
@group(0) @binding(7) var<uniform> params: IulParams;

var<workgroup> shared_ncf: array<f32, 256>;

fn iul_sc_rate(p: IulPolicy, year: u32) -> f32 {
    if (year == 1u) { return p.sc0.x; }
    if (year == 2u) { return p.sc0.y; }
    if (year == 3u) { return p.sc0.z; }
    if (year == 4u) { return p.sc0.w; }
    if (year == 5u) { return p.sc1.x; }
    if (year == 6u) { return p.sc1.y; }
    if (year == 7u) { return p.sc1.z; }
    if (year == 8u) { return p.sc1.w; }
    return 0.0;
}


@compute @workgroup_size(256, 1, 1)
fn main(
    @builtin(local_invocation_id) lid: vec3<u32>,
    @builtin(workgroup_id) wg_id: vec3<u32>,
) {
    let li = lid.x;
    let tile_idx = wg_id.x;
    let scenario_idx = wg_id.y;

    if (scenario_idx >= params.num_scenarios || tile_idx >= params.num_tiles) {
        return;
    }

    let stride_policies = params.num_tiles * 256u;

    for (var base: u32 = tile_idx * 256u; base < params.num_policies; base = base + stride_policies) {
        let policy_idx = base + li;
        var pol_active: bool = (policy_idx < params.num_policies);
        let safe_idx = min(policy_idx, params.num_policies - 1u);
        let policy = policies[params.policy_offset + safe_idx];

        let age0 = policy.u0.x;
        let pol_rem_months = policy.u0.y;
        let max_months = min(pol_rem_months, params.max_months);
        var cur_month: u32 = max(policy.u0.z, 1u);
        let prem_interval = max(policy.u0.w, 1u);
        let t0 = clamp(policy.u1.x, 1u, IUL_MAX_TERM_MONTHS);
        let t1 = min(policy.u1.y, IUL_MAX_TERM_MONTHS);
        let buy_in_delay = policy.u1.z;
        let flags = policy.u1.w;
        let db_increasing = ((flags & IUL_FLAG_DB_INCREASING) != 0u);
        let charge_pro_rata = ((flags & IUL_FLAG_CHARGE_PRO_RATA) != 0u);
        let eligible_avg_monthly = ((flags & IUL_FLAG_ELIGIBLE_AVG_MONTHLY) != 0u);
        let credit_before_coi = ((flags & IUL_FLAG_CREDIT_BEFORE_COI) != 0u);
        let matures_at_horizon = ((flags & IUL_FLAG_MATURES_AT_HORIZON) != 0u);
        let face_per_thousand = (policy.face_amount / 1000.0);
        var holding_av: f32 = policy.holding_av;
        var pending_sweep: f32 = select(0.0, policy.holding_av, (buy_in_delay > 0u));
        var inforce: f32 = 1.0;
        var idx_cur: f32 = 1.0;
        var idx_hist: array<f32, 25>;
        for (var h: u32 = 0u; h < 25u; h = h + 1u) {
            idx_hist[h] = 1.0;
        }
        var s0_val: array<f32, 24>;
        var s0_dep: array<f32, 24>;
        var s0_avg: array<f32, 24>;
        var s1_val: array<f32, 24>;
        var s1_dep: array<f32, 24>;
        var s1_avg: array<f32, 24>;
        for (var k: u32 = 0u; k < 24u; k = k + 1u) {
            s0_val[k] = 0.0;
            s0_dep[k] = 0.0;
            s0_avg[k] = 0.0;
            s1_val[k] = 0.0;
            s1_dep[k] = 0.0;
            s1_avg[k] = 0.0;
        }

        for (var m: u32 = 0u; m < params.max_months; m = m + 1u) {
            var month_ncf: f32 = 0.0;
            if (pol_active && m < max_months) {
                loop {
                    let m_u32 = m;
                    let idx_r = scenario_index_returns[m * params.num_scenarios + scenario_idx];
                    let age_idx = min((age0 + m_u32), 1439u);
                    var q_m: f32 = 0.0;
                    if ((params.mort_len > 0u)) {
                        q_m = mortality_table[min(age_idx, (params.mort_len - 1u))];
                    }
                    var coi_rate: f32 = q_m;
                    if ((params.coi_len > 0u)) {
                        coi_rate = coi_table[min(age_idx, (params.coi_len - 1u))];
                    }
                    var w_m: f32 = 0.0;
                    if ((params.lapse_len > 0u)) {
                        w_m = lapse_table[min((cur_month - 1u), (params.lapse_len - 1u))];
                    }
                    // 1. BOP account value, surrender charge, and optional standard-cycle BOP lapse.
                    var av_bop: f32 = holding_av;
                    for (var k: u32 = 0u; k < t0; k = k + 1u) {
                        av_bop = (av_bop + s0_val[k]);
                    }
                    for (var k: u32 = 0u; k < t1; k = k + 1u) {
                        av_bop = (av_bop + s1_val[k]);
                    }
                    let year = (((cur_month - 1u) / 12u) + 1u);
                    let sc_rate = iul_sc_rate(policy, year);
                    let sc_charge_bop = (max(av_bop, 0.0) * sc_rate);
                    var lapse_payout: f32 = 0.0;
                    var month_new_deposit: f32 = 0.0;
                    if (!(credit_before_coi)) {
                        let csv_bop = max((av_bop - sc_charge_bop), 0.0);
                        lapse_payout = ((w_m * csv_bop) * inforce);
                        inforce = (inforce * (1.0 - w_m));
                    }
                    // 2. Modal premium into fixed holding bucket.
                    let prem_due = select(0.0, policy.premium_monthly, (((cur_month - 1u) % prem_interval) == 0u));
                    let premium_inflow = (prem_due * inforce);
                    holding_av = (holding_av + prem_due);
                    month_new_deposit = (month_new_deposit + prem_due);
                    let exp_charge = (((max(av_bop, 0.0) * policy.expense_av_monthly) + policy.expense_per_policy_monthly) + ((policy.expense_per_unit_monthly * face_per_thousand) + (prem_due * policy.premium_load_pct)));
                    {
                        let ch_amt = exp_charge;
                        if ((ch_amt > 0.0)) {
                            var seg_sum: f32 = 0.0;
                            for (var k: u32 = 0u; k < t0; k = k + 1u) {
                                seg_sum = (seg_sum + s0_val[k]);
                            }
                            for (var k: u32 = 0u; k < t1; k = k + 1u) {
                                seg_sum = (seg_sum + s1_val[k]);
                            }
                            let tot_av = (holding_av + seg_sum);
                            if ((tot_av <= ch_amt)) {
                                holding_av = (tot_av - ch_amt);
                                for (var k: u32 = 0u; k < t0; k = k + 1u) {
                                    s0_val[k] = 0.0;
                                }
                                for (var k: u32 = 0u; k < t1; k = k + 1u) {
                                    s1_val[k] = 0.0;
                                }
                            } else {
                                if (charge_pro_rata) {
                                    let keep = ((tot_av - ch_amt) / max(tot_av, 0.000000000001));
                                    holding_av = (holding_av * keep);
                                    for (var k: u32 = 0u; k < t0; k = k + 1u) {
                                        s0_val[k] = (s0_val[k] * keep);
                                    }
                                    for (var k: u32 = 0u; k < t1; k = k + 1u) {
                                        s1_val[k] = (s1_val[k] * keep);
                                    }
                                } else {
                                    if ((holding_av >= ch_amt)) {
                                        holding_av = (holding_av - ch_amt);
                                    } else {
                                        var rem: f32 = (ch_amt - max(holding_av, 0.0));
                                        holding_av = min(holding_av, 0.0);
                                        if ((seg_sum > 0.0)) {
                                            for (var step: u32 = 0u; step < 24u; step = step + 1u) {
                                                let back = (24u - step);
                                                if ((rem <= 0.0)) {
                                                    break;
                                                }
                                                if ((m_u32 >= back)) {
                                                    if ((back <= t0)) {
                                                        let k0 = (((m_u32 + 1u) - back) % t0);
                                                        let take0 = min(max(s0_val[k0], 0.0), rem);
                                                        s0_val[k0] = (s0_val[k0] - take0);
                                                        rem = (rem - take0);
                                                    }
                                                    if ((((rem > 0.0) && (t1 > 0u)) && (back <= t1))) {
                                                        let k1 = (((m_u32 + 1u) - back) % t1);
                                                        let take1 = min(max(s1_val[k1], 0.0), rem);
                                                        s1_val[k1] = (s1_val[k1] - take1);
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
                    if (credit_before_coi) {
                        {
                            let eff_hold_r = max(policy.holding_rate_monthly, policy.guaranteed_rate_monthly);
                            holding_av = (holding_av + max((holding_av * eff_hold_r), 0.0));
                        }
                    }
                    // 4. Death benefit (LevelA vs IncreasingB + corridor) & COI deduction.
                    var av_pre_coi: f32 = holding_av;
                    for (var k: u32 = 0u; k < t0; k = k + 1u) {
                        av_pre_coi = (av_pre_coi + s0_val[k]);
                    }
                    for (var k: u32 = 0u; k < t1; k = k + 1u) {
                        av_pre_coi = (av_pre_coi + s1_val[k]);
                    }
                    let av_pos = max(av_pre_coi, 0.0);
                    let death_benefit = select(max((av_pos * policy.corridor_factor), policy.face_amount), (policy.face_amount + av_pos), db_increasing);
                    let disc_db = (death_benefit / max((1.0 + policy.coi_discount_rate_monthly), 0.000001));
                    let naar = max((disc_db - av_pos), 0.0);
                    let coi_charge = (coi_rate * naar);
                    {
                        let ch_amt = coi_charge;
                        if ((ch_amt > 0.0)) {
                            var seg_sum: f32 = 0.0;
                            for (var k: u32 = 0u; k < t0; k = k + 1u) {
                                seg_sum = (seg_sum + s0_val[k]);
                            }
                            for (var k: u32 = 0u; k < t1; k = k + 1u) {
                                seg_sum = (seg_sum + s1_val[k]);
                            }
                            let tot_av = (holding_av + seg_sum);
                            if ((tot_av <= ch_amt)) {
                                holding_av = (tot_av - ch_amt);
                                for (var k: u32 = 0u; k < t0; k = k + 1u) {
                                    s0_val[k] = 0.0;
                                }
                                for (var k: u32 = 0u; k < t1; k = k + 1u) {
                                    s1_val[k] = 0.0;
                                }
                            } else {
                                if (charge_pro_rata) {
                                    let keep = ((tot_av - ch_amt) / max(tot_av, 0.000000000001));
                                    holding_av = (holding_av * keep);
                                    for (var k: u32 = 0u; k < t0; k = k + 1u) {
                                        s0_val[k] = (s0_val[k] * keep);
                                    }
                                    for (var k: u32 = 0u; k < t1; k = k + 1u) {
                                        s1_val[k] = (s1_val[k] * keep);
                                    }
                                } else {
                                    if ((holding_av >= ch_amt)) {
                                        holding_av = (holding_av - ch_amt);
                                    } else {
                                        var rem: f32 = (ch_amt - max(holding_av, 0.0));
                                        holding_av = min(holding_av, 0.0);
                                        if ((seg_sum > 0.0)) {
                                            for (var step: u32 = 0u; step < 24u; step = step + 1u) {
                                                let back = (24u - step);
                                                if ((rem <= 0.0)) {
                                                    break;
                                                }
                                                if ((m_u32 >= back)) {
                                                    if ((back <= t0)) {
                                                        let k0 = (((m_u32 + 1u) - back) % t0);
                                                        let take0 = min(max(s0_val[k0], 0.0), rem);
                                                        s0_val[k0] = (s0_val[k0] - take0);
                                                        rem = (rem - take0);
                                                    }
                                                    if ((((rem > 0.0) && (t1 > 0u)) && (back <= t1))) {
                                                        let k1 = (((m_u32 + 1u) - back) % t1);
                                                        let take1 = min(max(s1_val[k1], 0.0), rem);
                                                        s1_val[k1] = (s1_val[k1] - take1);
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
                    if (!(credit_before_coi)) {
                        {
                            let eff_hold_r = max(policy.holding_rate_monthly, policy.guaranteed_rate_monthly);
                            holding_av = (holding_av + max((holding_av * eff_hold_r), 0.0));
                        }
                    }
                    // 6. EOP mortality, optional EOP lapse (accumulation cycle), segment maturity/sweep, maturity endowment, and NCF.
                    var av_pre_eop_mat: f32 = holding_av;
                    for (var k: u32 = 0u; k < t0; k = k + 1u) {
                        av_pre_eop_mat = (av_pre_eop_mat + s0_val[k]);
                    }
                    for (var k: u32 = 0u; k < t1; k = k + 1u) {
                        av_pre_eop_mat = (av_pre_eop_mat + s1_val[k]);
                    }
                    let death_claims = ((q_m * death_benefit) * inforce);
                    inforce = (inforce * (1.0 - q_m));
                    if (credit_before_coi) {
                        let csv_eop_l = max((av_pre_eop_mat - sc_charge_bop), 0.0);
                        lapse_payout = ((w_m * csv_eop_l) * inforce);
                        inforce = (inforce * (1.0 - w_m));
                    }
                    if (eligible_avg_monthly) {
                        for (var k: u32 = 0u; k < t0; k = k + 1u) {
                            if ((s0_dep[k] > 0.0)) {
                                s0_avg[k] = (s0_avg[k] + s0_val[k]);
                            }
                        }
                        for (var k: u32 = 0u; k < t1; k = k + 1u) {
                            if ((s1_dep[k] > 0.0)) {
                                s1_avg[k] = (s1_avg[k] + s1_val[k]);
                            }
                        }
                    }
                    {
                        // Advance cumulative equity index level & record ring buffer.
                        idx_cur = max((idx_cur * (1.0 + idx_r)), 0.0);
                        let hist_pos = ((m_u32 + 1u) % 25u);
                        idx_hist[hist_pos] = idx_cur;
                        // 1. Mature strategy 0 & 1 cohorts landing on this month.
                        var matured_tot: f32 = 0.0;
                        let slot0 = ((m_u32 + 1u) % t0);
                        if ((((m_u32 + 1u) >= t0) && (s0_dep[slot0] > 0.0))) {
                            let open_pos0 = ((((m_u32 + 1u) + 25u) - t0) % 25u);
                            let open_idx0 = idx_hist[open_pos0];
                            let ret0 = select(0.0, ((idx_cur / open_idx0) - 1.0), (open_idx0 > 0.0));
                            let elig0 = select(s0_dep[slot0], (s0_avg[slot0] / f32(t0)), (eligible_avg_monthly && (s0_avg[slot0] > 0.0)));
                            let rate0 = clamp((policy.strat0_par * ret0), policy.strat0_floor, policy.strat0_cap);
                            let mat0 = max((s0_val[slot0] + (elig0 * rate0)), 0.0);
                            matured_tot = (matured_tot + mat0);
                            s0_val[slot0] = 0.0;
                            s0_dep[slot0] = 0.0;
                            s0_avg[slot0] = 0.0;
                        }
                        if ((t1 > 0u)) {
                            let slot1 = ((m_u32 + 1u) % t1);
                            if ((((m_u32 + 1u) >= t1) && (s1_dep[slot1] > 0.0))) {
                                let open_pos1 = ((((m_u32 + 1u) + 25u) - t1) % 25u);
                                let open_idx1 = idx_hist[open_pos1];
                                let ret1 = select(0.0, ((idx_cur / open_idx1) - 1.0), (open_idx1 > 0.0));
                                let elig1 = select(s1_dep[slot1], (s1_avg[slot1] / f32(t1)), (eligible_avg_monthly && (s1_avg[slot1] > 0.0)));
                                let rate1 = clamp((policy.strat1_par * ret1), policy.strat1_floor, policy.strat1_cap);
                                let mat1 = max((s1_val[slot1] + (elig1 * rate1)), 0.0);
                                matured_tot = (matured_tot + mat1);
                                s1_val[slot1] = 0.0;
                                s1_dep[slot1] = 0.0;
                                s1_avg[slot1] = 0.0;
                            }
                        }
                        holding_av = (holding_av + matured_tot);
                        month_new_deposit = (month_new_deposit + matured_tot);
                        // 3. Sweep eligible holding funds into new index segments.
                        var sweep_amt: f32 = 0.0;
                        if ((buy_in_delay == 0u)) {
                            sweep_amt = max(holding_av, 0.0);
                        } else {
                            sweep_amt = min(max(pending_sweep, 0.0), max(holding_av, 0.0));
                            pending_sweep = month_new_deposit;
                        }
                        if ((sweep_amt > 0.0)) {
                            holding_av = (holding_av - sweep_amt);
                            let dep0 = (sweep_amt * policy.strat0_alloc);
                            if ((dep0 > 0.0)) {
                                s0_val[slot0] = dep0;
                                s0_dep[slot0] = dep0;
                                s0_avg[slot0] = 0.0;
                            }
                            if ((t1 > 0u)) {
                                let slot1_w = ((m_u32 + 1u) % t1);
                                let dep1 = (sweep_amt * policy.strat1_alloc);
                                if ((dep1 > 0.0)) {
                                    s1_val[slot1_w] = dep1;
                                    s1_dep[slot1_w] = dep1;
                                    s1_avg[slot1_w] = 0.0;
                                }
                            }
                        }
                    }
                    var av_eop: f32 = holding_av;
                    for (var k: u32 = 0u; k < t0; k = k + 1u) {
                        av_eop = (av_eop + s0_val[k]);
                    }
                    for (var k: u32 = 0u; k < t1; k = k + 1u) {
                        av_eop = (av_eop + s1_val[k]);
                    }
                    var benefits: f32 = (death_claims + lapse_payout);
                    let terminated = ((av_eop <= 0.0) || (inforce <= INFORCE_FLOOR));
                    if ((((!(terminated) && matures_at_horizon) && ((m_u32 + 1u) == max_months)) && (max_months == pol_rem_months))) {
                        benefits = (benefits + (max(av_eop, 0.0) * inforce));
                    }
                    month_ncf = ((premium_inflow - benefits) * policy.weight);
                    cur_month = (cur_month + 1u);
                    if (terminated) {
                        pol_active = false;
                        break;
                    }
                    break;
                }
            }
            shared_ncf[li] = month_ncf;
            workgroupBarrier();
            if (li < 128u) { shared_ncf[li] = shared_ncf[li] + shared_ncf[li + 128u]; }
            workgroupBarrier();
            if (li < 64u) { shared_ncf[li] = shared_ncf[li] + shared_ncf[li + 64u]; }
            workgroupBarrier();
            if (li < 32u) { shared_ncf[li] = shared_ncf[li] + shared_ncf[li + 32u]; }
            workgroupBarrier();
            if (li < 16u) { shared_ncf[li] = shared_ncf[li] + shared_ncf[li + 16u]; }
            workgroupBarrier();
            if (li < 8u) { shared_ncf[li] = shared_ncf[li] + shared_ncf[li + 8u]; }
            workgroupBarrier();
            if (li < 4u) { shared_ncf[li] = shared_ncf[li] + shared_ncf[li + 4u]; }
            workgroupBarrier();
            if (li < 2u) { shared_ncf[li] = shared_ncf[li] + shared_ncf[li + 2u]; }
            workgroupBarrier();
            if (li == 0u) {
                let wg_sum = shared_ncf[0u] + shared_ncf[1u];
                if (wg_sum != 0.0) {
                    let cell = (m * params.num_tiles + tile_idx) * params.num_scenarios + scenario_idx;
                    let prev = agg_ncf[cell];
                    let t = prev + wg_sum;
                    var c = agg_comp[cell];
                    if (abs(prev) >= abs(wg_sum)) {
                        c = c + ((prev - t) + wg_sum);
                    } else {
                        c = c + ((wg_sum - t) + prev);
                    }
                    agg_ncf[cell] = t;
                    agg_comp[cell] = c;
                }
            }
            workgroupBarrier();
        }
    }

    for (var m: u32 = li; m < params.max_months; m = m + 256u) {
        let cell = (m * params.num_tiles + tile_idx) * params.num_scenarios + scenario_idx;
        agg_ncf[cell] = agg_ncf[cell] + agg_comp[cell];
    }
}
