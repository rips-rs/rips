// AUTO-GENERATED from `actuarial-math/src/gpu/rila_kernel_ir.rs` — DO NOT EDIT BY HAND.
// Regenerate via:
//   cargo test -p actuarial-math --lib gpu::rila_kernel_ir::tests::regenerate_rila_kernel_files -- --ignored
//
// RILA / NAIC ILVA stochastic reserve compute shader (`KernelId::Rila`, #446 D6):
// zero-atomic 256-wide `var<workgroup>` shared-memory tree reduction + VRAM-only Neumaier compensation.

const INFORCE_FLOOR: f32 = 1e-12;
const RILA_FLAG_STRATEGY_MASK: u32 = 3u;
const RILA_FLAG_HAS_CAP: u32 = 4u;
const RILA_FLAG_AG54_ACTIVE: u32 = 8u;
const RILA_FLAG_ROP_ACTIVE: u32 = 16u;
const RILA_FLAG_FLOOR_ACTIVE: u32 = 32u;
const RILA_FLAG_HAS_TERM_START_MVR: u32 = 64u;

struct RilaPolicy {
    account_value: f32,
    term_start_av: f32,
    term_start_level: f32,
    current_index_level: f32,
    initial_beta: f32,
    term_start_mvr: f32,
    rop_base: f32,
    mgsv: f32,
    nonforfeiture_rate_monthly: f32,
    free_wd_base: f32,
    free_wd_remaining: f32,
    free_withdrawal_pct: f32,
    withdrawal_utilization: f32,
    single_premium: f32,
    weight: f32,
    cap_or_step_or_edge: f32,
    buffer_or_floor: f32,
    ag54_vol: f32,
    ag54_div_yield: f32,
    ag54_mvr_default: f32,
    ag54_kappa: f32,
    _pad0: f32,
    _pad1: f32,
    _pad2: f32,
    sc0: vec4<f32>,
    sc1: vec4<f32>,
    u0: vec4<u32>,
    u1: vec4<u32>,
}

struct RilaParams {
    num_policies: u32,
    num_scenarios: u32,
    max_months: u32,
    num_tiles: u32,
    policy_offset: u32,
    lapse_len: u32,
    mvr_len: u32,
    mort_len: u32,
}

@group(0) @binding(0) var<storage, read> policies: array<RilaPolicy>;
@group(0) @binding(1) var<storage, read> scenario_equity_returns: array<f32>;
@group(0) @binding(2) var<storage, read> scenario_mvr: array<f32>;
@group(0) @binding(3) var<storage, read> mortality_table: array<f32>;
@group(0) @binding(4) var<storage, read> lapse_table: array<f32>;
@group(0) @binding(5) var<storage, read_write> agg_ncf: array<f32>;
@group(0) @binding(6) var<storage, read_write> agg_comp: array<f32>;
@group(0) @binding(7) var<uniform> params: RilaParams;

var<workgroup> shared_ncf: array<f32, 256>;

fn rila_erf(x_in: f32) -> f32 {
    let sign = select(1.0, -1.0, (x_in < 0.0));
    let x = abs(x_in);
    let t = (1.0 / (1.0 + (0.3275911 * x)));
    let y = (1.0 - ((((((((((1.061405429 * t) - 1.453152027) * t) + 1.421413741) * t) - 0.284496736) * t) + 0.254829592) * t) * exp(((-(x)) * x))));
    return (sign * y);
}

fn rila_norm_cdf(x: f32) -> f32 {
    return (0.5 * (1.0 + rila_erf((x * 0.7071067811865476))));
}

fn rila_bs_call(s: f32, k: f32, tau: f32, r: f32, q: f32, sigma: f32) -> f32 {
    if ((k <= 0.0)) {
        return max((s * exp(((-(q)) * max(tau, 0.0)))), 0.0);
    }
    if ((((tau <= 0.0) || (sigma <= 0.0)) || (s <= 0.0))) {
        let t = max(tau, 0.0);
        return max(((s * exp(((-(q)) * t))) - (k * exp(((-(r)) * t)))), 0.0);
    }
    let sqrt_t = sqrt(tau);
    let d1 = ((log((s / k)) + (((r - q) + (0.5 * (sigma * sigma))) * tau)) / (sigma * sqrt_t));
    let d2 = (d1 - (sigma * sqrt_t));
    return max((((s * exp(((-(q)) * tau))) * rila_norm_cdf(d1)) - ((k * exp(((-(r)) * tau))) * rila_norm_cdf(d2))), 0.0);
}

fn rila_bs_put(s: f32, k: f32, tau: f32, r: f32, q: f32, sigma: f32) -> f32 {
    if ((k <= 0.0)) {
        return 0.0;
    }
    if ((((tau <= 0.0) || (sigma <= 0.0)) || (s <= 0.0))) {
        let t = max(tau, 0.0);
        return max(((k * exp(((-(r)) * t))) - (s * exp(((-(q)) * t)))), 0.0);
    }
    let sqrt_t = sqrt(tau);
    let d1 = ((log((s / k)) + (((r - q) + (0.5 * (sigma * sigma))) * tau)) / (sigma * sqrt_t));
    let d2 = (d1 - (sigma * sqrt_t));
    return max((((k * exp(((-(r)) * tau))) * rila_norm_cdf((-(d2)))) - ((s * exp(((-(q)) * tau))) * rila_norm_cdf((-(d1))))), 0.0);
}

fn rila_bs_binary_call(s: f32, k: f32, tau: f32, r: f32, q: f32, sigma: f32) -> f32 {
    if (((tau <= 0.0) || (sigma <= 0.0))) {
        return select(0.0, 1.0, (s >= k));
    }
    if ((s <= 0.0)) {
        return select(0.0, exp(((-(r)) * tau)), (k <= 0.0));
    }
    if ((k <= 0.0)) {
        return exp(((-(r)) * tau));
    }
    let sqrt_t = sqrt(tau);
    let d2 = ((log((s / k)) + (((r - q) - (0.5 * (sigma * sigma))) * tau)) / (sigma * sqrt_t));
    return (exp(((-(r)) * tau)) * rila_norm_cdf(d2));
}

fn rila_credit_rate(strat_kind: u32, has_cap: bool, cap_step_edge: f32, buf_flr: f32, r: f32) -> f32 {
    if ((strat_kind == 0u)) {
        if ((r >= 0.0)) {
            return select(r, min(r, cap_step_edge), has_cap);
        }
        return min((r + buf_flr), 0.0);
    } else {
        if ((strat_kind == 1u)) {
            if ((r >= 0.0)) {
                return select(r, min(r, cap_step_edge), has_cap);
            }
            return max(r, (-(buf_flr)));
        } else {
            if ((strat_kind == 2u)) {
                if ((r >= 0.0)) {
                    return cap_step_edge;
                }
                return min((r + buf_flr), 0.0);
            } else {
                if ((r >= (-(buf_flr)))) {
                    return cap_step_edge;
                }
                return (r + buf_flr);
            }
        }
    }
}

fn rila_derivative_proxy(strat_kind: u32, has_cap: bool, cap_step_edge: f32, buf_flr: f32, s: f32, i_s: f32, tau: f32, r: f32, q: f32, sig: f32) -> vec2<f32> {
    if ((i_s <= 0.0)) {
        return vec2<f32>(0.0, 0.0);
    }
    if ((strat_kind == 0u)) {
        let c_atm = rila_bs_call(s, i_s, tau, r, q, sig);
        let c_cap = select(0.0, rila_bs_call(s, (i_s * (1.0 + cap_step_edge)), tau, r, q, sig), has_cap);
        let p_buf = rila_bs_put(s, (i_s * (1.0 - buf_flr)), tau, r, q, sig);
        return vec2<f32>((((c_atm - c_cap) - p_buf) / i_s), (((abs(c_atm) + abs(c_cap)) + abs(p_buf)) / i_s));
    } else {
        if ((strat_kind == 1u)) {
            let c_atm = rila_bs_call(s, i_s, tau, r, q, sig);
            let c_cap = select(0.0, rila_bs_call(s, (i_s * (1.0 + cap_step_edge)), tau, r, q, sig), has_cap);
            let p_atm = rila_bs_put(s, i_s, tau, r, q, sig);
            let p_flr = rila_bs_put(s, (i_s * (1.0 - buf_flr)), tau, r, q, sig);
            return vec2<f32>(((((c_atm - c_cap) - p_atm) + p_flr) / i_s), ((((abs(c_atm) + abs(c_cap)) + abs(p_atm)) + abs(p_flr)) / i_s));
        } else {
            if ((strat_kind == 2u)) {
                let q_step = ((cap_step_edge * i_s) * rila_bs_binary_call(s, i_s, tau, r, q, sig));
                let p_buf = rila_bs_put(s, (i_s * (1.0 - buf_flr)), tau, r, q, sig);
                return vec2<f32>(((q_step - p_buf) / i_s), ((abs(q_step) + abs(p_buf)) / i_s));
            } else {
                let k_buf = (i_s * (1.0 - buf_flr));
                let q_edge = ((cap_step_edge * i_s) * rila_bs_binary_call(s, k_buf, tau, r, q, sig));
                let p_buf = rila_bs_put(s, k_buf, tau, r, q, sig);
                return vec2<f32>(((q_edge - p_buf) / i_s), ((abs(q_edge) + abs(p_buf)) / i_s));
            }
        }
    }
}

fn rila_derivative_proxy_beta(strat_kind: u32, has_cap: bool, cap_step_edge: f32, buf_flr: f32, s: f32, i_s: f32, tau: f32, r: f32, q: f32, sig: f32) -> f32 {
    return (rila_derivative_proxy(strat_kind, has_cap, cap_step_edge, buf_flr, s, i_s, tau, r, q, sig)).x;
}

fn rila_ag54_interim_value(strat_kind: u32, has_cap: bool, cap_step_edge: f32, buf_flr: f32, ia: f32, initial_beta: f32, index_level: f32, term_start_level: f32, months_elapsed: u32, term_months: u32, transfer_period_months: u32, mvr_0: f32, mvr_t: f32, div_yield: f32, vol: f32, kappa: f32) -> f32 {
    if (((ia <= 0.0) || (term_months == 0u))) {
        return 0.0;
    }
    if (((((transfer_period_months > 0u) && (months_elapsed > 0u)) && (months_elapsed <= transfer_period_months)) && (months_elapsed < term_months))) {
        return ia;
    }
    let rem_m = select(0u, (term_months - months_elapsed), (term_months > months_elapsed));
    let tau = (f32(rem_m) / 12.0);
    let term_years = (f32(term_months) / 12.0);
    let b_t = ((initial_beta * ia) * (tau / term_years));
    var rate_factor: f32 = 1.0;
    if (((abs((mvr_0 - mvr_t)) >= INFORCE_FLOOR) && (tau > 0.0))) {
        rate_factor = pow(((1.0 + mvr_0) / (1.0 + mvr_t)), tau);
    }
    let f_t = ((ia - b_t) * rate_factor);
    let dp = rila_derivative_proxy(strat_kind, has_cap, cap_step_edge, buf_flr, index_level, term_start_level, tau, mvr_t, div_yield, vol);
    let d_t = (ia * (dp).x);
    let tc_t = select(((kappa * ia) * (dp).y), 0.0, (tau <= 0.0));
    return max(((f_t + d_t) - tc_t), 0.0);
}

fn rila_sc_rate(p: RilaPolicy, year: u32) -> f32 {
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
        let max_months = min(policy.u0.y, params.max_months);
        var cur_month: u32 = max(policy.u0.z, 1u);
        let term_months = policy.u0.w;
        var term_elapsed: u32 = policy.u1.x;
        let transfer_period_months = policy.u1.y;
        let flags = policy.u1.z;
        let term_years_f = (f32(term_months) / 12.0);
        let strat_kind = (flags & RILA_FLAG_STRATEGY_MASK);
        let has_cap = ((flags & RILA_FLAG_HAS_CAP) != 0u);
        let ag54_active = ((flags & RILA_FLAG_AG54_ACTIVE) != 0u);
        let rop_active = ((flags & RILA_FLAG_ROP_ACTIVE) != 0u);
        let floor_active = ((flags & RILA_FLAG_FLOOR_ACTIVE) != 0u);
        var has_term_start_mvr: bool = ((flags & RILA_FLAG_HAS_TERM_START_MVR) != 0u);
        var av: f32 = policy.account_value;
        var term_start_av: f32 = policy.term_start_av;
        var term_start_idx: f32 = policy.term_start_level;
        var cur_idx: f32 = policy.current_index_level;
        var init_beta: f32 = policy.initial_beta;
        var term_start_mvr: f32 = policy.term_start_mvr;
        var rop_base: f32 = policy.rop_base;
        var mgsv: f32 = policy.mgsv;
        var free_wd_base: f32 = policy.free_wd_base;
        var free_wd_rem: f32 = policy.free_wd_remaining;
        var inforce: f32 = 1.0;

        for (var m: u32 = 0u; m < params.max_months; m = m + 1u) {
            var month_ncf: f32 = 0.0;
            if (pol_active && m < max_months) {
                loop {
                    let m_u32 = m;
                    let rate_idx = m * params.num_scenarios + scenario_idx;
                    let monthly_r = scenario_equity_returns[rate_idx];
                    var mvr_t: f32 = policy.ag54_mvr_default;
                    if ((params.mvr_len > rate_idx)) {
                        let cand = scenario_mvr[rate_idx];
                        if ((cand > -1.0)) {
                            mvr_t = cand;
                        }
                    }
                    let age_idx = min((age0 + m_u32), 1439u);
                    var q_m: f32 = 0.0;
                    if ((params.mort_len > 0u)) {
                        q_m = mortality_table[min(age_idx, (params.mort_len - 1u))];
                    }
                    var w_m: f32 = 0.0;
                    if ((params.lapse_len > 0u)) {
                        let dur_idx = min((cur_month - 1u), (params.lapse_len - 1u));
                        w_m = lapse_table[dur_idx];
                    }
                    if ((((term_elapsed == 0u) && !(has_term_start_mvr)) && ag54_active)) {
                        term_start_mvr = mvr_t;
                        has_term_start_mvr = true;
                        if ((abs((term_start_mvr - policy.ag54_mvr_default)) > 0.0000001)) {
                            init_beta = rila_derivative_proxy_beta(strat_kind, has_cap, policy.cap_or_step_or_edge, policy.buffer_or_floor, term_start_idx, term_start_idx, term_years_f, term_start_mvr, policy.ag54_div_yield, policy.ag54_vol);
                        }
                    }
                    // 1. Single premium consideration (month 1) and anniversary allowance reset.
                    let year = (((cur_month - 1u) / 12u) + 1u);
                    let anniversary = (((cur_month - 1u) % 12u) == 0u);
                    let consideration = select(0.0, policy.single_premium, (cur_month == 1u));
                    if ((consideration > 0.0)) {
                        av = (av + consideration);
                        term_start_av = (term_start_av + consideration);
                    } else {
                        if ((((term_start_av <= 0.0) && (av > 0.0)) && (term_elapsed == 0u))) {
                            term_start_av = av;
                        }
                    }
                    if (anniversary) {
                        free_wd_base = av;
                        free_wd_rem = (policy.free_withdrawal_pct * free_wd_base);
                    }
                    if (((consideration > 0.0) && rop_active)) {
                        rop_base = (rop_base + consideration);
                    }
                    if (((consideration > 0.0) && floor_active)) {
                        mgsv = (mgsv + (0.875 * consideration));
                    }
                    // 2. Monthly index evolution and term-end strategy crediting.
                    cur_idx = max((cur_idx * (1.0 + monthly_r)), 0.0);
                    term_elapsed = (term_elapsed + 1u);
                    let is_term_end = (term_elapsed >= term_months);
                    if (is_term_end) {
                        let r_term = select(0.0, ((cur_idx / term_start_idx) - 1.0), (term_start_idx > 0.0));
                        let g_rate = rila_credit_rate(strat_kind, has_cap, policy.cap_or_step_or_edge, policy.buffer_or_floor, r_term);
                        av = max((term_start_av * (1.0 + g_rate)), 0.0);
                    }
                    // 3. Settlement basis & elective withdrawal.
                    var settlement_basis: f32 = av;
                    if ((!(is_term_end) && ag54_active)) {
                        settlement_basis = rila_ag54_interim_value(strat_kind, has_cap, policy.cap_or_step_or_edge, policy.buffer_or_floor, term_start_av, init_beta, cur_idx, term_start_idx, term_elapsed, term_months, transfer_period_months, term_start_mvr, mvr_t, policy.ag54_div_yield, policy.ag54_vol, policy.ag54_kappa);
                    }
                    let sc_rate = rila_sc_rate(policy, year);
                    let wd_allowed = (is_term_end || ag54_active);
                    var w_amt: f32 = 0.0;
                    var wd_charge: f32 = 0.0;
                    if (((wd_allowed && (policy.withdrawal_utilization > 0.0)) && (settlement_basis > 0.0))) {
                        let req_wd = (policy.withdrawal_utilization * free_wd_rem);
                        w_amt = max(min(req_wd, settlement_basis), 0.0);
                        let exc_wd = max((w_amt - free_wd_rem), 0.0);
                        wd_charge = (sc_rate * exc_wd);
                        if ((w_amt > 0.0)) {
                            let wd_scale = max((1.0 - (w_amt / settlement_basis)), 0.0);
                            term_start_av = (term_start_av * wd_scale);
                            rop_base = (rop_base * wd_scale);
                            if ((is_term_end || !(ag54_active))) {
                                av = max((av - w_amt), 0.0);
                            } else {
                                av = term_start_av;
                            }
                            free_wd_rem = max((free_wd_rem - w_amt), 0.0);
                        }
                    }
                    let settlement_after = max((settlement_basis - w_amt), 0.0);
                    var death_benefit: f32 = settlement_after;
                    let sc_excess = max((settlement_after - free_wd_rem), 0.0);
                    var surrender_value: f32 = max((settlement_after - (sc_rate * sc_excess)), 0.0);
                    if (rop_active) {
                        death_benefit = max(death_benefit, rop_base);
                    }
                    if (floor_active) {
                        mgsv = (max((mgsv - w_amt), 0.0) * (1.0 + policy.nonforfeiture_rate_monthly));
                        death_benefit = max(death_benefit, mgsv);
                        surrender_value = max(surrender_value, mgsv);
                    }
                    // 5. Term-end reset, exhaustion, decrements, and NCF emission.
                    if (is_term_end) {
                        term_start_av = av;
                        term_start_idx = cur_idx;
                        term_elapsed = 0u;
                    }
                    let exhausted = ((av <= 0.0) && (rop_base <= 0.0));
                    var maturity_benefit: f32 = 0.0;
                    if (((exhausted && floor_active) && (mgsv > 0.0))) {
                        maturity_benefit = mgsv;
                    }
                    let deaths = (inforce * q_m);
                    let after_death = (inforce - deaths);
                    let lapses = (after_death * w_m);
                    let eom = (after_death - lapses);
                    let inflow = (inforce * (consideration + wd_charge));
                    let outflow = (((inforce * w_amt) + (deaths * death_benefit)) + ((lapses * surrender_value) + (eom * maturity_benefit)));
                    month_ncf = ((inflow - outflow) * policy.weight);
                    inforce = eom;
                    cur_month = (cur_month + 1u);
                    if ((exhausted || (inforce <= INFORCE_FLOOR))) {
                        pol_active = false;
                        break;
                    }
                    if ((is_term_end && ag54_active)) {
                        term_start_mvr = mvr_t;
                        has_term_start_mvr = true;
                        init_beta = rila_derivative_proxy_beta(strat_kind, has_cap, policy.cap_or_step_or_edge, policy.buffer_or_floor, term_start_idx, term_start_idx, term_years_f, term_start_mvr, policy.ag54_div_yield, policy.ag54_vol);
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
