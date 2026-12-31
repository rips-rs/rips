// AUTO-GENERATED from `actuarial-math/src/gpu/va_kernel_ir.rs` — DO NOT EDIT BY HAND.
// Regenerate via:
//   cargo test -p actuarial-math --lib gpu::va_kernel_ir::tests::regenerate_va_kernel_files -- --ignored
//
// Monthly Nested Stochastic Variable Annuity (AG 43 / VM-21) GPU Kernels
// (`spec/va-nested-stochastic`, `KernelId::VariableAnnuity`).

const FLAG_HAS_WITHDRAWN: u32 = 1u;
const FLAG_DEPLETED: u32 = 2u;
const FLAG_ANNUITIZED: u32 = 4u;
const FLAG_RETIRED: u32 = 8u;
const FLAG_ANNUITIZATION_MONTH_SHIFT: u32 = 16u;

const INFORCE_FLOOR: f32 = 1e-12;
const AV_DEPLETION_THRESHOLD: f32 = 0.005;

struct VaPathState {
    sa0: vec4<f32>,
    sa1: vec4<f32>,
    v0: vec4<f32>,
    v1: vec4<f32>,
    u0: vec4<u32>,
}

struct VaGpuPolicy {
    alloc0: vec4<f32>,
    alloc1: vec4<f32>,
    exp_factor0: vec4<f32>,
    exp_factor1: vec4<f32>,
    contract0: vec4<f32>,
    contract1: vec4<f32>,
    lb0: vec4<f32>,
    lb1: vec4<f32>,
    sc0: vec4<f32>,
    sc1: vec4<f32>,
    cfg0: vec4<u32>,
}

struct VaUniformParams {
    num_policies: u32,
    num_scenarios: u32,
    outer_months: u32,
    max_inner_months: u32,
    mort_stride: u32,
    lapse_stride: u32,
    lapse_offset: u32,
    disc_offset: u32,
    sp_slot_start: u32,
    sp_list_offset: u32,
    num_p_groups: u32,
    metric: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
    _pad3: u32,
}

@group(0) @binding(0) var<storage, read> policies: array<VaGpuPolicy>;
@group(0) @binding(1) var<storage, read> openings: array<VaPathState>;
@group(0) @binding(2) var<storage, read_write> snaps: array<VaPathState>;
@group(0) @binding(3) var<storage, read> returns_buf: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> tables_buf: array<f32>;
@group(0) @binding(5) var<storage, read> sp_map: array<u32>;
@group(0) @binding(6) var<storage, read_write> rpart: array<f32>;
@group(0) @binding(7) var<uniform> params: VaUniformParams;

var<workgroup> shared_pv: array<f32, 256>;

struct StepOutcome {
    state: VaPathState,
    guarantee_claims: f32,
    rider_fees: f32,
    total_fees: f32,
    expenses: f32,
}

fn sum_sa(sa0: vec4<f32>, sa1: vec4<f32>) -> f32 {
    return sa0.x + sa0.y + sa0.z + sa0.w + sa1.x + sa1.y + sa1.z;
}

fn va_state_is_live(flags: u32, inforce: f32) -> bool {
    return (((flags & FLAG_RETIRED) == 0u) && (inforce > INFORCE_FLOOR));
}

fn va_table_index(offset: u32, cell: u32, stride: u32, policy_month: u32) -> u32 {
    let yr = min(((max(policy_month, 1u) - 1u) / 12u), (stride - 1u));
    return ((offset + (cell * stride)) + yr);
}

fn lookup_va_table(offset: u32, cell: u32, stride: u32, policy_month: u32) -> f32 {
    if (((stride == 0u) || (arrayLength(&tables_buf) == 0u))) {
        return 0.0;
    }
    return tables_buf[va_table_index(offset, cell, stride, policy_month)];
}

fn lookup_q(mort_cell: u32, policy_month: u32) -> f32 {
    return lookup_va_table(0u, mort_cell, params.mort_stride, policy_month);
}

fn lookup_w(lapse_cell: u32, policy_month: u32) -> f32 {
    return lookup_va_table(params.lapse_offset, lapse_cell, params.lapse_stride, policy_month);
}

fn freq_falls_due(freq: u32, month: u32) -> bool {
    let since_issue = (max(month, 1u) - 1u);
    if ((freq == 0u)) {
        return true;
    }
    if ((freq == 1u)) {
        return ((since_issue % 3u) == 0u);
    }
    return ((since_issue % 12u) == 0u);
}

fn freq_per_year(freq: u32) -> f32 {
    if ((freq == 0u)) {
        return 12.0;
    }
    if ((freq == 1u)) {
        return 4.0;
    }
    return 1.0;
}

fn rebalancing_falls_due(reb: u32, month: u32) -> bool {
    let since_issue = (max(month, 1u) - 1u);
    if ((reb == 0u)) {
        return true;
    }
    if ((reb == 1u)) {
        return ((since_issue % 3u) == 0u);
    }
    if ((reb == 2u)) {
        return ((since_issue % 12u) == 0u);
    }
    return (month == 1u);
}

fn sc_rate_for_year(p: VaGpuPolicy, year: u32) -> f32 {
    return select(select(select(select(select(select(select(select(0.0, p.sc1.w, (year == 8u)), p.sc1.z, (year == 7u)), p.sc1.y, (year == 6u)), p.sc1.x, (year == 5u)), p.sc0.w, (year == 4u)), p.sc0.z, (year == 3u)), p.sc0.y, (year == 2u)), p.sc0.x, (year == 1u));
}

fn apply_growth(kind: u32, step_freq: u32, stop_age: u32, stop_on_wd: bool, rate: f32, cap_mult: f32, base: f32, av: f32, initial_base: f32, month: u32, anniversary: bool, attained_age: u32, has_withdrawn: bool) -> f32 {
    if (((month <= 1u) || (kind == 0u))) {
        return base;
    }
    let stopped_age = ((stop_age > 0u) && (attained_age >= stop_age));
    if ((kind == 1u)) {
        if (((!(anniversary) || (base <= 0.0)) || (stopped_age || (stop_on_wd && has_withdrawn)))) {
            return base;
        }
        var next_b: f32 = (base * (1.0 + rate));
        if (((cap_mult > 0.0) && (initial_base > 0.0))) {
            next_b = min(next_b, (initial_base * cap_mult));
        }
        return max(next_b, base);
    }
    if ((kind == 2u)) {
        if ((!(freq_falls_due(step_freq, month)) || stopped_age)) {
            return base;
        }
        return max(base, av);
    }
    if (!(anniversary)) {
        return base;
    }
    var ru: f32 = base;
    if ((((base > 0.0) && !(stopped_age)) && !((stop_on_wd && has_withdrawn)))) {
        ru = (base * (1.0 + rate));
        if (((cap_mult > 0.0) && (initial_base > 0.0))) {
            ru = min(ru, (initial_base * cap_mult));
        }
        ru = max(ru, base);
    }
    if (stopped_age) {
        return ru;
    }
    return max(ru, av);
}

fn step_va_month(
    in_state: VaPathState,
    p: VaGpuPolicy,
    r0: vec4<f32>,
    r1: vec4<f32>,
    q_m: f32,
    w_m_base: f32,
) -> StepOutcome {
    var st = in_state;
    var flags = st.u0.w;
    let bom = st.v1.w;
    if (!va_state_is_live(flags, bom)) {
        st.u0.w = flags | FLAG_RETIRED;
        st.v1.w = 0.0;
        return StepOutcome(st, 0.0, 0.0, 0.0, 0.0);
    }

    let month = st.u0.x;
    let year = (month - 1u) / 12u + 1u;
    let anniversary = ((month - 1u) % 12u) == 0u;
    let attained_age = st.u0.y / 12u;

    let w0 = p.cfg0.x;
    let w1 = p.cfg0.y;
    let w2 = p.cfg0.z;
    let issue_age = w0 & 0xFFu;
    let reb = (w0 >> 8u) & 0xFu;
    let lb_kind = (w0 >> 12u) & 0xFu;
    let gmdb_elected = ((w0 >> 16u) & 1u) != 0u;
    let gmab_auto_renew = ((w0 >> 17u) & 1u) != 0u;
    let gmdb_fee_basis = (w0 >> 18u) & 1u;
    let lb_fee_basis = (w0 >> 19u) & 1u;
    let gmdb_fee_freq = (w0 >> 20u) & 3u;
    let lb_fee_freq = (w0 >> 22u) & 3u;
    let gmdb_growth_kind = (w0 >> 24u) & 3u;
    let lb_growth_kind = (w0 >> 26u) & 3u;
    let gmdb_stop_on_wd = ((w0 >> 28u) & 1u) != 0u;
    let lb_stop_on_wd = ((w0 >> 29u) & 1u) != 0u;

    let gmdb_step_freq = w1 & 3u;
    let lb_step_freq = (w1 >> 2u) & 3u;
    let gmdb_stop_age = (w1 >> 8u) & 0xFFu;
    let lb_stop_age = (w1 >> 16u) & 0xFFu;
    let wd_start_age = (w1 >> 24u) & 0xFFu;

    let for_life_min_age = w2 & 0xFFu;
    let rider_term_months = (w2 >> 8u) & 0xFFFu;

    var sa0 = st.sa0;
    var sa1 = st.sa1;
    var av = st.v0.x;
    var gmdb_base = st.v0.y;
    var lb_base = st.v0.z;
    var gmwb_bal_or_gawa = st.v0.w;
    var free_wd_base = st.v1.x;
    var free_wd_rem = st.v1.y;
    var gawa_rem_or_pay = st.v1.z;
    var maturity_month = st.u0.z;

    // 0. Post-annuitization payout phase (`GmibLifeAnnuity`, IR-emitted).
    if ((flags & FLAG_ANNUITIZED) != 0u) {
        let am = (flags >> FLAG_ANNUITIZATION_MONTH_SHIFT);
        var gmib_pay: f32 = 0.0;
        if (((month > am) && (((month - am) % 12u) == 0u))) {
            gmib_pay = gawa_rem_or_pay;
        }
        let eom = (bom * (1.0 - q_m));
        var next_inforce: f32 = eom;
        if ((eom <= INFORCE_FLOOR)) {
            next_inforce = 0.0;
            flags = (flags | FLAG_RETIRED);
        }
        let guarantee_claims = (eom * gmib_pay);
        let rider_fees = 0.0;
        let total_fees = 0.0;
        let expenses = (bom * p.lb1.w);
        st.v1.w = next_inforce;
        st.u0 = vec4<u32>(month + 1u, st.u0.y + 1u, maturity_month, flags);
        return StepOutcome(st, guarantee_claims, rider_fees, total_fees, expenses);
    }

    let was_depleted = (flags & FLAG_DEPLETED) != 0u;
    let has_wd = (flags & FLAG_HAS_WITHDRAWN) != 0u;
    var initial_gmdb = p.contract0.w;
    var initial_lb = p.contract1.x;

    // 1. Consideration (month 1 single premium).
    if (((month == 1u) && (p.lb1.y > 0.0))) {
        let prem = p.lb1.y;
        av = (av + prem);
        sa0 = sa0 + prem * p.alloc0;
        sa1 = sa1 + prem * p.alloc1;
        if (gmdb_elected) {
            gmdb_base = (gmdb_base + prem);
            if ((initial_gmdb <= 0.0)) {
                initial_gmdb = gmdb_base;
            }
        }
        if ((lb_kind != 0u)) {
            lb_base = (lb_base + prem);
            if ((initial_lb <= 0.0)) {
                initial_lb = lb_base;
            }
            if ((lb_kind == 1u)) {
                gmwb_bal_or_gawa = (gmwb_bal_or_gawa + prem);
            }
            if (((lb_kind >= 3u) && (maturity_month == 0u))) {
                maturity_month = rider_term_months;
            }
        }
    }
    // 2. Anniversary free-withdrawal reset.
    if (anniversary) {
        free_wd_base = av;
        free_wd_rem = (p.contract0.y * free_wd_base);
    }
    if ((anniversary && (lb_kind == 2u))) {
        gawa_rem_or_pay = gmwb_bal_or_gawa;
    }
    // 3. Benefit-base growth (GMDB & living benefits).
    if (gmdb_elected) {
        gmdb_base = apply_growth(gmdb_growth_kind, gmdb_step_freq, gmdb_stop_age, gmdb_stop_on_wd, p.contract1.z, p.contract1.w, gmdb_base, av, initial_gmdb, month, anniversary, attained_age, has_wd);
    }
    if (((lb_kind != 0u) && ((lb_kind != 3u) || (maturity_month > 0u)))) {
        let prev_lb = lb_base;
        lb_base = apply_growth(lb_growth_kind, lb_step_freq, lb_stop_age, lb_stop_on_wd, p.lb0.y, p.lb0.z, lb_base, av, initial_lb, month, anniversary, attained_age, has_wd);
        if ((((lb_kind == 1u) && !(has_wd)) && ((lb_base > prev_lb) && (gmwb_bal_or_gawa > 0.0)))) {
            gmwb_bal_or_gawa = (gmwb_bal_or_gawa + (lb_base - prev_lb));
        }
        if (((lb_kind == 2u) && (has_wd && (lb_base > prev_lb)))) {
            gmwb_bal_or_gawa = (p.lb1.z * lb_base);
            if (anniversary) {
                gawa_rem_or_pay = gmwb_bal_or_gawa;
            }
        }
    }
    // 4. Withdrawal (default elective withdrawal when not GMWB/GLWB).
    let av_before_wd = av;
    var gmwb_shortfall: f32 = 0.0;
    var w: f32 = 0.0;
    var guaranteed: f32 = 0.0;
    var excess: f32 = 0.0;
    if (((lb_kind != 1u) && (lb_kind != 2u))) {
        let requested = (p.contract0.z * free_wd_rem);
        let wd = max(min(requested, av_before_wd), 0.0);
        w = wd;
        excess = max((wd - free_wd_rem), 0.0);
    }
    if ((lb_kind == 1u)) {
        let due_now = ((anniversary && (month > 1u)) && ((attained_age >= wd_start_age) && ((gmwb_bal_or_gawa > 0.001) && (lb_base > 0.0))));
        if (due_now) {
            flags = (flags | FLAG_HAS_WITHDRAWN);
            let wag = (lb_base * p.lb0.w);
            let wa = max(min(wag, gmwb_bal_or_gawa), 0.0);
            gawa_rem_or_pay = wag;
            gmwb_bal_or_gawa = max((gmwb_bal_or_gawa - wa), 0.0);
            if ((gmwb_bal_or_gawa < 0.001)) {
                gmwb_bal_or_gawa = 0.0;
                lb_base = 0.0;
            }
            let from_av = max(min(wa, av_before_wd), 0.0);
            gmwb_shortfall = max((wa - from_av), 0.0);
            w = from_av;
            guaranteed = from_av;
        }
    }
    if ((lb_kind == 2u)) {
        let due = ((!(was_depleted) && anniversary) && ((attained_age >= wd_start_age) && (lb_base > 0.0)));
        if (due) {
            if ((((flags & FLAG_HAS_WITHDRAWN) == 0u) || (gmwb_bal_or_gawa <= 0.0))) {
                gmwb_bal_or_gawa = (p.lb1.z * lb_base);
                gawa_rem_or_pay = gmwb_bal_or_gawa;
                flags = (flags | FLAG_HAS_WITHDRAWN);
            }
            let wd = max(min(gawa_rem_or_pay, av_before_wd), 0.0);
            w = wd;
            guaranteed = wd;
        }
    }
    let sc_rate = sc_rate_for_year(p, year);
    let wd_charge = (sc_rate * excess);
    av = (av - w);
    free_wd_rem = max((free_wd_rem - (w - guaranteed)), 0.0);
    if ((gmdb_elected && (av_before_wd > 0.0))) {
        gmdb_base = (gmdb_base * (1.0 - (w / av_before_wd)));
    }
    if ((lb_kind == 2u)) {
        let cv_pre = (av_before_wd - guaranteed);
        var factor: f32 = 1.0;
        if (((excess > 0.0) && (cv_pre > 0.0))) {
            factor = max((1.0 - (excess / cv_pre)), 0.0);
        }
        lb_base = max(((lb_base - guaranteed) * factor), 0.0);
        gmwb_bal_or_gawa = (gmwb_bal_or_gawa * factor);
        gawa_rem_or_pay = max((gawa_rem_or_pay - guaranteed), 0.0);
    }
    if ((((lb_kind >= 3u) && (lb_kind <= 6u)) && ((av_before_wd > 0.0) && (w > 0.0)))) {
        lb_base = (lb_base * max((1.0 - (w / av_before_wd)), 0.0));
    }
    // 5. Separate-account growth & contract charges.
    let av_before_growth = av;
    var av_after_fund: f32 = 0.0;
    let ones4 = vec4<f32>(1.0, 1.0, 1.0, 1.0);
    let zeros4 = vec4<f32>(0.0, 0.0, 0.0, 0.0);
    if (reb == 0u) {
        let f0 = p.alloc0 * (ones4 + r0) * p.exp_factor0;
        let f1 = p.alloc1 * (ones4 + r1) * p.exp_factor1;
        let factor = sum_sa(f0, f1);
        av_after_fund = max(av_before_growth * factor, 0.0);
        sa0 = av_after_fund * p.alloc0;
        sa1 = av_after_fund * p.alloc1;
    } else {
        let s_sum = sum_sa(sa0, sa1);
        if (rebalancing_falls_due(reb, month) || s_sum <= 0.0) {
            sa0 = av_before_growth * p.alloc0;
            sa1 = av_before_growth * p.alloc1;
        } else {
            let k = av_before_growth / s_sum;
            sa0 = sa0 * k;
            sa1 = sa1 * k;
        }
        sa0 = max(sa0 * ((ones4 + r0) * p.exp_factor0), zeros4);
        sa1 = max(sa1 * ((ones4 + r1) * p.exp_factor1), zeros4);
        sa1.w = 0.0;
        av_after_fund = max(sum_sa(sa0, sa1), 0.0);
    }
    let charge_factor = (1.0 - p.contract0.x);
    let av_after_charges = max((av_after_fund * charge_factor), 0.0);
    let contract_charges = (av_after_fund - av_after_charges);
    av = av_after_charges;
    // 6. Rider fees.
    var gmdb_fee: f32 = 0.0;
    var lb_fee_active: bool = false;
    var lb_fee: f32 = 0.0;
    if (((gmdb_elected && (p.contract1.y > 0.0)) && freq_falls_due(gmdb_fee_freq, month))) {
        let base = select(gmdb_base, av, (gmdb_fee_basis == 1u));
        gmdb_fee = min(((p.contract1.y / freq_per_year(gmdb_fee_freq)) * base), av);
        av = (av - gmdb_fee);
    }
    if ((lb_kind == 1u)) {
        lb_fee_active = (((flags & FLAG_DEPLETED) == 0u) && ((lb_base > 0.0) || (gmwb_bal_or_gawa > 0.0)));
    }
    if ((lb_kind == 2u)) {
        lb_fee_active = (((flags & FLAG_DEPLETED) == 0u) && (lb_base > 0.0));
    }
    if ((lb_kind == 3u)) {
        lb_fee_active = (maturity_month > 0u);
    }
    if ((lb_kind == 4u)) {
        lb_fee_active = true;
    }
    if (((lb_kind == 5u) || (lb_kind == 6u))) {
        lb_fee_active = true;
    }
    if (((lb_fee_active && (p.lb0.x > 0.0)) && freq_falls_due(lb_fee_freq, month))) {
        let base = select(lb_base, av, (lb_fee_basis == 1u));
        lb_fee = min(((p.lb0.x / freq_per_year(lb_fee_freq)) * base), av);
        av = (av - lb_fee);
    }
    // 7. Depletion & GLWB/GMWB insurer payment.
    var glwb_payment: f32 = 0.0;
    if (((lb_kind == 1u) && (((flags & FLAG_DEPLETED) == 0u) && (av <= AV_DEPLETION_THRESHOLD)))) {
        flags = (flags | FLAG_DEPLETED);
    }
    if ((lb_kind == 1u)) {
        glwb_payment = gmwb_shortfall;
    }
    if (((lb_kind == 2u) && (((flags & FLAG_DEPLETED) == 0u) && (av <= AV_DEPLETION_THRESHOLD)))) {
        flags = (flags | FLAG_DEPLETED);
    }
    if (((lb_kind == 2u) && (was_depleted && anniversary))) {
        if ((issue_age >= for_life_min_age)) {
            glwb_payment = gmwb_bal_or_gawa;
        } else {
            let pay = min(gmwb_bal_or_gawa, lb_base);
            lb_base = max((lb_base - pay), 0.0);
            glwb_payment = pay;
        }
    }
    // Rescale subaccounts after charges & fees.
    if (reb != 0u) {
        let s_sum_r = sum_sa(sa0, sa1);
        if (s_sum_r > 0.0) {
            let k_r = av / s_sum_r;
            sa0 = sa0 * k_r;
            sa1 = sa1 * k_r;
            sa1.w = 0.0;
        }
    } else {
        sa0 = av * p.alloc0;
        sa1 = av * p.alloc1;
    }
    // 8. GMAB maturity event.
    var gmab_topup: f32 = 0.0;
    let at_maturity = ((maturity_month > 0u) && (month >= maturity_month));
    if ((at_maturity && (lb_kind == 3u))) {
        if ((av < lb_base)) {
            gmab_topup = (lb_base - av);
            av = lb_base;
            let s_sum_r = sum_sa(sa0, sa1);
            if (s_sum_r > 0.0001) {
                let k_r = av / s_sum_r;
                sa0 = sa0 * k_r;
                sa1 = sa1 * k_r;
                sa1.w = 0.0;
            } else {
                sa0 = av * p.alloc0;
                sa1 = av * p.alloc1;
            }
            maturity_month = 0u;
        } else {
            if (gmab_auto_renew) {
                lb_base = av;
                maturity_month = (month + rider_term_months);
            } else {
                maturity_month = 0u;
            }
        }
    }
    // 9. Death benefit & surrender charge.
    let is_depleted = ((flags & FLAG_DEPLETED) != 0u);
    var death_benefit: f32 = av;
    if ((is_depleted && (lb_kind != 1u))) {
        death_benefit = 0.0;
    } else {
        if (gmdb_elected) {
            death_benefit = max(av, gmdb_base);
        }
    }
    let surrender_charge = (sc_rate * max((av - free_wd_rem), 0.0));
    let av_pre_mat = av;
    // 10. Maturity / annuitization / exhaustion.
    var maturity_benefit: f32 = 0.0;
    var gmib_payment: f32 = 0.0;
    var glwb_maturity_payment: f32 = 0.0;
    var retire_after: bool = false;
    var maturity_handled: bool = false;
    if ((at_maturity && (lb_kind == 1u))) {
        glwb_maturity_payment = max((gmwb_bal_or_gawa - av), 0.0);
        maturity_benefit = av;
        gmwb_bal_or_gawa = 0.0;
        lb_base = 0.0;
        retire_after = true;
        maturity_handled = true;
    }
    if ((at_maturity && (lb_kind == 4u))) {
        maturity_benefit = max(av, lb_base);
        retire_after = true;
        maturity_handled = true;
    }
    if ((at_maturity && (lb_kind == 5u))) {
        let v_ib = (lb_base * p.lb1.x);
        gmib_payment = max((v_ib - av), 0.0);
        maturity_benefit = av;
        retire_after = true;
        maturity_handled = true;
    }
    if ((at_maturity && (lb_kind == 6u))) {
        let v_ib = (lb_base * p.lb1.x);
        if ((v_ib > av)) {
            let annual_pay = (lb_base * p.lb0.w);
            flags = ((flags | FLAG_ANNUITIZED) | ((month & 65535u) << FLAG_ANNUITIZATION_MONTH_SHIFT));
            gawa_rem_or_pay = annual_pay;
            av = 0.0;
            sa0 = vec4<f32>(0.0, 0.0, 0.0, 0.0);
            sa1 = vec4<f32>(0.0, 0.0, 0.0, 0.0);
            gmib_payment = annual_pay;
        } else {
            maturity_benefit = av;
            retire_after = true;
        }
        maturity_handled = true;
    }
    if (!(maturity_handled)) {
        var guarantee_owed: bool = false;
        if ((lb_kind == 1u)) {
            guarantee_owed = (gmwb_bal_or_gawa > 0.001);
        } else {
            if ((lb_kind == 2u)) {
                guarantee_owed = (is_depleted && ((issue_age >= for_life_min_age) || (lb_base > 0.0)));
            }
        }
        let lb_active_base = select(lb_base, 0.0, ((lb_kind == 3u) && (maturity_month == 0u)));
        if ((((av <= 0.0) && (gmdb_base <= 0.0)) && ((lb_active_base <= 0.0) && !(guarantee_owed)))) {
            retire_after = true;
        }
    }
    // 11. Decrements (deaths first, then lapses).
    let deaths = (bom * q_m);
    let after_death = (bom - deaths);
    let lapses = (after_death * w_m_base);
    let eom = (after_death - lapses);
    // 12. Guarantee claims & fees.
    let db_excess = max((death_benefit - av_pre_mat), 0.0);
    let mat_excess = max((maturity_benefit - av_pre_mat), 0.0);
    let guarantee_claims = (((deaths * db_excess) + (bom * (glwb_payment + gmab_topup))) + (eom * ((mat_excess + gmib_payment) + glwb_maturity_payment)));
    let rider_fees = (bom * (gmdb_fee + lb_fee));
    let total_fees = ((bom * ((contract_charges + gmdb_fee) + (lb_fee + wd_charge))) + (lapses * surrender_charge));
    let expenses = (bom * p.lb1.w);
    var next_inforce: f32 = eom;
    if ((retire_after || (eom <= INFORCE_FLOOR))) {
        next_inforce = 0.0;
        flags = (flags | FLAG_RETIRED);
    }

    st.sa0 = sa0;
    st.sa1 = sa1;
    st.v0 = vec4<f32>(av, gmdb_base, lb_base, gmwb_bal_or_gawa);
    st.v1 = vec4<f32>(free_wd_base, free_wd_rem, gawa_rem_or_pay, next_inforce);
    st.u0 = vec4<u32>(month + 1u, st.u0.y + 1u, maturity_month, flags);

    return StepOutcome(st, guarantee_claims, rider_fees, total_fees, expenses);
}

/// Entry point 1: walk outer real-world backbone once per policy and snapshot
/// `VaPathState` at every requested switch point.
@compute @workgroup_size(64)
fn va_backbone(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.num_policies) {
        return;
    }
    let p = policies[i];
    let horizon = min((p.cfg0.z >> 20u) & 0xFFFu, params.max_inner_months);
    let mort_cell = p.cfg0.w & 0xFFFFu;
    let lapse_cell = (p.cfg0.w >> 16u) & 0xFFFFu;

    var s = openings[i];
    let slot0 = sp_map[0u];
    if (slot0 != 0xFFFFFFFFu) {
        snaps[slot0 * params.num_policies + i] = s;
    }

    let outer_end = min(params.outer_months, horizon);
    for (var t: u32 = 0u; t < outer_end; t = t + 1u) {
        if (va_state_is_live(s.u0.w, s.v1.w)) {
            let q_m = lookup_q(mort_cell, s.u0.x);
            let w_m = lookup_w(lapse_cell, s.u0.x);
            let r0 = returns_buf[2u * t];
            let r1 = returns_buf[2u * t + 1u];
            let out = step_va_month(s, p, r0, r1, q_m, w_m);
            s = out.state;
        }
        let next_m = t + 1u;
        let slot = sp_map[next_m];
        if (slot != 0xFFFFFFFFu) {
            snaps[slot * params.num_policies + i] = s;
        }
    }

    // Mark any remaining switch points past outer_end as retired.
    for (var m: u32 = outer_end + 1u; m <= params.outer_months; m = m + 1u) {
        let slot = sp_map[m];
        if (slot != 0xFFFFFFFFu) {
            var dead = s;
            dead.u0.w = dead.u0.w | FLAG_RETIRED;
            dead.v1.w = 0.0;
            snaps[slot * params.num_policies + i] = dead;
        }
    }
}

/// Entry point 2: evaluate batched `(policy, inner_scenario, switch_point)`
/// continuations and tree-reduce 256 policies per workgroup into `rpart`.
///
/// Dispatch grid: `(num_p_groups, num_scenarios, batch_sp_count)`.
@compute @workgroup_size(256)
fn va_inner_sp(
    @builtin(local_invocation_id) lid: vec3<u32>,
    @builtin(workgroup_id) wg_id: vec3<u32>,
) {
    let li = lid.x;
    let p_grp = wg_id.x;
    let n = wg_id.y;
    let sp_local = wg_id.z;
    let i = p_grp * 256u + li;

    if (params.metric == 2u) {
        // True block-level aggregate AG 43 GPVAD (B5): reduce discounted monthly
        // net cash outflows `(claims + expenses - total_fees) * disc` across the
        // 256-thread workgroup at every month `t`, writing per-month workgroup
        // partials into `rpart[((sp_local * N + n) * num_p_groups + p_grp) * max_t + t]`.
        // Host `f64` sums across workgroups/chunks and computes `max_{t >= sp} cum_pv[t]`.
        let slot = params.sp_slot_start + sp_local;
        let sp = sp_map[params.sp_list_offset + slot];
        let rn_off = n * params.max_inner_months;
        let disc_stride = params.max_inner_months + 1u;
        let d_off = params.disc_offset + n * disc_stride;
        let inv_d_sp = select(0.0, 1.0 / tables_buf[d_off + sp], n < params.num_scenarios);

        var pol_live = false;
        var horizon = 0u;
        var mort_cell = 0u;
        var lapse_cell = 0u;
        var p: VaGpuPolicy;
        var st: VaPathState;
        if (i < params.num_policies && n < params.num_scenarios) {
            p = policies[i];
            horizon = min((p.cfg0.z >> 20u) & 0xFFFu, params.max_inner_months);
            if (sp < horizon) {
                st = snaps[slot * params.num_policies + i];
                if (va_state_is_live(st.u0.w, st.v1.w)) {
                    pol_live = true;
                    mort_cell = p.cfg0.w & 0xFFFFu;
                    lapse_cell = (p.cfg0.w >> 16u) & 0xFFFFu;
                }
            }
        }

        let base_out = ((sp_local * params.num_scenarios + n) * params.num_p_groups + p_grp)
            * params.max_inner_months;

        // Uniform loop bound `params.max_inner_months` satisfies WGSL static uniformity.
        for (var t: u32 = 0u; t < params.max_inner_months; t = t + 1u) {
            var month_pv = 0.0;
            if (pol_live && t >= sp && t < horizon) {
                if (va_state_is_live(st.u0.w, st.v1.w)) {
                    let q_m = lookup_q(mort_cell, st.u0.x);
                    let w_m = lookup_w(lapse_cell, st.u0.x);
                    let r_idx = 2u * (rn_off + t);
                    let out = step_va_month(st, p, returns_buf[r_idx], returns_buf[r_idx + 1u], q_m, w_m);
                    st = out.state;
                    let disc = tables_buf[d_off + t + 1u] * inv_d_sp;
                    month_pv = (out.guarantee_claims + out.expenses - out.total_fees) * disc;
                } else {
                    pol_live = false;
                }
            }
            shared_pv[li] = month_pv;
            workgroupBarrier();
            if (li < 128u) { shared_pv[li] = shared_pv[li] + shared_pv[li + 128u]; }
            workgroupBarrier();
            if (li < 64u) { shared_pv[li] = shared_pv[li] + shared_pv[li + 64u]; }
            workgroupBarrier();
            if (li < 32u) { shared_pv[li] = shared_pv[li] + shared_pv[li + 32u]; }
            workgroupBarrier();
            if (li < 16u) { shared_pv[li] = shared_pv[li] + shared_pv[li + 16u]; }
            workgroupBarrier();
            if (li < 8u) { shared_pv[li] = shared_pv[li] + shared_pv[li + 8u]; }
            workgroupBarrier();
            if (li < 4u) { shared_pv[li] = shared_pv[li] + shared_pv[li + 4u]; }
            workgroupBarrier();
            if (li < 2u) { shared_pv[li] = shared_pv[li] + shared_pv[li + 2u]; }
            workgroupBarrier();
            if (li == 0u && n < params.num_scenarios) {
                rpart[base_out + t] = shared_pv[0u] + shared_pv[1u];
            }
            workgroupBarrier();
        }
        return;
    }

    var pv_val = 0.0;
    if (i < params.num_policies && n < params.num_scenarios) {
        let slot = params.sp_slot_start + sp_local;
        let sp = sp_map[params.sp_list_offset + slot];
        let p = policies[i];
        let horizon = min((p.cfg0.z >> 20u) & 0xFFFu, params.max_inner_months);
        if (sp < horizon) {
            var st = snaps[slot * params.num_policies + i];
            if (va_state_is_live(st.u0.w, st.v1.w)) {
                let mort_cell = p.cfg0.w & 0xFFFFu;
                let lapse_cell = (p.cfg0.w >> 16u) & 0xFFFFu;
                let rn_off = n * params.max_inner_months;
                let disc_stride = params.max_inner_months + 1u;
                let d_off = params.disc_offset + n * disc_stride;
                let inv_d_sp = 1.0 / tables_buf[d_off + sp];

                var pv = 0.0;
                for (var t: u32 = sp; t < horizon; t = t + 1u) {
                    if (!va_state_is_live(st.u0.w, st.v1.w)) {
                        break;
                    }
                    let q_m = lookup_q(mort_cell, st.u0.x);
                    let w_m = lookup_w(lapse_cell, st.u0.x);
                    let r_idx = 2u * (rn_off + t);
                    let out = step_va_month(st, p, returns_buf[r_idx], returns_buf[r_idx + 1u], q_m, w_m);
                    st = out.state;
                    let disc = tables_buf[d_off + t + 1u] * inv_d_sp;
                    if (params.metric == 0u) {
                        pv = pv + out.guarantee_claims * disc;
                    } else {
                        pv = pv + (out.guarantee_claims - out.rider_fees) * disc;
                    }
                }
                pv_val = pv;
            }
        }
    }

    // 256-wide workgroup tree reduction in shared memory (uniform barriers).
    shared_pv[li] = pv_val;
    workgroupBarrier();
    if (li < 128u) { shared_pv[li] = shared_pv[li] + shared_pv[li + 128u]; }
    workgroupBarrier();
    if (li < 64u) { shared_pv[li] = shared_pv[li] + shared_pv[li + 64u]; }
    workgroupBarrier();
    if (li < 32u) { shared_pv[li] = shared_pv[li] + shared_pv[li + 32u]; }
    workgroupBarrier();
    if (li < 16u) { shared_pv[li] = shared_pv[li] + shared_pv[li + 16u]; }
    workgroupBarrier();
    if (li < 8u) { shared_pv[li] = shared_pv[li] + shared_pv[li + 8u]; }
    workgroupBarrier();
    if (li < 4u) { shared_pv[li] = shared_pv[li] + shared_pv[li + 4u]; }
    workgroupBarrier();
    if (li < 2u) { shared_pv[li] = shared_pv[li] + shared_pv[li + 2u]; }
    workgroupBarrier();
    if (li == 0u) {
        let out_idx = (sp_local * params.num_scenarios + n) * params.num_p_groups + p_grp;
        rpart[out_idx] = shared_pv[0u] + shared_pv[1u];
    }
}
