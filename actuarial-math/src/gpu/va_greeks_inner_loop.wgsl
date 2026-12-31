// AUTO-GENERATED from `actuarial-math/src/gpu/va_kernel_ir.rs` — DO NOT EDIT BY HAND.
// Regenerate via:
//   cargo test -p actuarial-math --lib gpu::va_kernel_ir::tests::regenerate_va_kernel_files -- --ignored
//
// Forward-mode AD (`vec4<f32>` = `[primal, d_delta, d_rho, d_fee]`) Variable
// Annuity GPU Kernel (`spec/pathwise-ad-greeks`, `KernelId::VariableAnnuityGreeks`).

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

struct VaGreeksPolicyMeta {
    d_gmib_pv_factor_dr: f32,
    d_gmib_pv_factor_dmort: f32,
    d_gmib_rg_dmort: f32,
    delta_inv_norm: f32,
    delta_class_mask: u32,
    balanced_delta_weight: f32,
    _pad0: u32,
    _pad1: u32,
}

struct VaGreeksUniformParams {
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
    rf_offset: u32,
    _pad0: u32,
    _pad1: u32,
    has_rf: u32,
    lane_kind: vec4<u32>,
    lane_param: vec4<u32>,
}

@group(0) @binding(0) var<storage, read> policies: array<VaGpuPolicy>;
@group(0) @binding(1) var<storage, read> policy_meta: array<VaGreeksPolicyMeta>;
@group(0) @binding(2) var<storage, read> snaps: array<VaPathState>;
@group(0) @binding(3) var<storage, read> returns_buf: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> tables_buf: array<f32>;
@group(0) @binding(5) var<storage, read> sp_map: array<u32>;
@group(0) @binding(6) var<storage, read_write> rpart: array<vec4<f32>>;
@group(0) @binding(7) var<uniform> params: VaGreeksUniformParams;
@group(0) @binding(8) var<storage, read> ret_tangents_buf: array<vec4<f32>>;

var<workgroup> shared_pv4: array<vec4<f32>, 256>;

struct DualSeeds {
    me_plus_admin_monthly: vec4<f32>,
    gmdb_fee_rate: vec4<f32>,
    lb_fee_rate: vec4<f32>,
    gmib_pv_factor: vec4<f32>,
    wb_rate_or_gmib_rg: vec4<f32>,
}

struct DualVaState {
    sa: array<vec4<f32>, 7>,
    av: vec4<f32>,
    gmdb_base: vec4<f32>,
    lb_base: vec4<f32>,
    gmwb_bal_or_gawa: vec4<f32>,
    free_wd_base: vec4<f32>,
    free_wd_rem: vec4<f32>,
    gawa_rem_or_pay: vec4<f32>,
    inforce: vec4<f32>,
    u0: vec4<u32>,
}

struct DualStepOutcome {
    state: DualVaState,
    guarantee_claims: vec4<f32>,
    rider_fees: vec4<f32>,
    total_fees: vec4<f32>,
    expenses: vec4<f32>,
}

fn d_const(v: f32) -> vec4<f32> {
    return vec4<f32>(v, 0.0, 0.0, 0.0);
}

fn d_mul(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(a.x * b.x, a.x * b.yzw + a.yzw * b.x);
}

fn d_div(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    let q = a.x / b.x;
    let inv = 1.0 / b.x;
    return vec4<f32>(q, (a.yzw - q * b.yzw) * inv);
}

fn d_max(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    return select(b, a, a.x >= b.x);
}

fn d_min(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    return select(b, a, a.x <= b.x);
}

fn sum_sa_dual(sa: array<vec4<f32>, 7>) -> vec4<f32> {
    return sa[0] + sa[1] + sa[2] + sa[3] + sa[4] + sa[5] + sa[6];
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

const VA_LANE_NONE: u32 = 0u;
const VA_LANE_DELTA: u32 = 1u;
const VA_LANE_ASSET_CLASS_DELTA: u32 = 2u;
const VA_LANE_RHO: u32 = 3u;
const VA_LANE_FEE: u32 = 4u;
const VA_LANE_MORTALITY: u32 = 5u;
const VA_LANE_LAPSE: u32 = 6u;
const VA_LANE_VEGA: u32 = 7u;
const VA_BALANCED_EQUITY_WEIGHT: f32 = 0.6;
const VA_BALANCED_FI_WEIGHT: f32 = 0.4;
const VA_RF_CLAMP_MIN: f32 = -0.5;
const VA_RF_CLAMP_MAX: f32 = 1.0;

fn monthly_decrement_mult_deriv(r_m: f32) -> f32 {
    if (((r_m > 0.0) && (r_m < 1.0))) {
        let s = (1.0 - r_m);
        let s2 = (s * s);
        let s4 = (s2 * s2);
        let s8 = (s4 * s4);
        let s11 = ((s8 * s2) * s);
        let denom = (12.0 * s11);
        if ((denom > 0.0)) {
            let q_annual = (((r_m * (1.0 + s)) * (1.0 + s2)) * ((1.0 + s4) + s8));
            return (q_annual / denom);
        }
    }
    return 0.0;
}

fn lane_fee_me_d(kind: u32, param: u32) -> f32 {
    let enabled = ((kind == VA_LANE_FEE) && ((param == 0u) || (param == 1u)));
    return select(0.0, (1.0 / 12.0), enabled);
}

fn lane_fee_rider_d(kind: u32, param: u32, elected: bool) -> f32 {
    let enabled = (((kind == VA_LANE_FEE) && ((param == 0u) || (param == 2u))) && elected);
    return select(0.0, 1.0, enabled);
}

fn lane_gmib_pv_d(kind: u32, d_dr: f32, d_dmort: f32) -> f32 {
    if ((kind == VA_LANE_RHO)) {
        return d_dr;
    }
    if ((kind == VA_LANE_MORTALITY)) {
        return d_dmort;
    }
    return 0.0;
}

fn lane_mort_seed_d(kind: u32, d_val: f32) -> f32 {
    return select(0.0, d_val, (kind == VA_LANE_MORTALITY));
}

fn lane_delta_weight(kind: u32, param: u32, c: u32) -> f32 {
    if ((kind == VA_LANE_DELTA)) {
        if ((param == 0u)) {
            return 1.0;
        }
        if ((((c == 0u) || (c == 3u)) || ((c == 4u) || (c == 6u)))) {
            return 1.0;
        }
        if ((c == 2u)) {
            return VA_BALANCED_EQUITY_WEIGHT;
        }
        return 0.0;
    }
    if (((kind == VA_LANE_ASSET_CLASS_DELTA) && (param == c))) {
        return 1.0;
    }
    return 0.0;
}

fn lane_gbm_mask(kind: u32, param: u32) -> f32 {
    return select(0.0, 1.0, ((kind == VA_LANE_RHO) && (param == 1u)));
}

fn gbm_rho_drift_tangent(c: u32, r_c: f32, r_eq: f32, r_fi: f32, r_rf: f32) -> f32 {
    if ((((c == 0u) || (c == 3u)) || ((c == 4u) || (c == 6u)))) {
        return ((1.0 + r_c) / 12.0);
    }
    let denom = (12.0 * (1.0 + r_rf));
    if ((denom > 0.0)) {
        if (((c == 1u) || (c == 5u))) {
            return ((1.0 + r_c) / denom);
        }
        if ((c == 2u)) {
            let d_eq = ((1.0 + r_eq) / 12.0);
            let d_fi = ((1.0 + r_fi) / denom);
            return ((VA_BALANCED_EQUITY_WEIGHT * d_eq) + (VA_BALANCED_FI_WEIGHT * d_fi));
        }
    }
    return 0.0;
}

fn build_dual_seeds_canonical(p: VaGpuPolicy, pmeta: VaGreeksPolicyMeta) -> DualSeeds {
    let gmdb_elected = ((p.cfg0.x >> 16u) & 1u) != 0u && p.contract1.y > 0.0;
    let lb_elected = ((p.cfg0.x >> 12u) & 0xFu) != 0u && p.lb0.x > 0.0;
    let fee_p = params.lane_param.z;
    let me_d = lane_fee_me_d(VA_LANE_FEE, fee_p);
    let gmdb_d = lane_fee_rider_d(VA_LANE_FEE, fee_p, gmdb_elected);
    let lb_d = lane_fee_rider_d(VA_LANE_FEE, fee_p, lb_elected);
    return DualSeeds(
        vec4<f32>(p.contract0.x, 0.0, 0.0, me_d),
        vec4<f32>(p.contract1.y, 0.0, 0.0, gmdb_d),
        vec4<f32>(p.lb0.x, 0.0, 0.0, lb_d),
        vec4<f32>(p.lb1.x, 0.0, pmeta.d_gmib_pv_factor_dr, 0.0),
        vec4<f32>(p.lb0.w, 0.0, 0.0, 0.0),
    );
}

fn seed_dual_state_canonical(raw: VaPathState, p: VaGpuPolicy) -> DualVaState {
    var sa_raw = array<f32, 7>(
        raw.sa0.x, raw.sa0.y, raw.sa0.z, raw.sa0.w,
        raw.sa1.x, raw.sa1.y, raw.sa1.z,
    );
    var alloc_arr = array<f32, 7>(
        p.alloc0.x, p.alloc0.y, p.alloc0.z, p.alloc0.w,
        p.alloc1.x, p.alloc1.y, p.alloc1.z,
    );
    let sa_sum = raw.sa0.x + raw.sa0.y + raw.sa0.z + raw.sa0.w
        + raw.sa1.x + raw.sa1.y + raw.sa1.z;
    let delta_p = params.lane_param.x;
    var sa: array<vec4<f32>, 7>;
    var av_d: f32 = 0.0;
    for (var c: u32 = 0u; c < 7u; c = c + 1u) {
        let s_eff = select(raw.v0.x * alloc_arr[c], sa_raw[c], sa_sum > 0.0);
        let d_c = lane_delta_weight(VA_LANE_DELTA, delta_p, c) * s_eff;
        av_d = av_d + d_c;
        sa[c] = vec4<f32>(sa_raw[c], d_c, 0.0, 0.0);
    }
    return DualVaState(
        sa,
        vec4<f32>(raw.v0.x, av_d, 0.0, 0.0),
        d_const(raw.v0.y),
        d_const(raw.v0.z),
        d_const(raw.v0.w),
        d_const(raw.v1.x),
        d_const(raw.v1.y),
        d_const(raw.v1.z),
        d_const(raw.v1.w),
        raw.u0,
    );
}

fn build_dual_returns_canonical(r0: vec4<f32>, r1: vec4<f32>, r_rf: f32, d_rf: f32) -> array<vec4<f32>, 7> {
    if (params.lane_param.y == 1u && d_rf != 0.0) {
        return array<vec4<f32>, 7>(
            vec4<f32>(r0.x, 0.0, gbm_rho_drift_tangent(0u, r0.x, r0.x, r0.y, r_rf), 0.0),
            vec4<f32>(r0.y, 0.0, gbm_rho_drift_tangent(1u, r0.y, r0.x, r0.y, r_rf), 0.0),
            vec4<f32>(r0.z, 0.0, gbm_rho_drift_tangent(2u, r0.z, r0.x, r0.y, r_rf), 0.0),
            vec4<f32>(r0.w, 0.0, gbm_rho_drift_tangent(3u, r0.w, r0.x, r0.y, r_rf), 0.0),
            vec4<f32>(r1.x, 0.0, gbm_rho_drift_tangent(4u, r1.x, r0.x, r0.y, r_rf), 0.0),
            vec4<f32>(r1.y, 0.0, gbm_rho_drift_tangent(5u, r1.y, r0.x, r0.y, r_rf), 0.0),
            vec4<f32>(r1.z, 0.0, gbm_rho_drift_tangent(6u, r1.z, r0.x, r0.y, r_rf), 0.0),
        );
    }
    return array<vec4<f32>, 7>(
        d_const(r0.x),
        d_const(r0.y),
        d_const(r0.z),
        d_const(r0.w),
        d_const(r1.x),
        d_const(r1.y),
        d_const(r1.z),
    );
}

fn build_dual_seeds(p: VaGpuPolicy, pmeta: VaGreeksPolicyMeta) -> DualSeeds {
    let gmdb_elected = ((p.cfg0.x >> 16u) & 1u) != 0u && p.contract1.y > 0.0;
    let lb_elected = ((p.cfg0.x >> 12u) & 0xFu) != 0u && p.lb0.x > 0.0;
    let k = params.lane_kind;
    let pr = params.lane_param;
    return DualSeeds(
        vec4<f32>(
            p.contract0.x,
            lane_fee_me_d(k.x, pr.x),
            lane_fee_me_d(k.y, pr.y),
            lane_fee_me_d(k.z, pr.z),
        ),
        vec4<f32>(
            p.contract1.y,
            lane_fee_rider_d(k.x, pr.x, gmdb_elected),
            lane_fee_rider_d(k.y, pr.y, gmdb_elected),
            lane_fee_rider_d(k.z, pr.z, gmdb_elected),
        ),
        vec4<f32>(
            p.lb0.x,
            lane_fee_rider_d(k.x, pr.x, lb_elected),
            lane_fee_rider_d(k.y, pr.y, lb_elected),
            lane_fee_rider_d(k.z, pr.z, lb_elected),
        ),
        vec4<f32>(
            p.lb1.x,
            lane_gmib_pv_d(k.x, pmeta.d_gmib_pv_factor_dr, pmeta.d_gmib_pv_factor_dmort),
            lane_gmib_pv_d(k.y, pmeta.d_gmib_pv_factor_dr, pmeta.d_gmib_pv_factor_dmort),
            lane_gmib_pv_d(k.z, pmeta.d_gmib_pv_factor_dr, pmeta.d_gmib_pv_factor_dmort),
        ),
        vec4<f32>(
            p.lb0.w,
            lane_mort_seed_d(k.x, pmeta.d_gmib_rg_dmort),
            lane_mort_seed_d(k.y, pmeta.d_gmib_rg_dmort),
            lane_mort_seed_d(k.z, pmeta.d_gmib_rg_dmort),
        ),
    );
}

fn seed_dual_state(raw: VaPathState, p: VaGpuPolicy) -> DualVaState {
    var sa_raw = array<f32, 7>(
        raw.sa0.x, raw.sa0.y, raw.sa0.z, raw.sa0.w,
        raw.sa1.x, raw.sa1.y, raw.sa1.z,
    );
    var alloc_arr = array<f32, 7>(
        p.alloc0.x, p.alloc0.y, p.alloc0.z, p.alloc0.w,
        p.alloc1.x, p.alloc1.y, p.alloc1.z,
    );
    let sa_sum = raw.sa0.x + raw.sa0.y + raw.sa0.z + raw.sa0.w
        + raw.sa1.x + raw.sa1.y + raw.sa1.z;
    let k = params.lane_kind;
    let pr = params.lane_param;
    var sa: array<vec4<f32>, 7>;
    var av_d0: f32 = 0.0;
    var av_d1: f32 = 0.0;
    var av_d2: f32 = 0.0;
    for (var c: u32 = 0u; c < 7u; c = c + 1u) {
        let s_eff = select(raw.v0.x * alloc_arr[c], sa_raw[c], sa_sum > 0.0);
        let d0 = lane_delta_weight(k.x, pr.x, c) * s_eff;
        let d1 = lane_delta_weight(k.y, pr.y, c) * s_eff;
        let d2 = lane_delta_weight(k.z, pr.z, c) * s_eff;
        av_d0 = av_d0 + d0;
        av_d1 = av_d1 + d1;
        av_d2 = av_d2 + d2;
        sa[c] = vec4<f32>(sa_raw[c], d0, d1, d2);
    }
    return DualVaState(
        sa,
        vec4<f32>(raw.v0.x, av_d0, av_d1, av_d2),
        d_const(raw.v0.y),
        d_const(raw.v0.z),
        d_const(raw.v0.w),
        d_const(raw.v1.x),
        d_const(raw.v1.y),
        d_const(raw.v1.z),
        d_const(raw.v1.w),
        raw.u0,
    );
}

fn build_dual_returns(
    r0: vec4<f32>,
    r1: vec4<f32>,
    r_rf: f32,
    d_rf: f32,
    has_gbm: bool,
    has_vega: bool,
    r_idx: u32,
    slot_stride: u32,
) -> array<vec4<f32>, 7> {
    var out = array<vec4<f32>, 7>(
        d_const(r0.x),
        d_const(r0.y),
        d_const(r0.z),
        d_const(r0.w),
        d_const(r1.x),
        d_const(r1.y),
        d_const(r1.z),
    );
    let k = params.lane_kind;
    let pr = params.lane_param;
    if (has_gbm && d_rf != 0.0) {
        let mask = vec3<f32>(
            lane_gbm_mask(k.x, pr.x),
            lane_gbm_mask(k.y, pr.y),
            lane_gbm_mask(k.z, pr.z),
        );
        out[0] = vec4<f32>(r0.x, gbm_rho_drift_tangent(0u, r0.x, r0.x, r0.y, r_rf) * mask);
        out[1] = vec4<f32>(r0.y, gbm_rho_drift_tangent(1u, r0.y, r0.x, r0.y, r_rf) * mask);
        out[2] = vec4<f32>(r0.z, gbm_rho_drift_tangent(2u, r0.z, r0.x, r0.y, r_rf) * mask);
        out[3] = vec4<f32>(r0.w, gbm_rho_drift_tangent(3u, r0.w, r0.x, r0.y, r_rf) * mask);
        out[4] = vec4<f32>(r1.x, gbm_rho_drift_tangent(4u, r1.x, r0.x, r0.y, r_rf) * mask);
        out[5] = vec4<f32>(r1.y, gbm_rho_drift_tangent(5u, r1.y, r0.x, r0.y, r_rf) * mask);
        out[6] = vec4<f32>(r1.z, gbm_rho_drift_tangent(6u, r1.z, r0.x, r0.y, r_rf) * mask);
    }
    if (has_vega) {
        if (k.x == VA_LANE_VEGA) {
            let v0 = ret_tangents_buf[pr.x * slot_stride + r_idx];
            let v1 = ret_tangents_buf[pr.x * slot_stride + r_idx + 1u];
            out[0].y = v0.x;
            out[1].y = v0.y;
            out[2].y = v0.z;
            out[3].y = v0.w;
            out[4].y = v1.x;
            out[5].y = v1.y;
            out[6].y = v1.z;
        }
        if (k.y == VA_LANE_VEGA) {
            let v0 = ret_tangents_buf[pr.y * slot_stride + r_idx];
            let v1 = ret_tangents_buf[pr.y * slot_stride + r_idx + 1u];
            out[0].z = v0.x;
            out[1].z = v0.y;
            out[2].z = v0.z;
            out[3].z = v0.w;
            out[4].z = v1.x;
            out[5].z = v1.y;
            out[6].z = v1.z;
        }
        if (k.z == VA_LANE_VEGA) {
            let v0 = ret_tangents_buf[pr.z * slot_stride + r_idx];
            let v1 = ret_tangents_buf[pr.z * slot_stride + r_idx + 1u];
            out[0].w = v0.x;
            out[1].w = v0.y;
            out[2].w = v0.z;
            out[3].w = v0.w;
            out[4].w = v1.x;
            out[5].w = v1.y;
            out[6].w = v1.z;
        }
    }
    return out;
}

fn seed_decrement_dual(raw: f32, target_kind: u32) -> vec4<f32> {
    let k = params.lane_kind;
    let deriv = monthly_decrement_mult_deriv(raw);
    return vec4<f32>(
        raw,
        select(0.0, deriv, k.x == target_kind),
        select(0.0, deriv, k.y == target_kind),
        select(0.0, deriv, k.z == target_kind),
    );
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

fn freq_per_year(freq: u32) -> vec4<f32> {
    if ((freq == 0u)) {
        return d_const(12.0);
    }
    if ((freq == 1u)) {
        return d_const(4.0);
    }
    return d_const(1.0);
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

fn sc_rate_for_year(p: VaGpuPolicy, year: u32) -> vec4<f32> {
    return select(select(select(select(select(select(select(select(d_const(0.0), d_const(p.sc1.w), (year == 8u)), d_const(p.sc1.z), (year == 7u)), d_const(p.sc1.y), (year == 6u)), d_const(p.sc1.x), (year == 5u)), d_const(p.sc0.w), (year == 4u)), d_const(p.sc0.z), (year == 3u)), d_const(p.sc0.y), (year == 2u)), d_const(p.sc0.x), (year == 1u));
}

fn apply_growth(kind: u32, step_freq: u32, stop_age: u32, stop_on_wd: bool, rate: vec4<f32>, cap_mult: vec4<f32>, base: vec4<f32>, av: vec4<f32>, initial_base: vec4<f32>, month: u32, anniversary: bool, attained_age: u32, has_withdrawn: bool) -> vec4<f32> {
    if (((month <= 1u) || (kind == 0u))) {
        return base;
    }
    let stopped_age = ((stop_age > 0u) && (attained_age >= stop_age));
    if ((kind == 1u)) {
        if (((!(anniversary) || ((base).x <= (d_const(0.0)).x)) || (stopped_age || (stop_on_wd && has_withdrawn)))) {
            return base;
        }
        var next_b: vec4<f32> = d_mul(base, (d_const(1.0) + rate));
        if ((((cap_mult).x > (d_const(0.0)).x) && ((initial_base).x > (d_const(0.0)).x))) {
            next_b = d_min(next_b, d_mul(initial_base, cap_mult));
        }
        return d_max(next_b, base);
    }
    if ((kind == 2u)) {
        if ((!(freq_falls_due(step_freq, month)) || stopped_age)) {
            return base;
        }
        return d_max(base, av);
    }
    if (!(anniversary)) {
        return base;
    }
    var ru: vec4<f32> = base;
    if (((((base).x > (d_const(0.0)).x) && !(stopped_age)) && !((stop_on_wd && has_withdrawn)))) {
        ru = d_mul(base, (d_const(1.0) + rate));
        if ((((cap_mult).x > (d_const(0.0)).x) && ((initial_base).x > (d_const(0.0)).x))) {
            ru = d_min(ru, d_mul(initial_base, cap_mult));
        }
        ru = d_max(ru, base);
    }
    if (stopped_age) {
        return ru;
    }
    return d_max(ru, av);
}

fn step_va_month_dual(
    in_state: DualVaState,
    p: VaGpuPolicy,
    seeds: DualSeeds,
    in_ret: array<vec4<f32>, 7>,
    q_m: vec4<f32>,
    w_m_base: vec4<f32>,
) -> DualStepOutcome {
    var st = in_state;
    var flags = st.u0.w;
    let bom = st.inforce;
    if (!va_state_is_live(flags, bom.x)) {
        st.u0.w = flags | FLAG_RETIRED;
        st.inforce = vec4<f32>(0.0);
        return DualStepOutcome(st, vec4<f32>(0.0), vec4<f32>(0.0), vec4<f32>(0.0), vec4<f32>(0.0));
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

    var alloc_arr = array<f32, 7>(
        p.alloc0.x, p.alloc0.y, p.alloc0.z, p.alloc0.w,
        p.alloc1.x, p.alloc1.y, p.alloc1.z,
    );
    var exp_arr = array<f32, 7>(
        p.exp_factor0.x, p.exp_factor0.y, p.exp_factor0.z, p.exp_factor0.w,
        p.exp_factor1.x, p.exp_factor1.y, p.exp_factor1.z,
    );
    var ret_arr = in_ret;

    var sa = st.sa;
    var av = st.av;
    var gmdb_base = st.gmdb_base;
    var lb_base = st.lb_base;
    var gmwb_bal_or_gawa = st.gmwb_bal_or_gawa;
    var free_wd_base = st.free_wd_base;
    var free_wd_rem = st.free_wd_rem;
    var gawa_rem_or_pay = st.gawa_rem_or_pay;
    var maturity_month = st.u0.z;

    // 0. Post-annuitization payout phase (`GmibLifeAnnuity`, IR-emitted).
    if ((flags & FLAG_ANNUITIZED) != 0u) {
        let am = (flags >> FLAG_ANNUITIZATION_MONTH_SHIFT);
        var gmib_pay: vec4<f32> = d_const(0.0);
        if (((month > am) && (((month - am) % 12u) == 0u))) {
            gmib_pay = gawa_rem_or_pay;
        }
        let eom = d_mul(bom, (d_const(1.0) - q_m));
        var next_inforce: vec4<f32> = eom;
        if (((eom).x <= (d_const(INFORCE_FLOOR)).x)) {
            next_inforce = d_const(0.0);
            flags = (flags | FLAG_RETIRED);
        }
        let guarantee_claims = d_mul(eom, gmib_pay);
        let rider_fees = d_const(0.0);
        let total_fees = d_const(0.0);
        let expenses = d_mul(bom, d_const(p.lb1.w));
        st.sa = sa;
        st.inforce = next_inforce;
        st.u0 = vec4<u32>(month + 1u, st.u0.y + 1u, maturity_month, flags);
        return DualStepOutcome(st, guarantee_claims, rider_fees, total_fees, expenses);
    }

    let was_depleted = (flags & FLAG_DEPLETED) != 0u;
    let has_wd = (flags & FLAG_HAS_WITHDRAWN) != 0u;
    var initial_gmdb = d_const(p.contract0.w);
    var initial_lb = d_const(p.contract1.x);

    // 1. Consideration (month 1 single premium).
    if (((month == 1u) && ((d_const(p.lb1.y)).x > (d_const(0.0)).x))) {
        let prem = d_const(p.lb1.y);
        av = (av + prem);
        for (var c: u32 = 0u; c < 7u; c = c + 1u) {
            sa[c] = sa[c] + prem * alloc_arr[c];
        }
        if (gmdb_elected) {
            gmdb_base = (gmdb_base + prem);
            if (((initial_gmdb).x <= (d_const(0.0)).x)) {
                initial_gmdb = gmdb_base;
            }
        }
        if ((lb_kind != 0u)) {
            lb_base = (lb_base + prem);
            if (((initial_lb).x <= (d_const(0.0)).x)) {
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
        free_wd_rem = d_mul(d_const(p.contract0.y), free_wd_base);
    }
    if ((anniversary && (lb_kind == 2u))) {
        gawa_rem_or_pay = gmwb_bal_or_gawa;
    }
    // 3. Benefit-base growth (GMDB & living benefits).
    if (gmdb_elected) {
        gmdb_base = apply_growth(gmdb_growth_kind, gmdb_step_freq, gmdb_stop_age, gmdb_stop_on_wd, d_const(p.contract1.z), d_const(p.contract1.w), gmdb_base, av, initial_gmdb, month, anniversary, attained_age, has_wd);
    }
    if (((lb_kind != 0u) && ((lb_kind != 3u) || (maturity_month > 0u)))) {
        let prev_lb = lb_base;
        lb_base = apply_growth(lb_growth_kind, lb_step_freq, lb_stop_age, lb_stop_on_wd, d_const(p.lb0.y), d_const(p.lb0.z), lb_base, av, initial_lb, month, anniversary, attained_age, has_wd);
        if ((((lb_kind == 1u) && !(has_wd)) && (((lb_base).x > (prev_lb).x) && ((gmwb_bal_or_gawa).x > (d_const(0.0)).x)))) {
            gmwb_bal_or_gawa = (gmwb_bal_or_gawa + (lb_base - prev_lb));
        }
        if (((lb_kind == 2u) && (has_wd && ((lb_base).x > (prev_lb).x)))) {
            gmwb_bal_or_gawa = d_mul(d_const(p.lb1.z), lb_base);
            if (anniversary) {
                gawa_rem_or_pay = gmwb_bal_or_gawa;
            }
        }
    }
    // 4. Withdrawal (default elective withdrawal when not GMWB/GLWB).
    let av_before_wd = av;
    var gmwb_shortfall: vec4<f32> = d_const(0.0);
    var w: vec4<f32> = d_const(0.0);
    var guaranteed: vec4<f32> = d_const(0.0);
    var excess: vec4<f32> = d_const(0.0);
    if (((lb_kind != 1u) && (lb_kind != 2u))) {
        let requested = d_mul(d_const(p.contract0.z), free_wd_rem);
        let wd = d_max(d_min(requested, av_before_wd), d_const(0.0));
        w = wd;
        excess = d_max((wd - free_wd_rem), d_const(0.0));
    }
    if ((lb_kind == 1u)) {
        let due_now = ((anniversary && (month > 1u)) && ((attained_age >= wd_start_age) && (((gmwb_bal_or_gawa).x > (d_const(0.001)).x) && ((lb_base).x > (d_const(0.0)).x))));
        if (due_now) {
            flags = (flags | FLAG_HAS_WITHDRAWN);
            let wag = d_mul(lb_base, seeds.wb_rate_or_gmib_rg);
            let wa = d_max(d_min(wag, gmwb_bal_or_gawa), d_const(0.0));
            gawa_rem_or_pay = wag;
            gmwb_bal_or_gawa = d_max((gmwb_bal_or_gawa - wa), d_const(0.0));
            if (((gmwb_bal_or_gawa).x < (d_const(0.001)).x)) {
                gmwb_bal_or_gawa = d_const(0.0);
                lb_base = d_const(0.0);
            }
            let from_av = d_max(d_min(wa, av_before_wd), d_const(0.0));
            gmwb_shortfall = d_max((wa - from_av), d_const(0.0));
            w = from_av;
            guaranteed = from_av;
        }
    }
    if ((lb_kind == 2u)) {
        let due = ((!(was_depleted) && anniversary) && ((attained_age >= wd_start_age) && ((lb_base).x > (d_const(0.0)).x)));
        if (due) {
            if ((((flags & FLAG_HAS_WITHDRAWN) == 0u) || ((gmwb_bal_or_gawa).x <= (d_const(0.0)).x))) {
                gmwb_bal_or_gawa = d_mul(d_const(p.lb1.z), lb_base);
                gawa_rem_or_pay = gmwb_bal_or_gawa;
                flags = (flags | FLAG_HAS_WITHDRAWN);
            }
            let wd = d_max(d_min(gawa_rem_or_pay, av_before_wd), d_const(0.0));
            w = wd;
            guaranteed = wd;
        }
    }
    let sc_rate = sc_rate_for_year(p, year);
    let wd_charge = d_mul(sc_rate, excess);
    av = (av - w);
    free_wd_rem = d_max((free_wd_rem - (w - guaranteed)), d_const(0.0));
    if ((gmdb_elected && ((av_before_wd).x > (d_const(0.0)).x))) {
        gmdb_base = d_mul(gmdb_base, (d_const(1.0) - d_div(w, av_before_wd)));
    }
    if ((lb_kind == 2u)) {
        let cv_pre = (av_before_wd - guaranteed);
        var factor: vec4<f32> = d_const(1.0);
        if ((((excess).x > (d_const(0.0)).x) && ((cv_pre).x > (d_const(0.0)).x))) {
            factor = d_max((d_const(1.0) - d_div(excess, cv_pre)), d_const(0.0));
        }
        lb_base = d_max(d_mul((lb_base - guaranteed), factor), d_const(0.0));
        gmwb_bal_or_gawa = d_mul(gmwb_bal_or_gawa, factor);
        gawa_rem_or_pay = d_max((gawa_rem_or_pay - guaranteed), d_const(0.0));
    }
    if ((((lb_kind >= 3u) && (lb_kind <= 6u)) && (((av_before_wd).x > (d_const(0.0)).x) && ((w).x > (d_const(0.0)).x)))) {
        lb_base = d_mul(lb_base, d_max((d_const(1.0) - d_div(w, av_before_wd)), d_const(0.0)));
    }
    // 5. Separate-account growth & contract charges.
    let av_before_growth = av;
    var av_after_fund: vec4<f32> = d_const(0.0);
    if (reb == 0u) {
        var factor = vec4<f32>(0.0);
        for (var c: u32 = 0u; c < 7u; c = c + 1u) {
            factor = factor + (d_const(1.0) + ret_arr[c]) * (alloc_arr[c] * exp_arr[c]);
        }
        av_after_fund = d_max(d_mul(av_before_growth, factor), vec4<f32>(0.0));
        for (var c: u32 = 0u; c < 7u; c = c + 1u) {
            sa[c] = av_after_fund * alloc_arr[c];
        }
    } else {
        let s_sum = sum_sa_dual(sa);
        if (rebalancing_falls_due(reb, month) || s_sum.x <= 0.0) {
            for (var c: u32 = 0u; c < 7u; c = c + 1u) {
                sa[c] = av_before_growth * alloc_arr[c];
            }
        } else {
            let k = d_div(av_before_growth, s_sum);
            for (var c: u32 = 0u; c < 7u; c = c + 1u) {
                sa[c] = d_mul(sa[c], k);
            }
        }
        var grown_sum = vec4<f32>(0.0);
        for (var c: u32 = 0u; c < 7u; c = c + 1u) {
            sa[c] = d_max(d_mul(sa[c], (d_const(1.0) + ret_arr[c]) * exp_arr[c]), vec4<f32>(0.0));
            grown_sum = grown_sum + sa[c];
        }
        av_after_fund = d_max(grown_sum, vec4<f32>(0.0));
    }
    let charge_factor = (d_const(1.0) - seeds.me_plus_admin_monthly);
    let av_after_charges = d_max(d_mul(av_after_fund, charge_factor), d_const(0.0));
    let contract_charges = (av_after_fund - av_after_charges);
    av = av_after_charges;
    // 6. Rider fees.
    var gmdb_fee: vec4<f32> = d_const(0.0);
    var lb_fee_active: bool = false;
    var lb_fee: vec4<f32> = d_const(0.0);
    if (((gmdb_elected && ((seeds.gmdb_fee_rate).x > (d_const(0.0)).x)) && freq_falls_due(gmdb_fee_freq, month))) {
        let base = select(gmdb_base, av, (gmdb_fee_basis == 1u));
        gmdb_fee = d_min(d_mul(d_div(seeds.gmdb_fee_rate, freq_per_year(gmdb_fee_freq)), base), av);
        av = (av - gmdb_fee);
    }
    if ((lb_kind == 1u)) {
        lb_fee_active = (((flags & FLAG_DEPLETED) == 0u) && (((lb_base).x > (d_const(0.0)).x) || ((gmwb_bal_or_gawa).x > (d_const(0.0)).x)));
    }
    if ((lb_kind == 2u)) {
        lb_fee_active = (((flags & FLAG_DEPLETED) == 0u) && ((lb_base).x > (d_const(0.0)).x));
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
    if (((lb_fee_active && ((seeds.lb_fee_rate).x > (d_const(0.0)).x)) && freq_falls_due(lb_fee_freq, month))) {
        let base = select(lb_base, av, (lb_fee_basis == 1u));
        lb_fee = d_min(d_mul(d_div(seeds.lb_fee_rate, freq_per_year(lb_fee_freq)), base), av);
        av = (av - lb_fee);
    }
    // 7. Depletion & GLWB/GMWB insurer payment.
    var glwb_payment: vec4<f32> = d_const(0.0);
    if (((lb_kind == 1u) && (((flags & FLAG_DEPLETED) == 0u) && ((av).x <= (d_const(AV_DEPLETION_THRESHOLD)).x)))) {
        flags = (flags | FLAG_DEPLETED);
    }
    if ((lb_kind == 1u)) {
        glwb_payment = gmwb_shortfall;
    }
    if (((lb_kind == 2u) && (((flags & FLAG_DEPLETED) == 0u) && ((av).x <= (d_const(AV_DEPLETION_THRESHOLD)).x)))) {
        flags = (flags | FLAG_DEPLETED);
    }
    if (((lb_kind == 2u) && (was_depleted && anniversary))) {
        if ((issue_age >= for_life_min_age)) {
            glwb_payment = gmwb_bal_or_gawa;
        } else {
            let pay = d_min(gmwb_bal_or_gawa, lb_base);
            lb_base = d_max((lb_base - pay), d_const(0.0));
            glwb_payment = pay;
        }
    }
    // Rescale subaccounts after charges & fees.
    if (reb != 0u) {
        let s_sum_r = sum_sa_dual(sa);
        if (s_sum_r.x > 0.0) {
            let k_r = d_div(av, s_sum_r);
            for (var c: u32 = 0u; c < 7u; c = c + 1u) {
                sa[c] = d_mul(sa[c], k_r);
            }
        }
    } else {
        for (var c: u32 = 0u; c < 7u; c = c + 1u) {
            sa[c] = av * alloc_arr[c];
        }
    }
    // 8. GMAB maturity event.
    var gmab_topup: vec4<f32> = d_const(0.0);
    let at_maturity = ((maturity_month > 0u) && (month >= maturity_month));
    if ((at_maturity && (lb_kind == 3u))) {
        if (((av).x < (lb_base).x)) {
            gmab_topup = (lb_base - av);
            av = lb_base;
            let s_sum_r = sum_sa_dual(sa);
            if (s_sum_r.x > 0.0001) {
                let k_r = d_div(av, s_sum_r);
                for (var c: u32 = 0u; c < 7u; c = c + 1u) {
                    sa[c] = d_mul(sa[c], k_r);
                }
            } else {
                for (var c: u32 = 0u; c < 7u; c = c + 1u) {
                    sa[c] = av * alloc_arr[c];
                }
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
    var death_benefit: vec4<f32> = av;
    if ((is_depleted && (lb_kind != 1u))) {
        death_benefit = d_const(0.0);
    } else {
        if (gmdb_elected) {
            death_benefit = d_max(av, gmdb_base);
        }
    }
    let surrender_charge = d_mul(sc_rate, d_max((av - free_wd_rem), d_const(0.0)));
    let av_pre_mat = av;
    // 10. Maturity / annuitization / exhaustion.
    var maturity_benefit: vec4<f32> = d_const(0.0);
    var gmib_payment: vec4<f32> = d_const(0.0);
    var glwb_maturity_payment: vec4<f32> = d_const(0.0);
    var retire_after: bool = false;
    var maturity_handled: bool = false;
    if ((at_maturity && (lb_kind == 1u))) {
        glwb_maturity_payment = d_max((gmwb_bal_or_gawa - av), d_const(0.0));
        maturity_benefit = av;
        gmwb_bal_or_gawa = d_const(0.0);
        lb_base = d_const(0.0);
        retire_after = true;
        maturity_handled = true;
    }
    if ((at_maturity && (lb_kind == 4u))) {
        maturity_benefit = d_max(av, lb_base);
        retire_after = true;
        maturity_handled = true;
    }
    if ((at_maturity && (lb_kind == 5u))) {
        let v_ib = d_mul(lb_base, seeds.gmib_pv_factor);
        gmib_payment = d_max((v_ib - av), d_const(0.0));
        maturity_benefit = av;
        retire_after = true;
        maturity_handled = true;
    }
    if ((at_maturity && (lb_kind == 6u))) {
        let v_ib = d_mul(lb_base, seeds.gmib_pv_factor);
        if (((v_ib).x > (av).x)) {
            let annual_pay = d_mul(lb_base, seeds.wb_rate_or_gmib_rg);
            flags = ((flags | FLAG_ANNUITIZED) | ((month & 65535u) << FLAG_ANNUITIZATION_MONTH_SHIFT));
            gawa_rem_or_pay = annual_pay;
            av = d_const(0.0);
            for (var c: u32 = 0u; c < 7u; c = c + 1u) {
                sa[c] = vec4<f32>(0.0);
            }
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
            guarantee_owed = ((gmwb_bal_or_gawa).x > (d_const(0.001)).x);
        } else {
            if ((lb_kind == 2u)) {
                guarantee_owed = (is_depleted && ((issue_age >= for_life_min_age) || ((lb_base).x > (d_const(0.0)).x)));
            }
        }
        let lb_active_base = select(lb_base, d_const(0.0), ((lb_kind == 3u) && (maturity_month == 0u)));
        if (((((av).x <= (d_const(0.0)).x) && ((gmdb_base).x <= (d_const(0.0)).x)) && (((lb_active_base).x <= (d_const(0.0)).x) && !(guarantee_owed)))) {
            retire_after = true;
        }
    }
    // 11. Decrements (deaths first, then lapses).
    let deaths = d_mul(bom, q_m);
    let after_death = (bom - deaths);
    let lapses = d_mul(after_death, w_m_base);
    let eom = (after_death - lapses);
    // 12. Guarantee claims & fees.
    let db_excess = d_max((death_benefit - av_pre_mat), d_const(0.0));
    let mat_excess = d_max((maturity_benefit - av_pre_mat), d_const(0.0));
    let guarantee_claims = ((d_mul(deaths, db_excess) + d_mul(bom, (glwb_payment + gmab_topup))) + d_mul(eom, ((mat_excess + gmib_payment) + glwb_maturity_payment)));
    let rider_fees = d_mul(bom, (gmdb_fee + lb_fee));
    let total_fees = (d_mul(bom, ((contract_charges + gmdb_fee) + (lb_fee + wd_charge))) + d_mul(lapses, surrender_charge));
    let expenses = d_mul(bom, d_const(p.lb1.w));
    var next_inforce: vec4<f32> = eom;
    if ((retire_after || ((eom).x <= (d_const(INFORCE_FLOOR)).x))) {
        next_inforce = d_const(0.0);
        flags = (flags | FLAG_RETIRED);
    }

    st.sa = sa;
    st.av = av;
    st.gmdb_base = gmdb_base;
    st.lb_base = lb_base;
    st.gmwb_bal_or_gawa = gmwb_bal_or_gawa;
    st.free_wd_base = free_wd_base;
    st.free_wd_rem = free_wd_rem;
    st.gawa_rem_or_pay = gawa_rem_or_pay;
    st.inforce = next_inforce;
    st.u0 = vec4<u32>(month + 1u, st.u0.y + 1u, maturity_month, flags);

    return DualStepOutcome(st, guarantee_claims, rider_fees, total_fees, expenses);
}

/// Entry point `va_greeks_inner_sp`: evaluate batched `(policy, inner_scenario, switch_point)`
/// forward-mode AD continuations and tree-reduce 256 policies per workgroup
/// into `rpart: array<vec4<f32>>` (`[primal, d_lane0, d_lane1, d_lane2]`).
///
/// Dispatch grid: `(num_p_groups, num_scenarios, batch_sp_count)`.
@compute @workgroup_size(256)
fn va_greeks_inner_sp(
    @builtin(local_invocation_id) lid: vec3<u32>,
    @builtin(workgroup_id) wg_id: vec3<u32>,
) {
    let li = lid.x;
    let p_grp = wg_id.x;
    let n = wg_id.y;
    let sp_local = wg_id.z;
    let i = p_grp * 256u + li;
    let has_rf = params.has_rf != 0u;

    if (params.metric == 2u) {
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
        var seeds: DualSeeds;
        var st: DualVaState;
        var active_rate_months: f32 = 0.0;
        if (i < params.num_policies && n < params.num_scenarios) {
            p = policies[i];
            horizon = min((p.cfg0.z >> 20u) & 0xFFFu, params.max_inner_months);
            if (sp < horizon) {
                let raw_st = snaps[slot * params.num_policies + i];
                if (va_state_is_live(raw_st.u0.w, raw_st.v1.w)) {
                    pol_live = true;
                    mort_cell = p.cfg0.w & 0xFFFFu;
                    lapse_cell = (p.cfg0.w >> 16u) & 0xFFFFu;
                    let pmeta = policy_meta[i];
                    seeds = build_dual_seeds_canonical(p, pmeta);
                    st = seed_dual_state_canonical(raw_st, p);
                }
            }
        }

        let base_out = ((sp_local * params.num_scenarios + n) * params.num_p_groups + p_grp)
            * params.max_inner_months;

        for (var t: u32 = 0u; t < params.max_inner_months; t = t + 1u) {
            var month_pv4 = vec4<f32>(0.0);
            if (pol_live && t >= sp && t < horizon) {
                if (va_state_is_live(st.u0.w, st.inforce.x)) {
                    let q_m = d_const(lookup_q(mort_cell, st.u0.x));
                    let w_m = d_const(lookup_w(lapse_cell, st.u0.x));
                    let r_idx = 2u * (rn_off + t);
                    let r_rf = select(0.0, tables_buf[params.rf_offset + rn_off + t], has_rf);
                    let d_rf = select(1.0, select(0.0, 1.0, r_rf > VA_RF_CLAMP_MIN && r_rf < VA_RF_CLAMP_MAX), has_rf);
                    active_rate_months = active_rate_months + d_rf;
                    let ret_arr = build_dual_returns_canonical(returns_buf[r_idx], returns_buf[r_idx + 1u], r_rf, d_rf);
                    let out = step_va_month_dual(st, p, seeds, ret_arr, q_m, w_m);
                    st = out.state;
                    let disc_val = tables_buf[d_off + t + 1u] * inv_d_sp;
                    let disc = vec4<f32>(disc_val, 0.0, -(active_rate_months / 12.0) * disc_val, 0.0);
                    month_pv4 = d_mul((out.guarantee_claims + out.expenses - out.total_fees), disc);
                } else {
                    pol_live = false;
                }
            }
            shared_pv4[li] = month_pv4;
            workgroupBarrier();
            if (li < 128u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 128u]; }
            workgroupBarrier();
            if (li < 64u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 64u]; }
            workgroupBarrier();
            if (li < 32u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 32u]; }
            workgroupBarrier();
            if (li < 16u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 16u]; }
            workgroupBarrier();
            if (li < 8u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 8u]; }
            workgroupBarrier();
            if (li < 4u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 4u]; }
            workgroupBarrier();
            if (li < 2u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 2u]; }
            workgroupBarrier();
            if (li == 0u && n < params.num_scenarios) {
                rpart[base_out + t] = shared_pv4[0u] + shared_pv4[1u];
            }
            workgroupBarrier();
        }
        return;
    }

    var pv_val = vec4<f32>(0.0);
    if (i < params.num_policies && n < params.num_scenarios) {
        let slot = params.sp_slot_start + sp_local;
        let sp = sp_map[params.sp_list_offset + slot];
        let p = policies[i];
        let horizon = min((p.cfg0.z >> 20u) & 0xFFFu, params.max_inner_months);
        if (sp < horizon) {
            let raw_st = snaps[slot * params.num_policies + i];
            if (va_state_is_live(raw_st.u0.w, raw_st.v1.w)) {
                let mort_cell = p.cfg0.w & 0xFFFFu;
                let lapse_cell = (p.cfg0.w >> 16u) & 0xFFFFu;
                let rn_off = n * params.max_inner_months;
                let disc_stride = params.max_inner_months + 1u;
                let d_off = params.disc_offset + n * disc_stride;
                let inv_d_sp = 1.0 / tables_buf[d_off + sp];
                let pmeta = policy_meta[i];
                let seeds = build_dual_seeds_canonical(p, pmeta);
                var st = seed_dual_state_canonical(raw_st, p);
                var active_rate_months: f32 = 0.0;

                var pv = vec4<f32>(0.0);
                for (var t: u32 = sp; t < horizon; t = t + 1u) {
                    if (!va_state_is_live(st.u0.w, st.inforce.x)) {
                        break;
                    }
                    let q_m = d_const(lookup_q(mort_cell, st.u0.x));
                    let w_m = d_const(lookup_w(lapse_cell, st.u0.x));
                    let r_idx = 2u * (rn_off + t);
                    let r_rf = select(0.0, tables_buf[params.rf_offset + rn_off + t], has_rf);
                    let d_rf = select(1.0, select(0.0, 1.0, r_rf > VA_RF_CLAMP_MIN && r_rf < VA_RF_CLAMP_MAX), has_rf);
                    active_rate_months = active_rate_months + d_rf;
                    let ret_arr = build_dual_returns_canonical(returns_buf[r_idx], returns_buf[r_idx + 1u], r_rf, d_rf);
                    let out = step_va_month_dual(st, p, seeds, ret_arr, q_m, w_m);
                    st = out.state;
                    let disc_val = tables_buf[d_off + t + 1u] * inv_d_sp;
                    let disc = vec4<f32>(disc_val, 0.0, -(active_rate_months / 12.0) * disc_val, 0.0);
                    if (params.metric == 0u) {
                        pv = pv + d_mul(out.guarantee_claims, disc);
                    } else {
                        pv = pv + d_mul((out.guarantee_claims - out.rider_fees), disc);
                    }
                }
                pv_val = pv;
            }
        }
    }

    // 256-wide workgroup tree reduction in shared memory (uniform barriers).
    shared_pv4[li] = pv_val;
    workgroupBarrier();
    if (li < 128u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 128u]; }
    workgroupBarrier();
    if (li < 64u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 64u]; }
    workgroupBarrier();
    if (li < 32u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 32u]; }
    workgroupBarrier();
    if (li < 16u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 16u]; }
    workgroupBarrier();
    if (li < 8u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 8u]; }
    workgroupBarrier();
    if (li < 4u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 4u]; }
    workgroupBarrier();
    if (li < 2u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 2u]; }
    workgroupBarrier();
    if (li == 0u) {
        let out_idx = (sp_local * params.num_scenarios + n) * params.num_p_groups + p_grp;
        rpart[out_idx] = shared_pv4[0u] + shared_pv4[1u];
    }
}

/// Entry point `va_greeks_inner_sp_chunk`: evaluate batched `(policy, inner_scenario, switch_point)`
/// forward-mode AD continuations and tree-reduce 256 policies per workgroup
/// into `rpart: array<vec4<f32>>` (`[primal, d_lane0, d_lane1, d_lane2]`).
///
/// Dispatch grid: `(num_p_groups, num_scenarios, batch_sp_count)`.
@compute @workgroup_size(256)
fn va_greeks_inner_sp_chunk(
    @builtin(local_invocation_id) lid: vec3<u32>,
    @builtin(workgroup_id) wg_id: vec3<u32>,
) {
    let li = lid.x;
    let p_grp = wg_id.x;
    let n = wg_id.y;
    let sp_local = wg_id.z;
    let i = p_grp * 256u + li;
    let has_rf = params.has_rf != 0u;
    let lk = params.lane_kind;
    let lp = params.lane_param;
    let has_mort = (lk.x == VA_LANE_MORTALITY || lk.y == VA_LANE_MORTALITY || lk.z == VA_LANE_MORTALITY);
    let has_lapse = (lk.x == VA_LANE_LAPSE || lk.y == VA_LANE_LAPSE || lk.z == VA_LANE_LAPSE);
    let has_gbm = (lk.x == VA_LANE_RHO && lp.x == 1u)
        || (lk.y == VA_LANE_RHO && lp.y == 1u)
        || (lk.z == VA_LANE_RHO && lp.z == 1u);
    let has_vega = (lk.x == VA_LANE_VEGA || lk.y == VA_LANE_VEGA || lk.z == VA_LANE_VEGA);
    let vega_slot_stride = 2u * params.num_scenarios * params.max_inner_months;
    let rho_mask = vec3<f32>(
        select(0.0, 1.0, lk.x == VA_LANE_RHO),
        select(0.0, 1.0, lk.y == VA_LANE_RHO),
        select(0.0, 1.0, lk.z == VA_LANE_RHO),
    );

    if (params.metric == 2u) {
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
        var seeds: DualSeeds;
        var st: DualVaState;
        var active_rate_months: f32 = 0.0;
        if (i < params.num_policies && n < params.num_scenarios) {
            p = policies[i];
            horizon = min((p.cfg0.z >> 20u) & 0xFFFu, params.max_inner_months);
            if (sp < horizon) {
                let raw_st = snaps[slot * params.num_policies + i];
                if (va_state_is_live(raw_st.u0.w, raw_st.v1.w)) {
                    pol_live = true;
                    mort_cell = p.cfg0.w & 0xFFFFu;
                    lapse_cell = (p.cfg0.w >> 16u) & 0xFFFFu;
                    let pmeta = policy_meta[i];
                    seeds = build_dual_seeds(p, pmeta);
                    st = seed_dual_state(raw_st, p);
                }
            }
        }

        let base_out = ((sp_local * params.num_scenarios + n) * params.num_p_groups + p_grp)
            * params.max_inner_months;

        for (var t: u32 = 0u; t < params.max_inner_months; t = t + 1u) {
            var month_pv4 = vec4<f32>(0.0);
            if (pol_live && t >= sp && t < horizon) {
                if (va_state_is_live(st.u0.w, st.inforce.x)) {
                    let q_raw = lookup_q(mort_cell, st.u0.x);
                    let w_raw = lookup_w(lapse_cell, st.u0.x);
                    var q_m = d_const(q_raw);
                    if (has_mort) { q_m = seed_decrement_dual(q_raw, VA_LANE_MORTALITY); }
                    var w_m = d_const(w_raw);
                    if (has_lapse) { w_m = seed_decrement_dual(w_raw, VA_LANE_LAPSE); }
                    let r_idx = 2u * (rn_off + t);
                    let r_rf = select(0.0, tables_buf[params.rf_offset + rn_off + t], has_rf);
                    let d_rf = select(1.0, select(0.0, 1.0, r_rf > VA_RF_CLAMP_MIN && r_rf < VA_RF_CLAMP_MAX), has_rf);
                    active_rate_months = active_rate_months + d_rf;
                    let ret_arr = build_dual_returns(returns_buf[r_idx], returns_buf[r_idx + 1u], r_rf, d_rf, has_gbm, has_vega, r_idx, vega_slot_stride);
                    let out = step_va_month_dual(st, p, seeds, ret_arr, q_m, w_m);
                    st = out.state;
                    let disc_val = tables_buf[d_off + t + 1u] * inv_d_sp;
                    let disc = vec4<f32>(disc_val, (-(active_rate_months / 12.0) * disc_val) * rho_mask);
                    month_pv4 = d_mul((out.guarantee_claims + out.expenses - out.total_fees), disc);
                } else {
                    pol_live = false;
                }
            }
            shared_pv4[li] = month_pv4;
            workgroupBarrier();
            if (li < 128u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 128u]; }
            workgroupBarrier();
            if (li < 64u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 64u]; }
            workgroupBarrier();
            if (li < 32u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 32u]; }
            workgroupBarrier();
            if (li < 16u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 16u]; }
            workgroupBarrier();
            if (li < 8u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 8u]; }
            workgroupBarrier();
            if (li < 4u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 4u]; }
            workgroupBarrier();
            if (li < 2u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 2u]; }
            workgroupBarrier();
            if (li == 0u && n < params.num_scenarios) {
                rpart[base_out + t] = shared_pv4[0u] + shared_pv4[1u];
            }
            workgroupBarrier();
        }
        return;
    }

    var pv_val = vec4<f32>(0.0);
    if (i < params.num_policies && n < params.num_scenarios) {
        let slot = params.sp_slot_start + sp_local;
        let sp = sp_map[params.sp_list_offset + slot];
        let p = policies[i];
        let horizon = min((p.cfg0.z >> 20u) & 0xFFFu, params.max_inner_months);
        if (sp < horizon) {
            let raw_st = snaps[slot * params.num_policies + i];
            if (va_state_is_live(raw_st.u0.w, raw_st.v1.w)) {
                let mort_cell = p.cfg0.w & 0xFFFFu;
                let lapse_cell = (p.cfg0.w >> 16u) & 0xFFFFu;
                let rn_off = n * params.max_inner_months;
                let disc_stride = params.max_inner_months + 1u;
                let d_off = params.disc_offset + n * disc_stride;
                let inv_d_sp = 1.0 / tables_buf[d_off + sp];
                let pmeta = policy_meta[i];
                let seeds = build_dual_seeds(p, pmeta);
                var st = seed_dual_state(raw_st, p);
                var active_rate_months: f32 = 0.0;

                var pv = vec4<f32>(0.0);
                for (var t: u32 = sp; t < horizon; t = t + 1u) {
                    if (!va_state_is_live(st.u0.w, st.inforce.x)) {
                        break;
                    }
                    let q_raw = lookup_q(mort_cell, st.u0.x);
                    let w_raw = lookup_w(lapse_cell, st.u0.x);
                    var q_m = d_const(q_raw);
                    if (has_mort) { q_m = seed_decrement_dual(q_raw, VA_LANE_MORTALITY); }
                    var w_m = d_const(w_raw);
                    if (has_lapse) { w_m = seed_decrement_dual(w_raw, VA_LANE_LAPSE); }
                    let r_idx = 2u * (rn_off + t);
                    let r_rf = select(0.0, tables_buf[params.rf_offset + rn_off + t], has_rf);
                    let d_rf = select(1.0, select(0.0, 1.0, r_rf > VA_RF_CLAMP_MIN && r_rf < VA_RF_CLAMP_MAX), has_rf);
                    active_rate_months = active_rate_months + d_rf;
                    let ret_arr = build_dual_returns(returns_buf[r_idx], returns_buf[r_idx + 1u], r_rf, d_rf, has_gbm, has_vega, r_idx, vega_slot_stride);
                    let out = step_va_month_dual(st, p, seeds, ret_arr, q_m, w_m);
                    st = out.state;
                    let disc_val = tables_buf[d_off + t + 1u] * inv_d_sp;
                    let disc = vec4<f32>(disc_val, (-(active_rate_months / 12.0) * disc_val) * rho_mask);
                    if (params.metric == 0u) {
                        pv = pv + d_mul(out.guarantee_claims, disc);
                    } else {
                        pv = pv + d_mul((out.guarantee_claims - out.rider_fees), disc);
                    }
                }
                pv_val = pv;
            }
        }
    }

    // 256-wide workgroup tree reduction in shared memory (uniform barriers).
    shared_pv4[li] = pv_val;
    workgroupBarrier();
    if (li < 128u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 128u]; }
    workgroupBarrier();
    if (li < 64u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 64u]; }
    workgroupBarrier();
    if (li < 32u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 32u]; }
    workgroupBarrier();
    if (li < 16u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 16u]; }
    workgroupBarrier();
    if (li < 8u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 8u]; }
    workgroupBarrier();
    if (li < 4u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 4u]; }
    workgroupBarrier();
    if (li < 2u) { shared_pv4[li] = shared_pv4[li] + shared_pv4[li + 2u]; }
    workgroupBarrier();
    if (li == 0u) {
        let out_idx = (sp_local * params.num_scenarios + n) * params.num_p_groups + p_grp;
        rpart[out_idx] = shared_pv4[0u] + shared_pv4[1u];
    }
}
