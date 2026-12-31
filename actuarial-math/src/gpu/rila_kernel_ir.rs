//! Single-source-of-truth RILA / NAIC ILVA (`KernelId::Rila`) kernel IR,
//! composable mechanic registry, static validator, and dual WGSL / Rust `f64`
//! emitters (Issue #446, D6).
//!
//! Emits BOTH:
//! - `actuarial-math/src/gpu/rila_inner_loop.wgsl` (zero-atomic 256-wide
//!   `var<workgroup>` shared-memory tree reduction + VRAM-only Neumaier
//!   compensation, matching `UlStandard` D5)
//! - `actuarial-math/src/gpu/generated_rila_kernel.rs` (`f64` host mirror
//!   `project_rila_pair_ncf_f64_into`)
//!
//! # Single-source boundary (E6 / #604)
//!
//! Both the monthly state machine (consideration, anniversary reset, index
//! evolution, term-end crediting, withdrawals, surrender charges, ROP death,
//! decrements, MGSV floor, and NCF emission) AND the closed-form Black-Scholes
//! / AG 54 Hypothetical Portfolio pricing helpers (`rila_erf`, `rila_norm_cdf`,
//! `rila_bs_call`, `rila_bs_put`, `rila_bs_binary_call`, `rila_credit_rate`,
//! `rila_derivative_proxy`, `rila_derivative_proxy_beta`,
//! `rila_ag54_interim_value`) are authored ONCE in IR and emitted into both
//! `rila_inner_loop.wgsl` (`f32`) and `generated_rila_kernel.rs` (`f64`),
//! verified against production [`crate::annuity::rila`] in unit tests and
//! `rila_iul_gpu_parity.rs`.
//!
//! Models all 4 RILA strategies (`BufferCap`, `FloorCap`, `BufferStep`,
//! `BufferEdge`), multi-year terms, Book AV + Model #805 MGSV floor, NAIC AG 54
//! Hypothetical Portfolio interim value (with dynamic `mvr_0`/`mvr_t`),
//! elective withdrawals, surrender charges, and ROP death benefit.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use rayon::prelude::*;

use super::aggregate::WORKGROUP_SIZE;
use super::ir::{
    CallContract, Expr, FinitenessContract, FloatWidth, HelperFn, IrType, IrValidationError,
    PolicyFieldCatalog, Stmt,
    builders::{
        abs_e, add, and, bit_and, call, const_f, const_u, div, eq, exp_e, f0, f1, ge, gt, le,
        let_s, lit_bool, lit_f, lit_u, ln_e, lt, max_e, min_e, mod_e, mul, ne, neg, not, or, pol,
        pow_e, ret_s, select_e, sqrt_e, sub, to_f, var, vec2_e,
    },
    emit_rust::{RustEmitHooks, emit_rust_helper_fn, emit_rust_stmts},
    emit_wgsl::{WgslEmitHooks, emit_wgsl_helper_fn, emit_wgsl_stmts},
    validate::{ValidationContext, validate_finiteness_contract, validate_stmts},
};
use super::mechanics::MechanicId;
use super::schema::RILA_GPU_POLICY_LAYOUT;
use crate::annuity::rila::{self, RilaStrategy};
use crate::annuity::{Crediting, DeferredAnnuitySpec, MGSV_PREMIUM_SHARE};
use crate::gpvad::AggregateCashFlows;
use crate::policy_month::PolicyClock;
use crate::policy_month::conventions::monthly_rate;
use crate::policy_month::deferred_annuity::{CreditState, DeferredAnnuityState};

/// RILA workgroup size (256-wide zero-atomic tree reduction, matching `UlStandard` D5).
pub const RILA_WORKGROUP_SIZE: u32 = WORKGROUP_SIZE;

/// Flag bits packed into `RilaGpuPolicy::u1[2]`.
pub const RILA_FLAG_STRATEGY_MASK: u32 = 0x3;
pub const RILA_FLAG_HAS_CAP: u32 = 1 << 2;
pub const RILA_FLAG_AG54_ACTIVE: u32 = 1 << 3;
pub const RILA_FLAG_ROP_ACTIVE: u32 = 1 << 4;
pub const RILA_FLAG_FLOOR_ACTIVE: u32 = 1 << 5;
pub const RILA_FLAG_HAS_TERM_START_MVR: u32 = 1 << 6;

/// Sentinel indicating no dynamic scenario MVR is supplied (fall back to `ag54.mvr`).
pub const RILA_MVR_ABSENT_SENTINEL: f32 = -2.0;

pub use super::generated_schema::{RilaGpuPolicy, RilaParams};

/// Full-precision `f64` counterpart to [`RilaGpuPolicy`] for host mirror & CPU reference.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RilaPolicyF64 {
    pub account_value: f64,
    pub term_start_av: f64,
    pub term_start_level: f64,
    pub current_index_level: f64,
    pub initial_beta: f64,
    pub term_start_mvr: f64,
    pub rop_base: f64,
    pub mgsv: f64,
    pub nonforfeiture_rate_monthly: f64,
    pub free_wd_base: f64,
    pub free_wd_remaining: f64,
    pub free_withdrawal_pct: f64,
    pub withdrawal_utilization: f64,
    pub single_premium: f64,
    pub weight: f64,
    pub cap_or_step_or_edge: f64,
    pub buffer_or_floor: f64,
    pub ag54_vol: f64,
    pub ag54_div_yield: f64,
    pub ag54_mvr_default: f64,
    pub ag54_kappa: f64,
    pub sc: [f64; 8],
    pub attained_age_months: u32,
    pub remaining_months: u32,
    pub policy_month: u32,
    pub term_months: u32,
    pub term_elapsed_months: u32,
    pub transfer_period_months: u32,
    pub flags: u32,
}

impl RilaPolicyF64 {
    pub fn to_gpu(&self) -> RilaGpuPolicy {
        RilaGpuPolicy {
            account_value: self.account_value as f32,
            term_start_av: self.term_start_av as f32,
            term_start_level: self.term_start_level as f32,
            current_index_level: self.current_index_level as f32,
            initial_beta: self.initial_beta as f32,
            term_start_mvr: self.term_start_mvr as f32,
            rop_base: self.rop_base as f32,
            mgsv: self.mgsv as f32,
            nonforfeiture_rate_monthly: self.nonforfeiture_rate_monthly as f32,
            free_wd_base: self.free_wd_base as f32,
            free_wd_remaining: self.free_wd_remaining as f32,
            free_withdrawal_pct: self.free_withdrawal_pct as f32,
            withdrawal_utilization: self.withdrawal_utilization as f32,
            single_premium: self.single_premium as f32,
            weight: self.weight as f32,
            cap_or_step_or_edge: self.cap_or_step_or_edge as f32,
            buffer_or_floor: self.buffer_or_floor as f32,
            ag54_vol: self.ag54_vol as f32,
            ag54_div_yield: self.ag54_div_yield as f32,
            ag54_mvr_default: self.ag54_mvr_default as f32,
            ag54_kappa: self.ag54_kappa as f32,
            _pad0: 0.0,
            _pad1: 0.0,
            _pad2: 0.0,
            sc0: [
                self.sc[0] as f32,
                self.sc[1] as f32,
                self.sc[2] as f32,
                self.sc[3] as f32,
            ],
            sc1: [
                self.sc[4] as f32,
                self.sc[5] as f32,
                self.sc[6] as f32,
                self.sc[7] as f32,
            ],
            u0: [
                self.attained_age_months,
                self.remaining_months,
                self.policy_month,
                self.term_months,
            ],
            u1: [
                self.term_elapsed_months,
                self.transfer_period_months,
                self.flags,
                0,
            ],
        }
    }
}

/// Inputs required to pack a RILA [`DeferredAnnuitySpec`] + [`DeferredAnnuityState`]
/// into [`RilaPolicyF64`].
pub struct RilaPackInputs<'a> {
    pub spec: &'a DeferredAnnuitySpec,
    pub state: &'a DeferredAnnuityState,
    pub clock: PolicyClock,
    pub weight: f64,
    pub single_premium: f64,
    pub withdrawal_utilization: f64,
    pub remaining_months: u32,
}

/// Pack a RILA contract into [`RilaPolicyF64`], enforcing the exhaustive
/// `DeferredAnnuitySpec::rila_gpu_kernel_unsupported_reason()` allow-list first.
pub fn pack_rila_policy(inputs: &RilaPackInputs<'_>) -> Result<RilaPolicyF64, String> {
    let spec = inputs.spec;
    if let Some(reason) = spec.rila_gpu_kernel_unsupported_reason() {
        return Err(format!(
            "product '{}' cannot run on KernelId::Rila: {reason}",
            spec.product_code
        ));
    }
    let Crediting::IndexLinked(rila_spec) = &spec.crediting else {
        return Err("pack_rila_policy requires Crediting::IndexLinked".to_string());
    };
    let (
        term_start_av,
        term_start_level,
        current_index_level,
        term_elapsed_months,
        initial_beta,
        term_start_mvr_opt,
        rop_base,
        nf_monthly,
    ) = match &inputs.state.credit {
        CreditState::IndexLinked {
            term_start_av,
            term_start_level,
            current_index_level,
            term_elapsed_months,
            initial_beta,
            term_start_mvr,
            rop_base,
            nonforfeiture_rate_monthly,
            ..
        } => (
            *term_start_av,
            *term_start_level,
            *current_index_level,
            *term_elapsed_months,
            *initial_beta,
            *term_start_mvr,
            *rop_base,
            *nonforfeiture_rate_monthly,
        ),
        _ => {
            // Default fresh issue state matching `DeferredAnnuityState::for_rila`.
            let init_beta = rila_spec
                .ag54
                .map(|ag| {
                    rila::derivative_proxy(
                        rila_spec.strategy,
                        1.0,
                        1.0,
                        f64::from(rila_spec.term_years),
                        ag,
                    )
                    .0
                })
                .unwrap_or(0.0);
            let nf = spec
                .floor
                .map(|f| monthly_rate(f.nonforfeiture_rate))
                .unwrap_or(0.0);
            (
                inputs.state.account_value,
                1.0,
                1.0,
                0,
                init_beta,
                None,
                0.0,
                nf,
            )
        }
    };

    let (strat_code, has_cap, cap_or_step_or_edge, buffer_or_floor) = match rila_spec.strategy {
        RilaStrategy::BufferCap { cap, buffer } => {
            (0_u32, cap.is_some(), cap.unwrap_or(0.0), buffer)
        }
        RilaStrategy::FloorCap { cap, floor } => (1_u32, cap.is_some(), cap.unwrap_or(0.0), floor),
        RilaStrategy::BufferStep { step_rate, buffer } => (2_u32, false, step_rate, buffer),
        RilaStrategy::BufferEdge { edge_rate, buffer } => (3_u32, false, edge_rate, buffer),
    };

    let ag54_active = rila_spec.ag54.is_some();
    let rop_active = rila_spec.rop_death && spec.issue_age <= rila_spec.rop_max_age;
    let floor_active = spec.floor.is_some() && !ag54_active;

    let mut flags = strat_code & RILA_FLAG_STRATEGY_MASK;
    if has_cap {
        flags |= RILA_FLAG_HAS_CAP;
    }
    if ag54_active {
        flags |= RILA_FLAG_AG54_ACTIVE;
    }
    if rop_active {
        flags |= RILA_FLAG_ROP_ACTIVE;
    }
    if floor_active {
        flags |= RILA_FLAG_FLOOR_ACTIVE;
    }
    if term_start_mvr_opt.is_some() {
        flags |= RILA_FLAG_HAS_TERM_START_MVR;
    }

    let ag54 = rila_spec.ag54.unwrap_or_default();
    let mut sc = [0.0_f64; 8];
    for (i, &rate) in spec.surrender_charge.iter().take(8).enumerate() {
        sc[i] = rate;
    }

    Ok(RilaPolicyF64 {
        account_value: inputs.state.account_value,
        term_start_av,
        term_start_level,
        current_index_level,
        initial_beta,
        term_start_mvr: term_start_mvr_opt.unwrap_or(ag54.mvr),
        rop_base,
        mgsv: inputs.state.mgsv,
        nonforfeiture_rate_monthly: nf_monthly,
        free_wd_base: inputs.state.free_wd_base,
        free_wd_remaining: inputs.state.free_wd_remaining,
        free_withdrawal_pct: spec.free_withdrawal_pct,
        withdrawal_utilization: inputs.withdrawal_utilization,
        single_premium: inputs.single_premium,
        weight: inputs.weight,
        cap_or_step_or_edge,
        buffer_or_floor,
        ag54_vol: ag54.vol,
        ag54_div_yield: ag54.div_yield,
        ag54_mvr_default: ag54.mvr,
        ag54_kappa: ag54.trading_cost_kappa,
        sc,
        attained_age_months: inputs.clock.attained_age_months,
        remaining_months: inputs.remaining_months,
        policy_month: inputs.clock.policy_month,
        term_months: rila_spec.term_months(),
        term_elapsed_months,
        transfer_period_months: ag54.transfer_period_months,
        flags,
    })
}

// ============================================================================
// Single-Source RILA Kernel IR
// ============================================================================

/// Ordered month-step phases for `KernelId::Rila`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RilaPhase {
    TermInit,
    ConsiderationAndAnniversary,
    IndexAndTermCredit,
    SettlementAndWithdrawal,
    BenefitsAndTermReset,
    DecrementsAndNcf,
}

#[derive(Debug, Clone)]
pub struct RilaKernelMechanic {
    pub id: MechanicId,
    pub phases: Vec<(RilaPhase, Vec<Stmt>)>,
    pub finiteness: FinitenessContract,
}

#[derive(Debug, Clone)]
pub struct RilaKernelSpec {
    pub mechanic_ids: Vec<MechanicId>,
    pub init_stmts: Vec<Stmt>,
    pub month_prologue: Vec<Stmt>,
    pub month_body: Vec<Stmt>,
}

const RILA_CALL_CONTRACTS: &[CallContract] = &[
    CallContract::finite("rila_erf", 1),
    CallContract::finite("rila_norm_cdf", 1),
    CallContract::finite("rila_bs_call", 6),
    CallContract::finite("rila_bs_put", 6),
    CallContract::finite("rila_bs_binary_call", 6),
    CallContract::finite("rila_credit_rate", 5),
    CallContract::finite("rila_derivative_proxy", 10),
    CallContract::finite("rila_derivative_proxy_beta", 10),
    CallContract::finite("rila_ag54_interim_value", 16),
    CallContract::finite("sc_rate", 1),
];

/// Single-source Black-Scholes & NAIC AG 54 math helpers emitted into BOTH
/// `rila_inner_loop.wgsl` (`f32`) and `generated_rila_kernel.rs` (`f64`).
pub fn rila_math_helpers() -> Vec<HelperFn> {
    let bs_params = vec![
        ("s", IrType::Float),
        ("k", IrType::Float),
        ("tau", IrType::Float),
        ("r", IrType::Float),
        ("q", IrType::Float),
        ("sigma", IrType::Float),
    ];
    let strat_bs_params = vec![
        ("strat_kind", IrType::U32),
        ("has_cap", IrType::Bool),
        ("cap_step_edge", IrType::Float),
        ("buf_flr", IrType::Float),
        ("s", IrType::Float),
        ("i_s", IrType::Float),
        ("tau", IrType::Float),
        ("r", IrType::Float),
        ("q", IrType::Float),
        ("sig", IrType::Float),
    ];
    let bs_call_e = |s, k, tau, r, q, sig| call("rila_bs_call", vec![s, k, tau, r, q, sig]);
    let bs_put_e = |s, k, tau, r, q, sig| call("rila_bs_put", vec![s, k, tau, r, q, sig]);
    let bs_bin_e = |s, k, tau, r, q, sig| call("rila_bs_binary_call", vec![s, k, tau, r, q, sig]);
    let ncdf = |x| call("rila_norm_cdf", vec![x]);

    // Abramowitz & Stegun 7.1.26 polynomial for erf(x).
    let poly = mul(
        add(
            mul(
                sub(
                    mul(
                        add(
                            mul(
                                sub(mul(lit_f(1.061405429), var("t")), lit_f(1.453152027)),
                                var("t"),
                            ),
                            lit_f(1.421413741),
                        ),
                        var("t"),
                    ),
                    lit_f(0.284496736),
                ),
                var("t"),
            ),
            lit_f(0.254829592),
        ),
        var("t"),
    );

    let bs_d1 = div(
        add(
            ln_e(div(var("s"), var("k"))),
            mul(
                add(
                    sub(var("r"), var("q")),
                    mul(lit_f(0.5), mul(var("sigma"), var("sigma"))),
                ),
                var("tau"),
            ),
        ),
        mul(var("sigma"), var("sqrt_t")),
    );
    let bs_d2_bin = div(
        add(
            ln_e(div(var("s"), var("k"))),
            mul(
                sub(
                    sub(var("r"), var("q")),
                    mul(lit_f(0.5), mul(var("sigma"), var("sigma"))),
                ),
                var("tau"),
            ),
        ),
        mul(var("sigma"), var("sqrt_t")),
    );

    let disc_s = |t: Expr| mul(var("s"), exp_e(mul(neg(var("q")), t)));
    let disc_k = |t: Expr| mul(var("k"), exp_e(mul(neg(var("r")), t)));

    vec![
        HelperFn {
            name_wgsl: "rila_erf",
            name_rust: "rila_erf_f64",
            params: vec![("x_in", IrType::Float)],
            ret_ty: IrType::Float,
            body: vec![
                let_s(
                    "sign",
                    select_e(lt(var("x_in"), lit_f(0.0)), lit_f(-1.0), lit_f(1.0)),
                ),
                let_s("x", abs_e(var("x_in"))),
                let_s(
                    "t",
                    div(lit_f(1.0), add(lit_f(1.0), mul(lit_f(0.3275911), var("x")))),
                ),
                let_s(
                    "y",
                    sub(lit_f(1.0), mul(poly, exp_e(mul(neg(var("x")), var("x"))))),
                ),
                ret_s(mul(var("sign"), var("y"))),
            ],
        },
        HelperFn {
            name_wgsl: "rila_norm_cdf",
            name_rust: "rila_norm_cdf_f64",
            params: vec![("x", IrType::Float)],
            ret_ty: IrType::Float,
            body: vec![ret_s(mul(
                lit_f(0.5),
                add(
                    lit_f(1.0),
                    call(
                        "rila_erf",
                        vec![mul(var("x"), lit_f(std::f64::consts::FRAC_1_SQRT_2))],
                    ),
                ),
            ))],
        },
        HelperFn {
            name_wgsl: "rila_bs_call",
            name_rust: "rila_bs_call_f64",
            params: bs_params.clone(),
            ret_ty: IrType::Float,
            body: vec![
                Stmt::If {
                    cond: le(var("k"), lit_f(0.0)),
                    then_body: vec![ret_s(max_e(
                        disc_s(max_e(var("tau"), lit_f(0.0))),
                        lit_f(0.0),
                    ))],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: or(
                        or(le(var("tau"), lit_f(0.0)), le(var("sigma"), lit_f(0.0))),
                        le(var("s"), lit_f(0.0)),
                    ),
                    then_body: vec![
                        let_s("t", max_e(var("tau"), lit_f(0.0))),
                        ret_s(max_e(sub(disc_s(var("t")), disc_k(var("t"))), lit_f(0.0))),
                    ],
                    else_body: vec![],
                },
                let_s("sqrt_t", sqrt_e(var("tau"))),
                let_s("d1", bs_d1.clone()),
                let_s("d2", sub(var("d1"), mul(var("sigma"), var("sqrt_t")))),
                ret_s(max_e(
                    sub(
                        mul(disc_s(var("tau")), ncdf(var("d1"))),
                        mul(disc_k(var("tau")), ncdf(var("d2"))),
                    ),
                    lit_f(0.0),
                )),
            ],
        },
        HelperFn {
            name_wgsl: "rila_bs_put",
            name_rust: "rila_bs_put_f64",
            params: bs_params.clone(),
            ret_ty: IrType::Float,
            body: vec![
                Stmt::If {
                    cond: le(var("k"), lit_f(0.0)),
                    then_body: vec![ret_s(lit_f(0.0))],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: or(
                        or(le(var("tau"), lit_f(0.0)), le(var("sigma"), lit_f(0.0))),
                        le(var("s"), lit_f(0.0)),
                    ),
                    then_body: vec![
                        let_s("t", max_e(var("tau"), lit_f(0.0))),
                        ret_s(max_e(sub(disc_k(var("t")), disc_s(var("t"))), lit_f(0.0))),
                    ],
                    else_body: vec![],
                },
                let_s("sqrt_t", sqrt_e(var("tau"))),
                let_s("d1", bs_d1),
                let_s("d2", sub(var("d1"), mul(var("sigma"), var("sqrt_t")))),
                ret_s(max_e(
                    sub(
                        mul(disc_k(var("tau")), ncdf(neg(var("d2")))),
                        mul(disc_s(var("tau")), ncdf(neg(var("d1")))),
                    ),
                    lit_f(0.0),
                )),
            ],
        },
        HelperFn {
            name_wgsl: "rila_bs_binary_call",
            name_rust: "rila_bs_binary_call_f64",
            params: bs_params,
            ret_ty: IrType::Float,
            body: vec![
                Stmt::If {
                    cond: or(le(var("tau"), lit_f(0.0)), le(var("sigma"), lit_f(0.0))),
                    then_body: vec![ret_s(select_e(
                        ge(var("s"), var("k")),
                        lit_f(1.0),
                        lit_f(0.0),
                    ))],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: le(var("s"), lit_f(0.0)),
                    then_body: vec![ret_s(select_e(
                        le(var("k"), lit_f(0.0)),
                        exp_e(mul(neg(var("r")), var("tau"))),
                        lit_f(0.0),
                    ))],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: le(var("k"), lit_f(0.0)),
                    then_body: vec![ret_s(exp_e(mul(neg(var("r")), var("tau"))))],
                    else_body: vec![],
                },
                let_s("sqrt_t", sqrt_e(var("tau"))),
                let_s("d2", bs_d2_bin),
                ret_s(mul(exp_e(mul(neg(var("r")), var("tau"))), ncdf(var("d2")))),
            ],
        },
        HelperFn {
            name_wgsl: "rila_credit_rate",
            name_rust: "rila_credit_rate_f64",
            params: vec![
                ("strat_kind", IrType::U32),
                ("has_cap", IrType::Bool),
                ("cap_step_edge", IrType::Float),
                ("buf_flr", IrType::Float),
                ("r", IrType::Float),
            ],
            ret_ty: IrType::Float,
            body: vec![Stmt::If {
                cond: eq(var("strat_kind"), lit_u(0)),
                then_body: vec![
                    Stmt::If {
                        cond: ge(var("r"), lit_f(0.0)),
                        then_body: vec![ret_s(select_e(
                            var("has_cap"),
                            min_e(var("r"), var("cap_step_edge")),
                            var("r"),
                        ))],
                        else_body: vec![],
                    },
                    ret_s(min_e(add(var("r"), var("buf_flr")), lit_f(0.0))),
                ],
                else_body: vec![Stmt::If {
                    cond: eq(var("strat_kind"), lit_u(1)),
                    then_body: vec![
                        Stmt::If {
                            cond: ge(var("r"), lit_f(0.0)),
                            then_body: vec![ret_s(select_e(
                                var("has_cap"),
                                min_e(var("r"), var("cap_step_edge")),
                                var("r"),
                            ))],
                            else_body: vec![],
                        },
                        ret_s(max_e(var("r"), neg(var("buf_flr")))),
                    ],
                    else_body: vec![Stmt::If {
                        cond: eq(var("strat_kind"), lit_u(2)),
                        then_body: vec![
                            Stmt::If {
                                cond: ge(var("r"), lit_f(0.0)),
                                then_body: vec![ret_s(var("cap_step_edge"))],
                                else_body: vec![],
                            },
                            ret_s(min_e(add(var("r"), var("buf_flr")), lit_f(0.0))),
                        ],
                        else_body: vec![
                            Stmt::If {
                                cond: ge(var("r"), neg(var("buf_flr"))),
                                then_body: vec![ret_s(var("cap_step_edge"))],
                                else_body: vec![],
                            },
                            ret_s(add(var("r"), var("buf_flr"))),
                        ],
                    }],
                }],
            }],
        },
        HelperFn {
            name_wgsl: "rila_derivative_proxy",
            name_rust: "rila_derivative_proxy_f64",
            params: strat_bs_params.clone(),
            ret_ty: IrType::Vec2,
            body: vec![
                Stmt::If {
                    cond: le(var("i_s"), lit_f(0.0)),
                    then_body: vec![ret_s(vec2_e(lit_f(0.0), lit_f(0.0)))],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: eq(var("strat_kind"), lit_u(0)),
                    then_body: vec![
                        let_s(
                            "c_atm",
                            bs_call_e(
                                var("s"),
                                var("i_s"),
                                var("tau"),
                                var("r"),
                                var("q"),
                                var("sig"),
                            ),
                        ),
                        let_s(
                            "c_cap",
                            select_e(
                                var("has_cap"),
                                bs_call_e(
                                    var("s"),
                                    mul(var("i_s"), add(lit_f(1.0), var("cap_step_edge"))),
                                    var("tau"),
                                    var("r"),
                                    var("q"),
                                    var("sig"),
                                ),
                                lit_f(0.0),
                            ),
                        ),
                        let_s(
                            "p_buf",
                            bs_put_e(
                                var("s"),
                                mul(var("i_s"), sub(lit_f(1.0), var("buf_flr"))),
                                var("tau"),
                                var("r"),
                                var("q"),
                                var("sig"),
                            ),
                        ),
                        ret_s(vec2_e(
                            div(
                                sub(sub(var("c_atm"), var("c_cap")), var("p_buf")),
                                var("i_s"),
                            ),
                            div(
                                add(
                                    add(abs_e(var("c_atm")), abs_e(var("c_cap"))),
                                    abs_e(var("p_buf")),
                                ),
                                var("i_s"),
                            ),
                        )),
                    ],
                    else_body: vec![Stmt::If {
                        cond: eq(var("strat_kind"), lit_u(1)),
                        then_body: vec![
                            let_s(
                                "c_atm",
                                bs_call_e(
                                    var("s"),
                                    var("i_s"),
                                    var("tau"),
                                    var("r"),
                                    var("q"),
                                    var("sig"),
                                ),
                            ),
                            let_s(
                                "c_cap",
                                select_e(
                                    var("has_cap"),
                                    bs_call_e(
                                        var("s"),
                                        mul(var("i_s"), add(lit_f(1.0), var("cap_step_edge"))),
                                        var("tau"),
                                        var("r"),
                                        var("q"),
                                        var("sig"),
                                    ),
                                    lit_f(0.0),
                                ),
                            ),
                            let_s(
                                "p_atm",
                                bs_put_e(
                                    var("s"),
                                    var("i_s"),
                                    var("tau"),
                                    var("r"),
                                    var("q"),
                                    var("sig"),
                                ),
                            ),
                            let_s(
                                "p_flr",
                                bs_put_e(
                                    var("s"),
                                    mul(var("i_s"), sub(lit_f(1.0), var("buf_flr"))),
                                    var("tau"),
                                    var("r"),
                                    var("q"),
                                    var("sig"),
                                ),
                            ),
                            ret_s(vec2_e(
                                div(
                                    add(
                                        sub(sub(var("c_atm"), var("c_cap")), var("p_atm")),
                                        var("p_flr"),
                                    ),
                                    var("i_s"),
                                ),
                                div(
                                    add(
                                        add(
                                            add(abs_e(var("c_atm")), abs_e(var("c_cap"))),
                                            abs_e(var("p_atm")),
                                        ),
                                        abs_e(var("p_flr")),
                                    ),
                                    var("i_s"),
                                ),
                            )),
                        ],
                        else_body: vec![Stmt::If {
                            cond: eq(var("strat_kind"), lit_u(2)),
                            then_body: vec![
                                let_s(
                                    "q_step",
                                    mul(
                                        mul(var("cap_step_edge"), var("i_s")),
                                        bs_bin_e(
                                            var("s"),
                                            var("i_s"),
                                            var("tau"),
                                            var("r"),
                                            var("q"),
                                            var("sig"),
                                        ),
                                    ),
                                ),
                                let_s(
                                    "p_buf",
                                    bs_put_e(
                                        var("s"),
                                        mul(var("i_s"), sub(lit_f(1.0), var("buf_flr"))),
                                        var("tau"),
                                        var("r"),
                                        var("q"),
                                        var("sig"),
                                    ),
                                ),
                                ret_s(vec2_e(
                                    div(sub(var("q_step"), var("p_buf")), var("i_s")),
                                    div(add(abs_e(var("q_step")), abs_e(var("p_buf"))), var("i_s")),
                                )),
                            ],
                            else_body: vec![
                                let_s("k_buf", mul(var("i_s"), sub(lit_f(1.0), var("buf_flr")))),
                                let_s(
                                    "q_edge",
                                    mul(
                                        mul(var("cap_step_edge"), var("i_s")),
                                        bs_bin_e(
                                            var("s"),
                                            var("k_buf"),
                                            var("tau"),
                                            var("r"),
                                            var("q"),
                                            var("sig"),
                                        ),
                                    ),
                                ),
                                let_s(
                                    "p_buf",
                                    bs_put_e(
                                        var("s"),
                                        var("k_buf"),
                                        var("tau"),
                                        var("r"),
                                        var("q"),
                                        var("sig"),
                                    ),
                                ),
                                ret_s(vec2_e(
                                    div(sub(var("q_edge"), var("p_buf")), var("i_s")),
                                    div(add(abs_e(var("q_edge")), abs_e(var("p_buf"))), var("i_s")),
                                )),
                            ],
                        }],
                    }],
                },
            ],
        },
        HelperFn {
            name_wgsl: "rila_derivative_proxy_beta",
            name_rust: "rila_derivative_proxy_beta_f64",
            params: strat_bs_params,
            ret_ty: IrType::Float,
            body: vec![ret_s(f0(call(
                "rila_derivative_proxy",
                vec![
                    var("strat_kind"),
                    var("has_cap"),
                    var("cap_step_edge"),
                    var("buf_flr"),
                    var("s"),
                    var("i_s"),
                    var("tau"),
                    var("r"),
                    var("q"),
                    var("sig"),
                ],
            )))],
        },
        HelperFn {
            name_wgsl: "rila_ag54_interim_value",
            name_rust: "rila_ag54_interim_value_f64",
            params: vec![
                ("strat_kind", IrType::U32),
                ("has_cap", IrType::Bool),
                ("cap_step_edge", IrType::Float),
                ("buf_flr", IrType::Float),
                ("ia", IrType::Float),
                ("initial_beta", IrType::Float),
                ("index_level", IrType::Float),
                ("term_start_level", IrType::Float),
                ("months_elapsed", IrType::U32),
                ("term_months", IrType::U32),
                ("transfer_period_months", IrType::U32),
                ("mvr_0", IrType::Float),
                ("mvr_t", IrType::Float),
                ("div_yield", IrType::Float),
                ("vol", IrType::Float),
                ("kappa", IrType::Float),
            ],
            ret_ty: IrType::Float,
            body: vec![
                Stmt::If {
                    cond: or(le(var("ia"), lit_f(0.0)), eq(var("term_months"), lit_u(0))),
                    then_body: vec![ret_s(lit_f(0.0))],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: and(
                        and(
                            and(
                                gt(var("transfer_period_months"), lit_u(0)),
                                gt(var("months_elapsed"), lit_u(0)),
                            ),
                            le(var("months_elapsed"), var("transfer_period_months")),
                        ),
                        lt(var("months_elapsed"), var("term_months")),
                    ),
                    then_body: vec![ret_s(var("ia"))],
                    else_body: vec![],
                },
                let_s(
                    "rem_m",
                    select_e(
                        gt(var("term_months"), var("months_elapsed")),
                        sub(var("term_months"), var("months_elapsed")),
                        lit_u(0),
                    ),
                ),
                let_s("tau", div(to_f(var("rem_m")), lit_f(12.0))),
                let_s("term_years", div(to_f(var("term_months")), lit_f(12.0))),
                let_s(
                    "b_t",
                    mul(
                        mul(var("initial_beta"), var("ia")),
                        div(var("tau"), var("term_years")),
                    ),
                ),
                Stmt::Var {
                    name: "rate_factor",
                    ty: IrType::Float,
                    expr: lit_f(1.0),
                },
                Stmt::If {
                    cond: and(
                        ge(
                            abs_e(sub(var("mvr_0"), var("mvr_t"))),
                            const_f("INFORCE_FLOOR"),
                        ),
                        gt(var("tau"), lit_f(0.0)),
                    ),
                    then_body: vec![Stmt::Assign {
                        name: "rate_factor",
                        expr: pow_e(
                            div(add(lit_f(1.0), var("mvr_0")), add(lit_f(1.0), var("mvr_t"))),
                            var("tau"),
                        ),
                    }],
                    else_body: vec![],
                },
                let_s("f_t", mul(sub(var("ia"), var("b_t")), var("rate_factor"))),
                let_s(
                    "dp",
                    call(
                        "rila_derivative_proxy",
                        vec![
                            var("strat_kind"),
                            var("has_cap"),
                            var("cap_step_edge"),
                            var("buf_flr"),
                            var("index_level"),
                            var("term_start_level"),
                            var("tau"),
                            var("mvr_t"),
                            var("div_yield"),
                            var("vol"),
                        ],
                    ),
                ),
                let_s("d_t", mul(var("ia"), f0(var("dp")))),
                let_s(
                    "tc_t",
                    select_e(
                        le(var("tau"), lit_f(0.0)),
                        lit_f(0.0),
                        mul(mul(var("kappa"), var("ia")), f1(var("dp"))),
                    ),
                ),
                ret_s(max_e(
                    sub(add(var("f_t"), var("d_t")), var("tc_t")),
                    lit_f(0.0),
                )),
            ],
        },
    ]
}

/// Core RILA index-linked mechanic (`MechanicId::RilaIndexLinked`):
/// monthly equity index evolution, term-end BufferCap/FloorCap/BufferStep/BufferEdge
/// crediting, elective withdrawals, surrender charges, decrements, and NCF emission.
pub fn rila_index_linked_mechanic() -> RilaKernelMechanic {
    RilaKernelMechanic {
        id: MechanicId::RilaIndexLinked,
        phases: vec![
            (
                RilaPhase::ConsiderationAndAnniversary,
                vec![
                    Stmt::Comment(
                        "1. Single premium consideration (month 1) and anniversary allowance reset.",
                    ),
                    Stmt::Let {
                        name: "year",
                        expr: add(div(sub(var("cur_month"), lit_u(1)), lit_u(12)), lit_u(1)),
                    },
                    Stmt::Let {
                        name: "anniversary",
                        expr: eq(mod_e(sub(var("cur_month"), lit_u(1)), lit_u(12)), lit_u(0)),
                    },
                    Stmt::Let {
                        name: "consideration",
                        expr: select_e(
                            eq(var("cur_month"), lit_u(1)),
                            pol("single_premium"),
                            lit_f(0.0),
                        ),
                    },
                    Stmt::If {
                        cond: gt(var("consideration"), lit_f(0.0)),
                        then_body: vec![
                            Stmt::Assign {
                                name: "av",
                                expr: add(var("av"), var("consideration")),
                            },
                            Stmt::Assign {
                                name: "term_start_av",
                                expr: add(var("term_start_av"), var("consideration")),
                            },
                        ],
                        else_body: vec![Stmt::If {
                            cond: and(
                                and(
                                    le(var("term_start_av"), lit_f(0.0)),
                                    gt(var("av"), lit_f(0.0)),
                                ),
                                eq(var("term_elapsed"), lit_u(0)),
                            ),
                            then_body: vec![Stmt::Assign {
                                name: "term_start_av",
                                expr: var("av"),
                            }],
                            else_body: vec![],
                        }],
                    },
                    Stmt::If {
                        cond: var("anniversary"),
                        then_body: vec![
                            Stmt::Assign {
                                name: "free_wd_base",
                                expr: var("av"),
                            },
                            Stmt::Assign {
                                name: "free_wd_rem",
                                expr: mul(pol("free_withdrawal_pct"), var("free_wd_base")),
                            },
                        ],
                        else_body: vec![],
                    },
                ],
            ),
            (
                RilaPhase::IndexAndTermCredit,
                vec![
                    Stmt::Comment("2. Monthly index evolution and term-end strategy crediting."),
                    Stmt::Assign {
                        name: "cur_idx",
                        expr: max_e(
                            mul(var("cur_idx"), add(lit_f(1.0), var("monthly_r"))),
                            lit_f(0.0),
                        ),
                    },
                    Stmt::Assign {
                        name: "term_elapsed",
                        expr: add(var("term_elapsed"), lit_u(1)),
                    },
                    Stmt::Let {
                        name: "is_term_end",
                        expr: ge(var("term_elapsed"), var("term_months")),
                    },
                    Stmt::If {
                        cond: var("is_term_end"),
                        then_body: vec![
                            Stmt::Let {
                                name: "r_term",
                                expr: select_e(
                                    gt(var("term_start_idx"), lit_f(0.0)),
                                    sub(div(var("cur_idx"), var("term_start_idx")), lit_f(1.0)),
                                    lit_f(0.0),
                                ),
                            },
                            Stmt::Let {
                                name: "g_rate",
                                expr: call(
                                    "rila_credit_rate",
                                    vec![
                                        var("strat_kind"),
                                        var("has_cap"),
                                        pol("cap_or_step_or_edge"),
                                        pol("buffer_or_floor"),
                                        var("r_term"),
                                    ],
                                ),
                            },
                            Stmt::Assign {
                                name: "av",
                                expr: max_e(
                                    mul(var("term_start_av"), add(lit_f(1.0), var("g_rate"))),
                                    lit_f(0.0),
                                ),
                            },
                        ],
                        else_body: vec![],
                    },
                ],
            ),
            (
                RilaPhase::SettlementAndWithdrawal,
                vec![
                    Stmt::Comment("3. Settlement basis & elective withdrawal."),
                    Stmt::Var {
                        name: "settlement_basis",
                        ty: IrType::Float,
                        expr: var("av"),
                    },
                ],
            ),
            (
                RilaPhase::BenefitsAndTermReset,
                vec![
                    Stmt::Let {
                        name: "sc_rate",
                        expr: call("sc_rate", vec![var("year")]),
                    },
                    Stmt::Let {
                        name: "wd_allowed",
                        expr: or(var("is_term_end"), var("ag54_active")),
                    },
                    Stmt::Var {
                        name: "w_amt",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                    Stmt::Var {
                        name: "wd_charge",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                    Stmt::If {
                        cond: and(
                            and(
                                var("wd_allowed"),
                                gt(pol("withdrawal_utilization"), lit_f(0.0)),
                            ),
                            gt(var("settlement_basis"), lit_f(0.0)),
                        ),
                        then_body: vec![
                            Stmt::Let {
                                name: "req_wd",
                                expr: mul(pol("withdrawal_utilization"), var("free_wd_rem")),
                            },
                            Stmt::Assign {
                                name: "w_amt",
                                expr: max_e(
                                    min_e(var("req_wd"), var("settlement_basis")),
                                    lit_f(0.0),
                                ),
                            },
                            Stmt::Let {
                                name: "exc_wd",
                                expr: max_e(sub(var("w_amt"), var("free_wd_rem")), lit_f(0.0)),
                            },
                            Stmt::Assign {
                                name: "wd_charge",
                                expr: mul(var("sc_rate"), var("exc_wd")),
                            },
                            Stmt::If {
                                cond: gt(var("w_amt"), lit_f(0.0)),
                                then_body: vec![
                                    Stmt::Let {
                                        name: "wd_scale",
                                        expr: max_e(
                                            sub(
                                                lit_f(1.0),
                                                div(var("w_amt"), var("settlement_basis")),
                                            ),
                                            lit_f(0.0),
                                        ),
                                    },
                                    Stmt::Assign {
                                        name: "term_start_av",
                                        expr: mul(var("term_start_av"), var("wd_scale")),
                                    },
                                    Stmt::Assign {
                                        name: "rop_base",
                                        expr: mul(var("rop_base"), var("wd_scale")),
                                    },
                                    Stmt::If {
                                        cond: or(var("is_term_end"), not(var("ag54_active"))),
                                        then_body: vec![Stmt::Assign {
                                            name: "av",
                                            expr: max_e(sub(var("av"), var("w_amt")), lit_f(0.0)),
                                        }],
                                        else_body: vec![Stmt::Assign {
                                            name: "av",
                                            expr: var("term_start_av"),
                                        }],
                                    },
                                    Stmt::Assign {
                                        name: "free_wd_rem",
                                        expr: max_e(
                                            sub(var("free_wd_rem"), var("w_amt")),
                                            lit_f(0.0),
                                        ),
                                    },
                                ],
                                else_body: vec![],
                            },
                        ],
                        else_body: vec![],
                    },
                    Stmt::Let {
                        name: "settlement_after",
                        expr: max_e(sub(var("settlement_basis"), var("w_amt")), lit_f(0.0)),
                    },
                    Stmt::Var {
                        name: "death_benefit",
                        ty: IrType::Float,
                        expr: var("settlement_after"),
                    },
                    Stmt::Let {
                        name: "sc_excess",
                        expr: max_e(sub(var("settlement_after"), var("free_wd_rem")), lit_f(0.0)),
                    },
                    Stmt::Var {
                        name: "surrender_value",
                        ty: IrType::Float,
                        expr: max_e(
                            sub(
                                var("settlement_after"),
                                mul(var("sc_rate"), var("sc_excess")),
                            ),
                            lit_f(0.0),
                        ),
                    },
                ],
            ),
            (
                RilaPhase::DecrementsAndNcf,
                vec![
                    Stmt::Comment("5. Term-end reset, exhaustion, decrements, and NCF emission."),
                    Stmt::If {
                        cond: var("is_term_end"),
                        then_body: vec![
                            Stmt::Assign {
                                name: "term_start_av",
                                expr: var("av"),
                            },
                            Stmt::Assign {
                                name: "term_start_idx",
                                expr: var("cur_idx"),
                            },
                            Stmt::Assign {
                                name: "term_elapsed",
                                expr: lit_u(0),
                            },
                        ],
                        else_body: vec![],
                    },
                    Stmt::Let {
                        name: "exhausted",
                        expr: and(le(var("av"), lit_f(0.0)), le(var("rop_base"), lit_f(0.0))),
                    },
                    Stmt::Var {
                        name: "maturity_benefit",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                    Stmt::If {
                        cond: and(
                            and(var("exhausted"), var("floor_active")),
                            gt(var("mgsv"), lit_f(0.0)),
                        ),
                        then_body: vec![Stmt::Assign {
                            name: "maturity_benefit",
                            expr: var("mgsv"),
                        }],
                        else_body: vec![],
                    },
                    Stmt::Let {
                        name: "deaths",
                        expr: mul(var("inforce"), var("q_m")),
                    },
                    Stmt::Let {
                        name: "after_death",
                        expr: sub(var("inforce"), var("deaths")),
                    },
                    Stmt::Let {
                        name: "lapses",
                        expr: mul(var("after_death"), var("w_m")),
                    },
                    Stmt::Let {
                        name: "eom",
                        expr: sub(var("after_death"), var("lapses")),
                    },
                    Stmt::Let {
                        name: "inflow",
                        expr: mul(var("inforce"), add(var("consideration"), var("wd_charge"))),
                    },
                    Stmt::Let {
                        name: "outflow",
                        expr: add(
                            add(
                                mul(var("inforce"), var("w_amt")),
                                mul(var("deaths"), var("death_benefit")),
                            ),
                            add(
                                mul(var("lapses"), var("surrender_value")),
                                mul(var("eom"), var("maturity_benefit")),
                            ),
                        ),
                    },
                    Stmt::EmitNcf {
                        ncf: mul(sub(var("inflow"), var("outflow")), pol("weight")),
                    },
                    Stmt::Assign {
                        name: "inforce",
                        expr: var("eom"),
                    },
                    Stmt::Assign {
                        name: "cur_month",
                        expr: add(var("cur_month"), lit_u(1)),
                    },
                    Stmt::If {
                        cond: or(
                            var("exhausted"),
                            le(var("inforce"), const_f("INFORCE_FLOOR")),
                        ),
                        then_body: vec![Stmt::Terminate],
                        else_body: vec![],
                    },
                ],
            ),
        ],
        finiteness: FinitenessContract::BoundedCashFlow {
            envelope_description: "RILA AV bounded by term_start_av * (1 + max(cap, step, edge, r_term)); withdrawals and surrenders bounded by settlement_basis; decrements in [0, 1].",
            preserves_f32_finite: true,
        },
    }
}

/// NAIC AG 54 Hypothetical Portfolio interim value mechanic (`MechanicId::RilaAg54Interim`).
pub fn rila_ag54_interim_mechanic() -> RilaKernelMechanic {
    RilaKernelMechanic {
        id: MechanicId::RilaAg54Interim,
        phases: vec![
            (
                RilaPhase::TermInit,
                vec![Stmt::If {
                    cond: and(
                        and(
                            eq(var("term_elapsed"), lit_u(0)),
                            not(var("has_term_start_mvr")),
                        ),
                        var("ag54_active"),
                    ),
                    then_body: vec![
                        Stmt::Assign {
                            name: "term_start_mvr",
                            expr: var("mvr_t"),
                        },
                        Stmt::Assign {
                            name: "has_term_start_mvr",
                            expr: lit_bool(true),
                        },
                        Stmt::If {
                            cond: gt(
                                abs_e(sub(var("term_start_mvr"), pol("ag54_mvr_default"))),
                                lit_f(1e-7),
                            ),
                            then_body: vec![Stmt::Assign {
                                name: "init_beta",
                                expr: call(
                                    "rila_derivative_proxy_beta",
                                    vec![
                                        var("strat_kind"),
                                        var("has_cap"),
                                        pol("cap_or_step_or_edge"),
                                        pol("buffer_or_floor"),
                                        var("term_start_idx"),
                                        var("term_start_idx"),
                                        var("term_years_f"),
                                        var("term_start_mvr"),
                                        pol("ag54_div_yield"),
                                        pol("ag54_vol"),
                                    ],
                                ),
                            }],
                            else_body: vec![],
                        },
                    ],
                    else_body: vec![],
                }],
            ),
            (
                RilaPhase::SettlementAndWithdrawal,
                vec![Stmt::If {
                    cond: and(not(var("is_term_end")), var("ag54_active")),
                    then_body: vec![Stmt::Assign {
                        name: "settlement_basis",
                        expr: call(
                            "rila_ag54_interim_value",
                            vec![
                                var("strat_kind"),
                                var("has_cap"),
                                pol("cap_or_step_or_edge"),
                                pol("buffer_or_floor"),
                                var("term_start_av"),
                                var("init_beta"),
                                var("cur_idx"),
                                var("term_start_idx"),
                                var("term_elapsed"),
                                var("term_months"),
                                var("transfer_period_months"),
                                var("term_start_mvr"),
                                var("mvr_t"),
                                pol("ag54_div_yield"),
                                pol("ag54_vol"),
                                pol("ag54_kappa"),
                            ],
                        ),
                    }],
                    else_body: vec![],
                }],
            ),
            (
                RilaPhase::DecrementsAndNcf,
                vec![Stmt::If {
                    cond: and(var("is_term_end"), var("ag54_active")),
                    then_body: vec![
                        Stmt::Assign {
                            name: "term_start_mvr",
                            expr: var("mvr_t"),
                        },
                        Stmt::Assign {
                            name: "has_term_start_mvr",
                            expr: lit_bool(true),
                        },
                        Stmt::Assign {
                            name: "init_beta",
                            expr: call(
                                "rila_derivative_proxy_beta",
                                vec![
                                    var("strat_kind"),
                                    var("has_cap"),
                                    pol("cap_or_step_or_edge"),
                                    pol("buffer_or_floor"),
                                    var("term_start_idx"),
                                    var("term_start_idx"),
                                    var("term_years_f"),
                                    var("term_start_mvr"),
                                    pol("ag54_div_yield"),
                                    pol("ag54_vol"),
                                ],
                            ),
                        },
                    ],
                    else_body: vec![],
                }],
            ),
        ],
        finiteness: FinitenessContract::BoundedCashFlow {
            envelope_description: "AG 54 HP interim value floored at 0 with finite Black-Scholes option legs and bounded rate discount factor.",
            preserves_f32_finite: true,
        },
    }
}

/// Optional Return-of-Premium death benefit floor (`MechanicId::RilaRopDeath`).
pub fn rila_rop_death_mechanic() -> RilaKernelMechanic {
    RilaKernelMechanic {
        id: MechanicId::RilaRopDeath,
        phases: vec![
            (
                RilaPhase::ConsiderationAndAnniversary,
                vec![Stmt::If {
                    cond: and(gt(var("consideration"), lit_f(0.0)), var("rop_active")),
                    then_body: vec![Stmt::Assign {
                        name: "rop_base",
                        expr: add(var("rop_base"), var("consideration")),
                    }],
                    else_body: vec![],
                }],
            ),
            (
                RilaPhase::BenefitsAndTermReset,
                vec![Stmt::If {
                    cond: var("rop_active"),
                    then_body: vec![Stmt::Assign {
                        name: "death_benefit",
                        expr: max_e(var("death_benefit"), var("rop_base")),
                    }],
                    else_body: vec![],
                }],
            ),
        ],
        finiteness: FinitenessContract::BoundedCashFlow {
            envelope_description: "ROP death benefit base bounded by single premium and non-increasing under pro-rata withdrawals.",
            preserves_f32_finite: true,
        },
    }
}

/// Model #805 Minimum Guaranteed Surrender Value floor (`MechanicId::RilaMgsvFloor`).
pub fn rila_mgsv_floor_mechanic() -> RilaKernelMechanic {
    RilaKernelMechanic {
        id: MechanicId::RilaMgsvFloor,
        phases: vec![
            (
                RilaPhase::ConsiderationAndAnniversary,
                vec![Stmt::If {
                    cond: and(gt(var("consideration"), lit_f(0.0)), var("floor_active")),
                    then_body: vec![Stmt::Assign {
                        name: "mgsv",
                        expr: add(
                            var("mgsv"),
                            mul(lit_f(MGSV_PREMIUM_SHARE), var("consideration")),
                        ),
                    }],
                    else_body: vec![],
                }],
            ),
            (
                RilaPhase::BenefitsAndTermReset,
                vec![Stmt::If {
                    cond: var("floor_active"),
                    then_body: vec![
                        Stmt::Assign {
                            name: "mgsv",
                            expr: mul(
                                max_e(sub(var("mgsv"), var("w_amt")), lit_f(0.0)),
                                add(lit_f(1.0), pol("nonforfeiture_rate_monthly")),
                            ),
                        },
                        Stmt::Assign {
                            name: "death_benefit",
                            expr: max_e(var("death_benefit"), var("mgsv")),
                        },
                        Stmt::Assign {
                            name: "surrender_value",
                            expr: max_e(var("surrender_value"), var("mgsv")),
                        },
                    ],
                    else_body: vec![],
                }],
            ),
        ],
        finiteness: FinitenessContract::BoundedCashFlow {
            envelope_description: "MGSV opens at 87.5% of premium and compounds monotonically at bounded nonforfeiture rate.",
            preserves_f32_finite: true,
        },
    }
}

/// Ordered list of all 4 RILA mechanics comprising `KernelId::Rila`.
pub fn rila_mechanics() -> Vec<RilaKernelMechanic> {
    vec![
        rila_index_linked_mechanic(),
        rila_ag54_interim_mechanic(),
        rila_rop_death_mechanic(),
        rila_mgsv_floor_mechanic(),
    ]
}

/// Validate a RILA mechanic's finiteness contract, schema policy fields, call
/// contracts, and nonzero-divisor invariants via shared `gpu::ir::validate`.
pub fn validate_rila_mechanic_finiteness(m: &RilaKernelMechanic) -> Result<(), IrValidationError> {
    let owner = format!("RILA mechanic {:?}", m.id);
    validate_finiteness_contract(&owner, m.finiteness)?;
    let policy_fields = PolicyFieldCatalog::from_gpu_struct(&RILA_GPU_POLICY_LAYOUT);
    let ctx = ValidationContext {
        policy_fields: Some(&policy_fields),
        initial_nonzero: &[],
        call_contracts: RILA_CALL_CONTRACTS,
        intrinsic_contracts: &[],
    };
    for (_phase, stmts) in &m.phases {
        validate_stmts(&owner, stmts, &ctx)?;
    }
    Ok(())
}

/// Policy flag unpacking and scalar state initialization authored ONCE in
/// `gpu::ir` and emitted to both WGSL and Rust (#618).
fn rila_init_stmts() -> Vec<Stmt> {
    vec![
        Stmt::Let {
            name: "term_years_f",
            expr: div(to_f(var("term_months")), lit_f(12.0)),
        },
        Stmt::Let {
            name: "strat_kind",
            expr: bit_and(var("flags"), const_u("RILA_FLAG_STRATEGY_MASK")),
        },
        Stmt::Let {
            name: "has_cap",
            expr: ne(
                bit_and(var("flags"), const_u("RILA_FLAG_HAS_CAP")),
                lit_u(0),
            ),
        },
        Stmt::Let {
            name: "ag54_active",
            expr: ne(
                bit_and(var("flags"), const_u("RILA_FLAG_AG54_ACTIVE")),
                lit_u(0),
            ),
        },
        Stmt::Let {
            name: "rop_active",
            expr: ne(
                bit_and(var("flags"), const_u("RILA_FLAG_ROP_ACTIVE")),
                lit_u(0),
            ),
        },
        Stmt::Let {
            name: "floor_active",
            expr: ne(
                bit_and(var("flags"), const_u("RILA_FLAG_FLOOR_ACTIVE")),
                lit_u(0),
            ),
        },
        Stmt::Var {
            name: "has_term_start_mvr",
            ty: IrType::Bool,
            expr: ne(
                bit_and(var("flags"), const_u("RILA_FLAG_HAS_TERM_START_MVR")),
                lit_u(0),
            ),
        },
        Stmt::Var {
            name: "av",
            ty: IrType::Float,
            expr: pol("account_value"),
        },
        Stmt::Var {
            name: "term_start_av",
            ty: IrType::Float,
            expr: pol("term_start_av"),
        },
        Stmt::Var {
            name: "term_start_idx",
            ty: IrType::Float,
            expr: pol("term_start_level"),
        },
        Stmt::Var {
            name: "cur_idx",
            ty: IrType::Float,
            expr: pol("current_index_level"),
        },
        Stmt::Var {
            name: "init_beta",
            ty: IrType::Float,
            expr: pol("initial_beta"),
        },
        Stmt::Var {
            name: "term_start_mvr",
            ty: IrType::Float,
            expr: pol("term_start_mvr"),
        },
        Stmt::Var {
            name: "rop_base",
            ty: IrType::Float,
            expr: pol("rop_base"),
        },
        Stmt::Var {
            name: "mgsv",
            ty: IrType::Float,
            expr: pol("mgsv"),
        },
        Stmt::Var {
            name: "free_wd_base",
            ty: IrType::Float,
            expr: pol("free_wd_base"),
        },
        Stmt::Var {
            name: "free_wd_rem",
            ty: IrType::Float,
            expr: pol("free_wd_remaining"),
        },
        Stmt::Var {
            name: "inforce",
            ty: IrType::Float,
            expr: lit_f(1.0),
        },
    ]
}

/// Per-month dynamic MVR, mortality, and lapse table lookup prologue authored
/// ONCE in `gpu::ir` and emitted to both WGSL and Rust (#618).
fn rila_month_prologue_stmts() -> Vec<Stmt> {
    let mvr_len = Expr::TableLen {
        table_name: "mvr_slice",
        wgsl_param: "mvr_len",
    };
    let mort_len = Expr::TableLen {
        table_name: "mortality_table",
        wgsl_param: "mort_len",
    };
    let lapse_len = Expr::TableLen {
        table_name: "lapse_table",
        wgsl_param: "lapse_len",
    };
    vec![
        Stmt::Var {
            name: "mvr_t",
            ty: IrType::Float,
            expr: pol("ag54_mvr_default"),
        },
        Stmt::If {
            cond: gt(mvr_len, var("rate_idx")),
            then_body: vec![
                Stmt::Let {
                    name: "cand",
                    expr: Expr::Table {
                        name: "scenario_mvr",
                        index: Box::new(var("rate_idx")),
                    },
                },
                Stmt::If {
                    cond: gt(var("cand"), lit_f(-1.0)),
                    then_body: vec![Stmt::Assign {
                        name: "mvr_t",
                        expr: var("cand"),
                    }],
                    else_body: vec![],
                },
            ],
            else_body: vec![],
        },
        Stmt::Let {
            name: "age_idx",
            expr: min_e(add(var("age0"), var("m_u32")), lit_u(1439)),
        },
        Stmt::Var {
            name: "q_m",
            ty: IrType::Float,
            expr: lit_f(0.0),
        },
        Stmt::If {
            cond: gt(mort_len.clone(), lit_u(0)),
            then_body: vec![Stmt::Assign {
                name: "q_m",
                expr: Expr::Table {
                    name: "mortality_table",
                    index: Box::new(min_e(var("age_idx"), sub(mort_len, lit_u(1)))),
                },
            }],
            else_body: vec![],
        },
        Stmt::Var {
            name: "w_m",
            ty: IrType::Float,
            expr: lit_f(0.0),
        },
        Stmt::If {
            cond: gt(lapse_len.clone(), lit_u(0)),
            then_body: vec![
                Stmt::Let {
                    name: "dur_idx",
                    expr: min_e(sub(var("cur_month"), lit_u(1)), sub(lapse_len, lit_u(1))),
                },
                Stmt::Assign {
                    name: "w_m",
                    expr: Expr::Table {
                        name: "lapse_table",
                        index: Box::new(var("dur_idx")),
                    },
                },
            ],
            else_body: vec![],
        },
    ]
}

/// Assemble and statically validate a [`RilaKernelSpec`] from composable mechanics.
pub fn assemble_rila_kernel(
    mechanics: &[RilaKernelMechanic],
) -> Result<RilaKernelSpec, IrValidationError> {
    let mut seen = HashSet::new();
    let mut by_phase: BTreeMap<RilaPhase, Vec<Stmt>> = BTreeMap::new();
    let mut ids = Vec::with_capacity(mechanics.len());

    for m in mechanics {
        if !seen.insert(m.id) {
            return Err(IrValidationError::new(format!(
                "duplicate RILA mechanic {:?}",
                m.id
            )));
        }
        validate_rila_mechanic_finiteness(m)?;
        ids.push(m.id);
        for (phase, stmts) in &m.phases {
            by_phase
                .entry(*phase)
                .or_default()
                .extend(stmts.iter().cloned());
        }
    }

    let policy_fields = PolicyFieldCatalog::from_gpu_struct(&RILA_GPU_POLICY_LAYOUT);
    let ctx = ValidationContext {
        policy_fields: Some(&policy_fields),
        initial_nonzero: &[],
        call_contracts: RILA_CALL_CONTRACTS,
        intrinsic_contracts: &[],
    };
    let init_stmts = rila_init_stmts();
    validate_stmts("RILA init_stmts", &init_stmts, &ctx)?;
    let month_prologue = rila_month_prologue_stmts();
    validate_stmts("RILA month_prologue", &month_prologue, &ctx)?;

    let mut month_body = Vec::new();
    for stmts in by_phase.into_values() {
        month_body.extend(stmts);
    }

    Ok(RilaKernelSpec {
        mechanic_ids: ids,
        init_stmts,
        month_prologue,
        month_body,
    })
}

/// Authoritative `KernelId::Rila` IR specification.
pub fn rila_kernel_spec() -> RilaKernelSpec {
    assemble_rila_kernel(&rila_mechanics()).expect("RILA kernel IR must assemble cleanly")
}

// ============================================================================
// WGSL Emitter (`rila_inner_loop.wgsl`)
// ============================================================================

struct RilaWgslHooks;

impl WgslEmitHooks for RilaWgslHooks {
    fn emit_call(&self, name: &str, args: &[String]) -> String {
        match (name, args) {
            ("sc_rate", [yr]) => format!("rila_sc_rate(policy, {yr})"),
            _ => format!("{name}({})", args.join(", ")),
        }
    }

    fn emit_ncf(&self, out: &mut String, pad: &str, ncf_expr: &str) {
        writeln!(out, "{pad}month_ncf = {ncf_expr};").unwrap();
    }

    fn emit_terminate(&self, out: &mut String, pad: &str) {
        writeln!(out, "{pad}pol_active = false;").unwrap();
        writeln!(out, "{pad}break;").unwrap();
    }
}

/// Emit the complete `rila_inner_loop.wgsl` compute shader from [`RilaKernelSpec`].
pub fn emit_rila_wgsl(spec: &RilaKernelSpec) -> String {
    use super::schema::{
        RILA_GPU_POLICY_LAYOUT, RILA_PARAMS_LAYOUT, emit_wgsl_const_f32, emit_wgsl_const_u32,
        emit_wgsl_sc_rate_fn, emit_wgsl_struct,
    };
    let mut out = String::new();
    out.push_str(
        r#"// AUTO-GENERATED from `actuarial-math/src/gpu/rila_kernel_ir.rs` — DO NOT EDIT BY HAND.
// Regenerate via:
//   cargo test -p actuarial-math --lib gpu::rila_kernel_ir::tests::regenerate_rila_kernel_files -- --ignored
//
// RILA / NAIC ILVA stochastic reserve compute shader (`KernelId::Rila`, #446 D6):
// zero-atomic 256-wide `var<workgroup>` shared-memory tree reduction + VRAM-only Neumaier compensation.

"#,
    );
    emit_wgsl_const_f32(
        &mut out,
        "INFORCE_FLOOR",
        crate::policy_month::conventions::INFORCE_FLOOR,
    );
    emit_wgsl_const_u32(&mut out, "RILA_FLAG_STRATEGY_MASK", RILA_FLAG_STRATEGY_MASK);
    emit_wgsl_const_u32(&mut out, "RILA_FLAG_HAS_CAP", RILA_FLAG_HAS_CAP);
    emit_wgsl_const_u32(&mut out, "RILA_FLAG_AG54_ACTIVE", RILA_FLAG_AG54_ACTIVE);
    emit_wgsl_const_u32(&mut out, "RILA_FLAG_ROP_ACTIVE", RILA_FLAG_ROP_ACTIVE);
    emit_wgsl_const_u32(&mut out, "RILA_FLAG_FLOOR_ACTIVE", RILA_FLAG_FLOOR_ACTIVE);
    emit_wgsl_const_u32(
        &mut out,
        "RILA_FLAG_HAS_TERM_START_MVR",
        RILA_FLAG_HAS_TERM_START_MVR,
    );
    out.push('\n');
    emit_wgsl_struct(&mut out, &RILA_GPU_POLICY_LAYOUT);
    out.push('\n');
    emit_wgsl_struct(&mut out, &RILA_PARAMS_LAYOUT);
    out.push_str(
        r#"
@group(0) @binding(0) var<storage, read> policies: array<RilaPolicy>;
@group(0) @binding(1) var<storage, read> scenario_equity_returns: array<f32>;
@group(0) @binding(2) var<storage, read> scenario_mvr: array<f32>;
@group(0) @binding(3) var<storage, read> mortality_table: array<f32>;
@group(0) @binding(4) var<storage, read> lapse_table: array<f32>;
@group(0) @binding(5) var<storage, read_write> agg_ncf: array<f32>;
@group(0) @binding(6) var<storage, read_write> agg_comp: array<f32>;
@group(0) @binding(7) var<uniform> params: RilaParams;

var<workgroup> shared_ncf: array<f32, 256>;

"#,
    );
    for h in &rila_math_helpers() {
        emit_wgsl_helper_fn(&mut out, h, &RilaWgslHooks);
    }
    emit_wgsl_sc_rate_fn(&mut out, "rila_sc_rate", "RilaPolicy");
    out.push('\n');
    let mut policy_init = String::from(
        r#"
        let age0 = policy.u0.x;
        let max_months = min(policy.u0.y, params.max_months);
        var cur_month: u32 = max(policy.u0.z, 1u);
        let term_months = policy.u0.w;
        var term_elapsed: u32 = policy.u1.x;
        let transfer_period_months = policy.u1.y;
        let flags = policy.u1.z;
"#,
    );
    emit_wgsl_stmts(&mut policy_init, &spec.init_stmts, 8, &RilaWgslHooks);
    policy_init.push('\n');
    let mut month_body = String::from(
        r#"                    let m_u32 = m;
                    let rate_idx = m * params.num_scenarios + scenario_idx;
                    let monthly_r = scenario_equity_returns[rate_idx];
"#,
    );
    emit_wgsl_stmts(&mut month_body, &spec.month_prologue, 20, &RilaWgslHooks);
    emit_wgsl_stmts(&mut month_body, &spec.month_body, 20, &RilaWgslHooks);
    super::aggregate::emit_wgsl_tiled_main_256(
        &mut out,
        &super::aggregate::WgslTiledMainConfig::standard_f32(),
        &policy_init,
        &month_body,
        "",
        "",
    );
    out
}

// ============================================================================
// Rust `f64` Emitter (`generated_rila_kernel.rs`)
// ============================================================================

struct RilaRustHooks;

impl RustEmitHooks for RilaRustHooks {
    fn emit_call(&self, name: &str, args: &[String]) -> String {
        match (name, args) {
            ("sc_rate", [yr]) => format!("rila_sc_rate_f64(policy, {yr})"),
            _ => format!("{name}_f64({})", args.join(", ")),
        }
    }

    fn emit_ncf(&self, out: &mut String, pad: &str, ncf_expr: &str) {
        writeln!(out, "{pad}out_ncf[m] += {ncf_expr};").unwrap();
    }

    fn emit_terminate(&self, out: &mut String, pad: &str) {
        writeln!(out, "{pad}break;").unwrap();
    }

    fn emit_u32_to_float(&self, expr: &str, width: FloatWidth) -> String {
        match width {
            FloatWidth::F64 => format!("f64::from({expr})"),
            FloatWidth::F32 => format!("({expr}) as f32"),
        }
    }

    fn emit_table(&self, name: &str, index: &str, _width: FloatWidth) -> String {
        let rust_name = match name {
            "scenario_mvr" => "mvr_slice",
            other => other,
        };
        format!("{rust_name}[({index}) as usize]")
    }
}

/// Emit the complete `generated_rila_kernel.rs` host `f64` mirror from [`RilaKernelSpec`].
pub fn emit_rila_rust(spec: &RilaKernelSpec) -> String {
    let mut out = String::new();
    out.push_str(
        r#"// AUTO-GENERATED from `actuarial-math/src/gpu/rila_kernel_ir.rs` — DO NOT EDIT BY HAND.
// Regenerate via:
//   cargo test -p actuarial-math --lib gpu::rila_kernel_ir::tests::regenerate_rila_kernel_files -- --ignored

#![allow(clippy::all, unused_parens, unused_mut, unused_assignments)]

use super::rila_kernel_ir::{
    RILA_FLAG_AG54_ACTIVE, RILA_FLAG_FLOOR_ACTIVE, RILA_FLAG_HAS_CAP,
    RILA_FLAG_HAS_TERM_START_MVR, RILA_FLAG_ROP_ACTIVE, RILA_FLAG_STRATEGY_MASK, RilaPolicyF64,
};

const INFORCE_FLOOR: f64 = crate::policy_month::conventions::INFORCE_FLOOR;

"#,
    );
    for h in &rila_math_helpers() {
        emit_rust_helper_fn(&mut out, h, FloatWidth::F64, &RilaRustHooks);
    }
    out.push_str(
        r#"#[inline]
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
"#,
    );
    emit_rust_stmts(
        &mut out,
        &spec.init_stmts,
        4,
        FloatWidth::F64,
        &RilaRustHooks,
    );
    out.push_str(
        r#"
    for m in 0..max_months {
        let m_u32 = m as u32;
        let rate_idx = m_u32;
        let monthly_r = equity_returns[m];
"#,
    );
    emit_rust_stmts(
        &mut out,
        &spec.month_prologue,
        8,
        FloatWidth::F64,
        &RilaRustHooks,
    );
    emit_rust_stmts(
        &mut out,
        &spec.month_body,
        8,
        FloatWidth::F64,
        &RilaRustHooks,
    );

    out.push_str("    }\n}\n");
    out
}

/// Rayon-parallel `f64` CPU reference runner for `KernelId::Rila`.
pub fn run_rila_ncf_cpu_f64(
    policies: &[RilaPolicyF64],
    equity_returns_month_major: &[f64],
    mvr_month_major: Option<&[f64]>,
    mortality_table: &[f64],
    lapse_table: &[f64],
    num_scenarios: usize,
    max_months: usize,
) -> AggregateCashFlows {
    let per_scen: Vec<Vec<f64>> = (0..num_scenarios)
        .into_par_iter()
        .map(|s| {
            let mut eq = Vec::with_capacity(max_months);
            for m in 0..max_months {
                eq.push(equity_returns_month_major[m * num_scenarios + s]);
            }
            let mvrs = mvr_month_major.map(|buf| {
                (0..max_months)
                    .map(|m| buf[m * num_scenarios + s])
                    .collect::<Vec<f64>>()
            });
            let mut ncf = vec![0.0_f64; max_months];
            for p in policies {
                super::generated_rila_kernel::project_rila_pair_ncf_f64_into(
                    p,
                    &eq,
                    mvrs.as_deref(),
                    mortality_table,
                    lapse_table,
                    &mut ncf,
                );
            }
            ncf
        })
        .collect();

    let mut agg = AggregateCashFlows::new(max_months, num_scenarios);
    for (s, col) in per_scen.iter().enumerate() {
        for (m, &v) in col.iter().enumerate() {
            if v != 0.0 {
                agg.add(m, s, v);
            }
        }
    }
    agg
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn rila_mechanics_cover_all_registered_ids() {
        let mechs = rila_mechanics();
        let ids: HashSet<MechanicId> = mechs.iter().map(|m| m.id).collect();
        assert_eq!(ids.len(), mechs.len());
        for &expected in MechanicId::ALL_RILA {
            assert!(
                ids.contains(&expected),
                "missing RILA mechanic {expected:?}"
            );
        }
        let spec = rila_kernel_spec();
        assert_eq!(spec.mechanic_ids.len(), MechanicId::ALL_RILA.len());
    }

    #[test]
    fn rila_ir_validator_rejects_unbacked_finiteness_contract() {
        let bad = RilaKernelMechanic {
            id: MechanicId::RilaIndexLinked,
            phases: vec![],
            finiteness: FinitenessContract::BoundedCashFlow {
                envelope_description: "",
                preserves_f32_finite: false,
            },
        };
        let err =
            assemble_rila_kernel(&[bad]).expect_err("must reject invalid finiteness contract");
        assert!(err.message.contains("finiteness contract"));
    }

    #[test]
    fn rila_ir_validator_rejects_unknown_policy_field_against_schema() {
        let bad = RilaKernelMechanic {
            id: MechanicId::RilaIndexLinked,
            phases: vec![(
                RilaPhase::TermInit,
                vec![Stmt::Let {
                    name: "bogus",
                    expr: pol("nonexistent_rila_field"),
                }],
            )],
            finiteness: FinitenessContract::BoundedCashFlow {
                envelope_description: "test mechanic",
                preserves_f32_finite: true,
            },
        };
        let err = assemble_rila_kernel(&[bad]).expect_err("must reject unknown RILA policy field");
        assert!(
            err.message
                .contains("unknown policy field 'nonexistent_rila_field'")
        );
    }

    #[test]
    fn assembled_rila_wgsl_is_byte_identical_to_checked_in_file() {
        let generated = emit_rila_wgsl(&rila_kernel_spec());
        let checked_in = include_str!("rila_inner_loop.wgsl");
        assert_eq!(
            generated, checked_in,
            "rila_inner_loop.wgsl drifted from rila_kernel_ir.rs — regenerate via regenerate_rila_kernel_files"
        );
    }

    #[test]
    fn assembled_rila_rust_is_byte_identical_to_checked_in_file() {
        let generated = emit_rila_rust(&rila_kernel_spec());
        let checked_in = include_str!("generated_rila_kernel.rs");
        assert_eq!(
            generated, checked_in,
            "generated_rila_kernel.rs drifted from rila_kernel_ir.rs — regenerate via regenerate_rila_kernel_files"
        );
    }

    #[test]
    fn rila_inforce_floor_and_wgsl_table_bounds_and_month_zero_are_guarded() {
        use crate::gpu::generated_rila_kernel::project_rila_pair_ncf_f64_into;

        let wgsl = emit_rila_wgsl(&rila_kernel_spec());
        assert!(
            wgsl.contains("var cur_month: u32 = max(policy.u0.z, 1u);"),
            "RILA WGSL must clamp cur_month >= 1u"
        );
        assert!(
            wgsl.contains("if ((params.mort_len > 0u)) {"),
            "RILA WGSL must guard mortality_table with params.mort_len"
        );
        assert!(
            wgsl.contains("mortality_table[min(age_idx, (params.mort_len - 1u))]"),
            "RILA WGSL must clamp mortality_table index to params.mort_len - 1u"
        );
        assert!(
            wgsl.contains("if ((params.lapse_len > 0u)) {"),
            "RILA WGSL must guard lapse_table with params.lapse_len"
        );
        assert!(
            wgsl.contains("let dur_idx = min((cur_month - 1u), (params.lapse_len - 1u));"),
            "RILA WGSL must index lapse_table via cur_month - 1u"
        );
        assert!(
            wgsl.contains("const INFORCE_FLOOR: f32 = 1e-12;")
                && wgsl.contains("inforce <= INFORCE_FLOOR"),
            "RILA WGSL must emit INFORCE_FLOOR = 1e-12 from conventions and guard inforce with it"
        );

        let base_policy = RilaPolicyF64 {
            account_value: 100_000.0,
            term_start_av: 100_000.0,
            term_start_level: 1.0,
            current_index_level: 1.0,
            single_premium: 100_000.0,
            weight: 1.0,
            cap_or_step_or_edge: 0.10,
            buffer_or_floor: 0.10,
            attained_age_months: 600,
            remaining_months: 6,
            policy_month: 1,
            term_months: 12,
            ..RilaPolicyF64::default()
        };

        // 1. policy_month == 0 must clamp to 1 without underflow and match policy_month == 1.
        let mut pol_m0 = base_policy;
        pol_m0.policy_month = 0;
        let eq = [0.0_f64; 6];
        let short_mort = [0.001_f64; 6];
        let lapse = [0.005_f64; 12];
        let mut ncf_m0 = [0.0_f64; 6];
        let mut ncf_m1 = [0.0_f64; 6];
        project_rila_pair_ncf_f64_into(&pol_m0, &eq, None, &short_mort, &lapse, &mut ncf_m0);
        project_rila_pair_ncf_f64_into(&base_policy, &eq, None, &short_mort, &lapse, &mut ncf_m1);
        assert_eq!(ncf_m0, ncf_m1, "policy_month=0 must match policy_month=1");

        // 2. Empty mortality table produces zero mortality without panicking.
        let mut ncf_empty = [0.0_f64; 6];
        project_rila_pair_ncf_f64_into(&base_policy, &eq, None, &[], &[], &mut ncf_empty);
        assert!(ncf_empty.iter().all(|v| v.is_finite()));

        // 2b. Empty lapse_table with cur_month > 1 must match all-zero lapse_table.
        let mut pol_mid_dur = base_policy;
        pol_mid_dur.policy_month = 18;
        let mut ncf_empty_lapse = [0.0_f64; 6];
        let mut ncf_zero_lapse = [0.0_f64; 6];
        project_rila_pair_ncf_f64_into(
            &pol_mid_dur,
            &eq,
            None,
            &short_mort,
            &[],
            &mut ncf_empty_lapse,
        );
        project_rila_pair_ncf_f64_into(
            &pol_mid_dur,
            &eq,
            None,
            &short_mort,
            &[0.0; 60],
            &mut ncf_zero_lapse,
        );
        assert_eq!(
            ncf_empty_lapse, ncf_zero_lapse,
            "empty lapse_table with cur_month=18 must match all-zero lapse_table"
        );

        // 3. Inforce = 5e-7 after month 1 (between 1e-12 and 1e-6) must NOT terminate early;
        //    after month 2 inforce drops to 2.5e-13 <= 1e-12 and terminates before month 3.
        let mut pol_floor = base_policy;
        pol_floor.policy_month = 2;
        pol_floor.remaining_months = 4;
        let extreme_mort = [0.999_999_5_f64; 12];
        let mut ncf_floor = [0.0_f64; 4];
        project_rila_pair_ncf_f64_into(
            &pol_floor,
            &[0.0; 4],
            None,
            &extreme_mort,
            &[],
            &mut ncf_floor,
        );
        assert!(
            ncf_floor[1].abs() > 0.0,
            "month 2 (inforce=5e-7) must remain live under 1e-12 floor, got {:?}",
            ncf_floor
        );
        assert_eq!(
            ncf_floor[2], 0.0,
            "month 3 (after inforce=2.5e-13 <= 1e-12) must terminate, got {:?}",
            ncf_floor
        );
    }

    #[test]
    fn single_sourced_rila_math_helpers_match_annuity_rila_reference() {
        use crate::annuity::rila::{
            Ag54Params, RilaStrategy, ag54_interim_value, bs_binary_call, bs_call, bs_put,
            derivative_proxy,
        };
        use crate::gpu::generated_rila_kernel::{
            rila_ag54_interim_value_f64, rila_bs_binary_call_f64, rila_bs_call_f64,
            rila_bs_put_f64, rila_credit_rate_f64, rila_derivative_proxy_f64,
        };

        // Black-Scholes boundary & interior cases (including tau > 0 with sigma == 0 or s == 0).
        let bs_cases = [
            (100.0, 100.0, 1.0, 0.04, 0.015, 0.20),
            (85.0, 100.0, 3.0, 0.03, 0.02, 0.25),
            (120.0, 100.0, 0.0, 0.04, 0.01, 0.20),
            (100.0, 95.0, 2.0, 0.05, 0.02, 0.0),
            (0.0, 100.0, 2.0, 0.05, 0.02, 0.20),
            (100.0, 0.0, 1.5, 0.04, 0.01, 0.20),
        ];
        for (s, k, tau, r, q, sig) in bs_cases {
            assert!(
                (rila_bs_call_f64(s, k, tau, r, q, sig) - bs_call(s, k, tau, r, q, sig)).abs()
                    <= 1e-12,
                "bs_call mismatch for ({s}, {k}, {tau}, {r}, {q}, {sig})"
            );
            assert!(
                (rila_bs_put_f64(s, k, tau, r, q, sig) - bs_put(s, k, tau, r, q, sig)).abs()
                    <= 1e-12,
                "bs_put mismatch for ({s}, {k}, {tau}, {r}, {q}, {sig})"
            );
            assert!(
                (rila_bs_binary_call_f64(s, k, tau, r, q, sig)
                    - bs_binary_call(s, k, tau, r, q, sig))
                .abs()
                    <= 1e-12,
                "bs_binary_call mismatch for ({s}, {k}, {tau}, {r}, {q}, {sig})"
            );
        }

        // All 4 RILA strategies (capped & uncapped) across credit_rate, derivative_proxy, and AG 54.
        let strategies: &[(u32, bool, f64, f64, RilaStrategy)] = &[
            (
                0,
                true,
                0.12,
                0.10,
                RilaStrategy::BufferCap {
                    cap: Some(0.12),
                    buffer: 0.10,
                },
            ),
            (
                0,
                false,
                0.0,
                0.15,
                RilaStrategy::BufferCap {
                    cap: None,
                    buffer: 0.15,
                },
            ),
            (
                1,
                true,
                0.10,
                0.10,
                RilaStrategy::FloorCap {
                    cap: Some(0.10),
                    floor: 0.10,
                },
            ),
            (
                2,
                false,
                0.08,
                0.10,
                RilaStrategy::BufferStep {
                    step_rate: 0.08,
                    buffer: 0.10,
                },
            ),
            (
                3,
                false,
                0.07,
                0.10,
                RilaStrategy::BufferEdge {
                    edge_rate: 0.07,
                    buffer: 0.10,
                },
            ),
        ];

        for &(kind, has_cap, cap_step_edge, buf_flr, strat) in strategies {
            for r in [-0.25, -0.10, -0.05, 0.0, 0.06, 0.18] {
                assert!(
                    (rila_credit_rate_f64(kind, has_cap, cap_step_edge, buf_flr, r)
                        - strat.credit_rate(r))
                    .abs()
                        <= 1e-14
                );
            }
            let ag = Ag54Params {
                vol: 0.18,
                div_yield: 0.015,
                mvr: 0.045,
                trading_cost_kappa: 0.002,
                transfer_period_months: 3,
            };
            let (pi_ir, legs_ir) = rila_derivative_proxy_f64(
                kind,
                has_cap,
                cap_step_edge,
                buf_flr,
                1.08,
                1.0,
                1.5,
                ag.mvr,
                ag.div_yield,
                ag.vol,
            );
            let (pi_ref, legs_ref) = derivative_proxy(strat, 1.08, 1.0, 1.5, ag);
            assert!((pi_ir - pi_ref).abs() <= 1e-12);
            assert!((legs_ir - legs_ref).abs() <= 1e-12);

            let beta0 = derivative_proxy(strat, 1.0, 1.0, 3.0, Ag54Params { mvr: 0.03, ..ag }).0;
            for elapsed in [0u32, 2, 18, 36] {
                let iv_ir = rila_ag54_interim_value_f64(
                    kind,
                    has_cap,
                    cap_step_edge,
                    buf_flr,
                    100_000.0,
                    beta0,
                    1.08,
                    1.0,
                    elapsed,
                    36,
                    ag.transfer_period_months,
                    0.03,
                    ag.mvr,
                    ag.div_yield,
                    ag.vol,
                    ag.trading_cost_kappa,
                );
                let iv_ref = ag54_interim_value(
                    strat, 100_000.0, beta0, 1.08, 1.0, elapsed, 36, 0.03, ag.mvr, ag,
                );
                assert!(
                    (iv_ir - iv_ref).abs() <= 1e-9,
                    "AG 54 mismatch for kind={kind} elapsed={elapsed}: ir={iv_ir} ref={iv_ref}"
                );
            }
        }
    }

    #[test]
    #[ignore = "run explicitly to regenerate rila_inner_loop.wgsl and generated_rila_kernel.rs"]
    fn regenerate_rila_kernel_files() {
        let spec = rila_kernel_spec();
        let gpu_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/gpu");
        std::fs::write(gpu_dir.join("rila_inner_loop.wgsl"), emit_rila_wgsl(&spec))
            .expect("write rila_inner_loop.wgsl");
        std::fs::write(
            gpu_dir.join("generated_rila_kernel.rs"),
            emit_rila_rust(&spec),
        )
        .expect("write generated_rila_kernel.rs");
    }
}
