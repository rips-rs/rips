//! Single-source-of-truth Indexed Universal Life (`KernelId::Iul`) kernel IR,
//! composable mechanic registry, static validator, and dual WGSL / Rust `f64`
//! emitters (Issue #446, D6).
//!
//! Emits BOTH:
//! - `actuarial-math/src/gpu/iul_inner_loop.wgsl` (zero-atomic 256-wide
//!   `var<workgroup>` shared-memory tree reduction + VRAM-only Neumaier
//!   compensation, matching `UlStandard` D5 and `Rila` D6)
//! - `actuarial-math/src/gpu/generated_iul_kernel.rs` (`f64` host mirror
//!   `project_iul_pair_ncf_f64_into`)
//!
//! Models the IUL indexed-crediting ladder (`spec/iul-indexed-crediting`):
//! - Fixed holding bucket (`max(holding_rate, guaranteed_rate)`) with optional
//!   0- or 1-month buy-in delay (`buy_in_delay_months <= 1`).
//! - Up to two simultaneous point-to-point indexed segment strategies with
//!   independent `term_months` (`1..=24`), `cap`, `par_rate`, `floor`, and
//!   sweep `allocation` (matching `data/products/iul_accumulation.toml`:
//!   60% 12-month capped + 40% 24-month uncapped participation).
//! - Both `ChargeDeductionStrategy::{FixedFirst, ProRata}` and both
//!   `EligibleValueMethod::{DepositAmount, AverageMonthly}`.
//! - Both standard IUL cycle (`Lapse -> Prem -> Exp -> DB/COI -> Credit -> Mort`)
//!   and accumulation cycle (`Prem -> Exp -> Credit -> DB/COI -> Mort -> Lapse`).

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use rayon::prelude::*;

use super::aggregate::WORKGROUP_SIZE;
use super::ir::{
    CallContract, Expr, FinitenessContract, FloatWidth, IrType, IrValidationError,
    PolicyFieldCatalog, Stmt,
    builders::{
        add, and, arr_get, arr_set, bit_and, call, clamp_e, const_f, const_u, div, eq, ge, gt, le,
        lit_f, lit_u, max_e, min_e, mod_e, mul, ne, not, or, pol, select_e, sub, to_f, var,
    },
    emit_rust::{RustEmitHooks, emit_rust_stmts},
    emit_wgsl::{WgslEmitHooks, emit_wgsl_stmts},
    validate::{ValidationContext, validate_finiteness_contract, validate_stmts},
};
use super::mechanics::MechanicId;
use super::schema::IUL_GPU_POLICY_LAYOUT;
use crate::gpvad::AggregateCashFlows;

/// IUL workgroup size (256-wide zero-atomic tree reduction, matching `UlStandard` D5).
pub const IUL_WORKGROUP_SIZE: u32 = WORKGROUP_SIZE;

/// Maximum supported segment term length in months (covers 1-year and 2-year ladders).
pub const IUL_MAX_TERM_MONTHS: u32 = 24;

/// Flag bits packed into `IulGpuPolicy::u1[3]`.
pub const IUL_FLAG_DB_INCREASING: u32 = 1 << 0;
pub const IUL_FLAG_CHARGE_PRO_RATA: u32 = 1 << 1;
pub const IUL_FLAG_ELIGIBLE_AVG_MONTHLY: u32 = 1 << 2;
pub const IUL_FLAG_CREDIT_BEFORE_COI: u32 = 1 << 3;
/// Policy genuinely reaches its contractual maturity age at `remaining_months`
/// (as opposed to being truncated by `projection_months < remaining_to_maturity`,
/// F4). Only when this bit is set does the kernel emit a terminal maturity
/// endowment at the final month.
pub const IUL_FLAG_MATURES_AT_HORIZON: u32 = 1 << 4;

pub use super::generated_schema::{IulGpuPolicy, IulParams};

/// Full-precision `f64` counterpart to [`IulGpuPolicy`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct IulPolicyF64 {
    pub holding_av: f64,
    pub face_amount: f64,
    pub premium_monthly: f64,
    pub weight: f64,
    pub holding_rate_monthly: f64,
    pub guaranteed_rate_monthly: f64,
    pub expense_av_monthly: f64,
    pub expense_per_policy_monthly: f64,
    pub expense_per_unit_monthly: f64,
    pub premium_load_pct: f64,
    pub corridor_factor: f64,
    pub coi_discount_rate_monthly: f64,
    pub strat0_cap: f64,
    pub strat0_par: f64,
    pub strat0_floor: f64,
    pub strat0_alloc: f64,
    pub strat1_cap: f64,
    pub strat1_par: f64,
    pub strat1_floor: f64,
    pub strat1_alloc: f64,
    pub sc: [f64; 8],
    pub attained_age_months: u32,
    pub remaining_months: u32,
    pub policy_month: u32,
    pub premium_interval_months: u32,
    pub strat0_term_months: u32,
    pub strat1_term_months: u32,
    pub buy_in_delay_months: u32,
    pub flags: u32,
}

impl IulPolicyF64 {
    /// Validate policy bounds before GPU packing.
    pub fn validate(&self) -> Result<(), String> {
        if self.strat0_term_months == 0 || self.strat0_term_months > IUL_MAX_TERM_MONTHS {
            return Err(format!(
                "IUL strat0_term_months ({}) must be in 1..={IUL_MAX_TERM_MONTHS}",
                self.strat0_term_months
            ));
        }
        if self.strat1_term_months > IUL_MAX_TERM_MONTHS {
            return Err(format!(
                "IUL strat1_term_months ({}) exceeds {IUL_MAX_TERM_MONTHS}",
                self.strat1_term_months
            ));
        }
        if self.buy_in_delay_months > 1 {
            return Err(format!(
                "IUL buy_in_delay_months ({}) exceeds GPU supported max (1)",
                self.buy_in_delay_months
            ));
        }
        let alloc_sum = self.strat0_alloc + self.strat1_alloc;
        if (alloc_sum - 1.0).abs() > 1e-6 || self.strat0_alloc < 0.0 || self.strat1_alloc < 0.0 {
            return Err(format!(
                "IUL strategy allocations ({}, {}) must be non-negative and sum to 1.0",
                self.strat0_alloc, self.strat1_alloc
            ));
        }
        Ok(())
    }

    pub fn to_gpu(&self) -> IulGpuPolicy {
        IulGpuPolicy {
            holding_av: self.holding_av as f32,
            face_amount: self.face_amount as f32,
            premium_monthly: self.premium_monthly as f32,
            weight: self.weight as f32,
            holding_rate_monthly: self.holding_rate_monthly as f32,
            guaranteed_rate_monthly: self.guaranteed_rate_monthly as f32,
            expense_av_monthly: self.expense_av_monthly as f32,
            expense_per_policy_monthly: self.expense_per_policy_monthly as f32,
            expense_per_unit_monthly: self.expense_per_unit_monthly as f32,
            premium_load_pct: self.premium_load_pct as f32,
            corridor_factor: self.corridor_factor as f32,
            coi_discount_rate_monthly: self.coi_discount_rate_monthly as f32,
            strat0_cap: self.strat0_cap as f32,
            strat0_par: self.strat0_par as f32,
            strat0_floor: self.strat0_floor as f32,
            strat0_alloc: self.strat0_alloc as f32,
            strat1_cap: self.strat1_cap as f32,
            strat1_par: self.strat1_par as f32,
            strat1_floor: self.strat1_floor as f32,
            strat1_alloc: self.strat1_alloc as f32,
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
                self.premium_interval_months.max(1),
            ],
            u1: [
                self.strat0_term_months,
                self.strat1_term_months,
                self.buy_in_delay_months,
                self.flags,
            ],
        }
    }
}

// ============================================================================
// Single-Source IUL Kernel IR
// ============================================================================

/// Ordered phases of an IUL policy month.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum IulPhase {
    BopLapseIfStandard,
    PremiumAndExpenses,
    CreditBeforeCoiIfAccum,
    DeathBenefitAndCoi,
    CreditAfterCoiIfStandard,
    MortalityLapseAndNcf,
}

#[derive(Debug, Clone)]
pub struct IulKernelMechanic {
    pub id: MechanicId,
    pub phases: Vec<(IulPhase, Vec<Stmt>)>,
    pub finiteness: FinitenessContract,
}

#[derive(Debug, Clone)]
pub struct IulKernelSpec {
    pub mechanic_ids: Vec<MechanicId>,
    pub init_stmts: Vec<Stmt>,
    pub month_prologue: Vec<Stmt>,
    pub month_body: Vec<Stmt>,
}

const IUL_CALL_CONTRACTS: &[CallContract] = &[CallContract {
    name: "sc_rate",
    arg_count: 1,
    preserves_finite: true,
    always_nonzero: false,
}];

/// `prem_interval` is clamped >= 1 and `t0` is clamped to `1..=24` in the preamble.
const IUL_INITIAL_NONZERO: &[&str] = &["prem_interval", "t0"];

fn extend_total_av(out: &mut Vec<Stmt>, target: &'static str) {
    out.push(Stmt::Var {
        name: target,
        ty: IrType::Float,
        expr: var("holding_av"),
    });
    out.push(Stmt::For {
        var: "k",
        end: var("t0"),
        body: vec![Stmt::Assign {
            name: target,
            expr: add(var(target), arr_get("s0_val", var("k"))),
        }],
    });
    out.push(Stmt::For {
        var: "k",
        end: var("t1"),
        body: vec![Stmt::Assign {
            name: target,
            expr: add(var(target), arr_get("s1_val", var("k"))),
        }],
    });
}

fn deduct_from_buckets_stmt(charge: Expr) -> Stmt {
    let m_plus_1 = add(var("m_u32"), lit_u(1));
    Stmt::Block(vec![
        Stmt::Let {
            name: "ch_amt",
            expr: charge,
        },
        Stmt::If {
            cond: gt(var("ch_amt"), lit_f(0.0)),
            then_body: vec![
                Stmt::Var {
                    name: "seg_sum",
                    ty: IrType::Float,
                    expr: lit_f(0.0),
                },
                Stmt::For {
                    var: "k",
                    end: var("t0"),
                    body: vec![Stmt::Assign {
                        name: "seg_sum",
                        expr: add(var("seg_sum"), arr_get("s0_val", var("k"))),
                    }],
                },
                Stmt::For {
                    var: "k",
                    end: var("t1"),
                    body: vec![Stmt::Assign {
                        name: "seg_sum",
                        expr: add(var("seg_sum"), arr_get("s1_val", var("k"))),
                    }],
                },
                Stmt::Let {
                    name: "tot_av",
                    expr: add(var("holding_av"), var("seg_sum")),
                },
                Stmt::If {
                    cond: le(var("tot_av"), var("ch_amt")),
                    then_body: vec![
                        Stmt::Assign {
                            name: "holding_av",
                            expr: sub(var("tot_av"), var("ch_amt")),
                        },
                        Stmt::For {
                            var: "k",
                            end: var("t0"),
                            body: vec![arr_set("s0_val", var("k"), lit_f(0.0))],
                        },
                        Stmt::For {
                            var: "k",
                            end: var("t1"),
                            body: vec![arr_set("s1_val", var("k"), lit_f(0.0))],
                        },
                    ],
                    else_body: vec![Stmt::If {
                        cond: var("charge_pro_rata"),
                        then_body: vec![
                            Stmt::Let {
                                name: "keep",
                                expr: div(
                                    sub(var("tot_av"), var("ch_amt")),
                                    max_e(var("tot_av"), lit_f(1e-12)),
                                ),
                            },
                            Stmt::Assign {
                                name: "holding_av",
                                expr: mul(var("holding_av"), var("keep")),
                            },
                            Stmt::For {
                                var: "k",
                                end: var("t0"),
                                body: vec![arr_set(
                                    "s0_val",
                                    var("k"),
                                    mul(arr_get("s0_val", var("k")), var("keep")),
                                )],
                            },
                            Stmt::For {
                                var: "k",
                                end: var("t1"),
                                body: vec![arr_set(
                                    "s1_val",
                                    var("k"),
                                    mul(arr_get("s1_val", var("k")), var("keep")),
                                )],
                            },
                        ],
                        else_body: vec![Stmt::If {
                            cond: ge(var("holding_av"), var("ch_amt")),
                            then_body: vec![Stmt::Assign {
                                name: "holding_av",
                                expr: sub(var("holding_av"), var("ch_amt")),
                            }],
                            else_body: vec![
                                Stmt::Var {
                                    name: "rem",
                                    ty: IrType::Float,
                                    expr: sub(var("ch_amt"), max_e(var("holding_av"), lit_f(0.0))),
                                },
                                Stmt::Assign {
                                    name: "holding_av",
                                    expr: min_e(var("holding_av"), lit_f(0.0)),
                                },
                                Stmt::If {
                                    cond: gt(var("seg_sum"), lit_f(0.0)),
                                    then_body: vec![Stmt::For {
                                        var: "step",
                                        end: lit_u(24),
                                        body: vec![
                                            Stmt::Let {
                                                name: "back",
                                                expr: sub(lit_u(24), var("step")),
                                            },
                                            Stmt::If {
                                                cond: le(var("rem"), lit_f(0.0)),
                                                then_body: vec![Stmt::Break],
                                                else_body: vec![],
                                            },
                                            Stmt::If {
                                                cond: ge(var("m_u32"), var("back")),
                                                then_body: vec![
                                                    Stmt::If {
                                                        cond: le(var("back"), var("t0")),
                                                        then_body: vec![
                                                            Stmt::Let {
                                                                name: "k0",
                                                                expr: mod_e(
                                                                    sub(
                                                                        m_plus_1.clone(),
                                                                        var("back"),
                                                                    ),
                                                                    var("t0"),
                                                                ),
                                                            },
                                                            Stmt::Let {
                                                                name: "take0",
                                                                expr: min_e(
                                                                    max_e(
                                                                        arr_get(
                                                                            "s0_val",
                                                                            var("k0"),
                                                                        ),
                                                                        lit_f(0.0),
                                                                    ),
                                                                    var("rem"),
                                                                ),
                                                            },
                                                            arr_set(
                                                                "s0_val",
                                                                var("k0"),
                                                                sub(
                                                                    arr_get("s0_val", var("k0")),
                                                                    var("take0"),
                                                                ),
                                                            ),
                                                            Stmt::Assign {
                                                                name: "rem",
                                                                expr: sub(var("rem"), var("take0")),
                                                            },
                                                        ],
                                                        else_body: vec![],
                                                    },
                                                    Stmt::If {
                                                        cond: and(
                                                            and(
                                                                gt(var("rem"), lit_f(0.0)),
                                                                gt(var("t1"), lit_u(0)),
                                                            ),
                                                            le(var("back"), var("t1")),
                                                        ),
                                                        then_body: vec![
                                                            Stmt::Let {
                                                                name: "k1",
                                                                expr: mod_e(
                                                                    sub(
                                                                        m_plus_1.clone(),
                                                                        var("back"),
                                                                    ),
                                                                    var("t1"),
                                                                ),
                                                            },
                                                            Stmt::Let {
                                                                name: "take1",
                                                                expr: min_e(
                                                                    max_e(
                                                                        arr_get(
                                                                            "s1_val",
                                                                            var("k1"),
                                                                        ),
                                                                        lit_f(0.0),
                                                                    ),
                                                                    var("rem"),
                                                                ),
                                                            },
                                                            arr_set(
                                                                "s1_val",
                                                                var("k1"),
                                                                sub(
                                                                    arr_get("s1_val", var("k1")),
                                                                    var("take1"),
                                                                ),
                                                            ),
                                                            Stmt::Assign {
                                                                name: "rem",
                                                                expr: sub(var("rem"), var("take1")),
                                                            },
                                                        ],
                                                        else_body: vec![],
                                                    },
                                                ],
                                                else_body: vec![],
                                            },
                                        ],
                                    }],
                                    else_body: vec![],
                                },
                            ],
                        }],
                    }],
                },
            ],
            else_body: vec![],
        },
    ])
}

fn credit_holding_stmt() -> Stmt {
    Stmt::Block(vec![
        Stmt::Let {
            name: "eff_hold_r",
            expr: max_e(pol("holding_rate_monthly"), pol("guaranteed_rate_monthly")),
        },
        Stmt::Assign {
            name: "holding_av",
            expr: add(
                var("holding_av"),
                max_e(mul(var("holding_av"), var("eff_hold_r")), lit_f(0.0)),
            ),
        },
    ])
}

fn record_monthly_readings_stmt() -> Stmt {
    Stmt::If {
        cond: var("eligible_avg_monthly"),
        then_body: vec![
            Stmt::For {
                var: "k",
                end: var("t0"),
                body: vec![Stmt::If {
                    cond: gt(arr_get("s0_dep", var("k")), lit_f(0.0)),
                    then_body: vec![arr_set(
                        "s0_avg",
                        var("k"),
                        add(arr_get("s0_avg", var("k")), arr_get("s0_val", var("k"))),
                    )],
                    else_body: vec![],
                }],
            },
            Stmt::For {
                var: "k",
                end: var("t1"),
                body: vec![Stmt::If {
                    cond: gt(arr_get("s1_dep", var("k")), lit_f(0.0)),
                    then_body: vec![arr_set(
                        "s1_avg",
                        var("k"),
                        add(arr_get("s1_avg", var("k")), arr_get("s1_val", var("k"))),
                    )],
                    else_body: vec![],
                }],
            },
        ],
        else_body: vec![],
    }
}

fn mature_and_sweep_segments_stmt() -> Stmt {
    let m_plus_1 = add(var("m_u32"), lit_u(1));
    Stmt::Block(vec![
        Stmt::Comment("Advance cumulative equity index level & record ring buffer."),
        Stmt::Assign {
            name: "idx_cur",
            expr: max_e(
                mul(var("idx_cur"), add(lit_f(1.0), var("idx_r"))),
                lit_f(0.0),
            ),
        },
        Stmt::Let {
            name: "hist_pos",
            expr: mod_e(m_plus_1.clone(), lit_u(25)),
        },
        arr_set("idx_hist", var("hist_pos"), var("idx_cur")),
        Stmt::Comment("1. Mature strategy 0 & 1 cohorts landing on this month."),
        Stmt::Var {
            name: "matured_tot",
            ty: IrType::Float,
            expr: lit_f(0.0),
        },
        Stmt::Let {
            name: "slot0",
            expr: mod_e(m_plus_1.clone(), var("t0")),
        },
        Stmt::If {
            cond: and(
                ge(m_plus_1.clone(), var("t0")),
                gt(arr_get("s0_dep", var("slot0")), lit_f(0.0)),
            ),
            then_body: vec![
                Stmt::Let {
                    name: "open_pos0",
                    expr: mod_e(sub(add(m_plus_1.clone(), lit_u(25)), var("t0")), lit_u(25)),
                },
                Stmt::Let {
                    name: "open_idx0",
                    expr: arr_get("idx_hist", var("open_pos0")),
                },
                Stmt::Let {
                    name: "ret0",
                    expr: select_e(
                        gt(var("open_idx0"), lit_f(0.0)),
                        sub(div(var("idx_cur"), var("open_idx0")), lit_f(1.0)),
                        lit_f(0.0),
                    ),
                },
                Stmt::Let {
                    name: "elig0",
                    expr: select_e(
                        and(
                            var("eligible_avg_monthly"),
                            gt(arr_get("s0_avg", var("slot0")), lit_f(0.0)),
                        ),
                        div(arr_get("s0_avg", var("slot0")), to_f(var("t0"))),
                        arr_get("s0_dep", var("slot0")),
                    ),
                },
                Stmt::Let {
                    name: "rate0",
                    expr: clamp_e(
                        mul(pol("strat0_par"), var("ret0")),
                        pol("strat0_floor"),
                        pol("strat0_cap"),
                    ),
                },
                Stmt::Let {
                    name: "mat0",
                    expr: max_e(
                        add(
                            arr_get("s0_val", var("slot0")),
                            mul(var("elig0"), var("rate0")),
                        ),
                        lit_f(0.0),
                    ),
                },
                Stmt::Assign {
                    name: "matured_tot",
                    expr: add(var("matured_tot"), var("mat0")),
                },
                arr_set("s0_val", var("slot0"), lit_f(0.0)),
                arr_set("s0_dep", var("slot0"), lit_f(0.0)),
                arr_set("s0_avg", var("slot0"), lit_f(0.0)),
            ],
            else_body: vec![],
        },
        Stmt::If {
            cond: gt(var("t1"), lit_u(0)),
            then_body: vec![
                Stmt::Let {
                    name: "slot1",
                    expr: mod_e(m_plus_1.clone(), var("t1")),
                },
                Stmt::If {
                    cond: and(
                        ge(m_plus_1.clone(), var("t1")),
                        gt(arr_get("s1_dep", var("slot1")), lit_f(0.0)),
                    ),
                    then_body: vec![
                        Stmt::Let {
                            name: "open_pos1",
                            expr: mod_e(
                                sub(add(m_plus_1.clone(), lit_u(25)), var("t1")),
                                lit_u(25),
                            ),
                        },
                        Stmt::Let {
                            name: "open_idx1",
                            expr: arr_get("idx_hist", var("open_pos1")),
                        },
                        Stmt::Let {
                            name: "ret1",
                            expr: select_e(
                                gt(var("open_idx1"), lit_f(0.0)),
                                sub(div(var("idx_cur"), var("open_idx1")), lit_f(1.0)),
                                lit_f(0.0),
                            ),
                        },
                        Stmt::Let {
                            name: "elig1",
                            expr: select_e(
                                and(
                                    var("eligible_avg_monthly"),
                                    gt(arr_get("s1_avg", var("slot1")), lit_f(0.0)),
                                ),
                                div(arr_get("s1_avg", var("slot1")), to_f(var("t1"))),
                                arr_get("s1_dep", var("slot1")),
                            ),
                        },
                        Stmt::Let {
                            name: "rate1",
                            expr: clamp_e(
                                mul(pol("strat1_par"), var("ret1")),
                                pol("strat1_floor"),
                                pol("strat1_cap"),
                            ),
                        },
                        Stmt::Let {
                            name: "mat1",
                            expr: max_e(
                                add(
                                    arr_get("s1_val", var("slot1")),
                                    mul(var("elig1"), var("rate1")),
                                ),
                                lit_f(0.0),
                            ),
                        },
                        Stmt::Assign {
                            name: "matured_tot",
                            expr: add(var("matured_tot"), var("mat1")),
                        },
                        arr_set("s1_val", var("slot1"), lit_f(0.0)),
                        arr_set("s1_dep", var("slot1"), lit_f(0.0)),
                        arr_set("s1_avg", var("slot1"), lit_f(0.0)),
                    ],
                    else_body: vec![],
                },
            ],
            else_body: vec![],
        },
        Stmt::Assign {
            name: "holding_av",
            expr: add(var("holding_av"), var("matured_tot")),
        },
        Stmt::Assign {
            name: "month_new_deposit",
            expr: add(var("month_new_deposit"), var("matured_tot")),
        },
        Stmt::Comment("3. Sweep eligible holding funds into new index segments."),
        Stmt::Var {
            name: "sweep_amt",
            ty: IrType::Float,
            expr: lit_f(0.0),
        },
        Stmt::If {
            cond: eq(var("buy_in_delay"), lit_u(0)),
            then_body: vec![Stmt::Assign {
                name: "sweep_amt",
                expr: max_e(var("holding_av"), lit_f(0.0)),
            }],
            else_body: vec![
                Stmt::Assign {
                    name: "sweep_amt",
                    expr: min_e(
                        max_e(var("pending_sweep"), lit_f(0.0)),
                        max_e(var("holding_av"), lit_f(0.0)),
                    ),
                },
                Stmt::Assign {
                    name: "pending_sweep",
                    expr: var("month_new_deposit"),
                },
            ],
        },
        Stmt::If {
            cond: gt(var("sweep_amt"), lit_f(0.0)),
            then_body: vec![
                Stmt::Assign {
                    name: "holding_av",
                    expr: sub(var("holding_av"), var("sweep_amt")),
                },
                Stmt::Let {
                    name: "dep0",
                    expr: mul(var("sweep_amt"), pol("strat0_alloc")),
                },
                Stmt::If {
                    cond: gt(var("dep0"), lit_f(0.0)),
                    then_body: vec![
                        arr_set("s0_val", var("slot0"), var("dep0")),
                        arr_set("s0_dep", var("slot0"), var("dep0")),
                        arr_set("s0_avg", var("slot0"), lit_f(0.0)),
                    ],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: gt(var("t1"), lit_u(0)),
                    then_body: vec![
                        Stmt::Let {
                            name: "slot1_w",
                            expr: mod_e(m_plus_1, var("t1")),
                        },
                        Stmt::Let {
                            name: "dep1",
                            expr: mul(var("sweep_amt"), pol("strat1_alloc")),
                        },
                        Stmt::If {
                            cond: gt(var("dep1"), lit_f(0.0)),
                            then_body: vec![
                                arr_set("s1_val", var("slot1_w"), var("dep1")),
                                arr_set("s1_dep", var("slot1_w"), var("dep1")),
                                arr_set("s1_avg", var("slot1_w"), lit_f(0.0)),
                            ],
                            else_body: vec![],
                        },
                    ],
                    else_body: vec![],
                },
            ],
            else_body: vec![],
        },
    ])
}

/// Fixed holding bucket + modal premium inflow (`MechanicId::IulFixedHolding`).
pub fn iul_fixed_holding_mechanic() -> IulKernelMechanic {
    IulKernelMechanic {
        id: MechanicId::IulFixedHolding,
        phases: vec![(
            IulPhase::PremiumAndExpenses,
            vec![
                Stmt::Comment("2. Modal premium into fixed holding bucket."),
                Stmt::Let {
                    name: "prem_due",
                    expr: select_e(
                        eq(
                            mod_e(sub(var("cur_month"), lit_u(1)), var("prem_interval")),
                            lit_u(0),
                        ),
                        pol("premium_monthly"),
                        lit_f(0.0),
                    ),
                },
                Stmt::Let {
                    name: "premium_inflow",
                    expr: mul(var("prem_due"), var("inforce")),
                },
                Stmt::Assign {
                    name: "holding_av",
                    expr: add(var("holding_av"), var("prem_due")),
                },
                Stmt::Assign {
                    name: "month_new_deposit",
                    expr: add(var("month_new_deposit"), var("prem_due")),
                },
            ],
        )],
        finiteness: FinitenessContract::BoundedCashFlow {
            envelope_description: "Holding AV bounded by opening AV + modal premiums compounded at holding_rate_monthly.",
            preserves_f32_finite: true,
        },
    }
}

/// Point-to-point indexed segment ladder (`MechanicId::IulIndexedSegment`).
pub fn iul_indexed_segment_mechanic() -> IulKernelMechanic {
    IulKernelMechanic {
        id: MechanicId::IulIndexedSegment,
        phases: vec![
            (
                IulPhase::CreditBeforeCoiIfAccum,
                vec![
                    Stmt::Comment("3a. Accumulation cycle: credit fixed holding before COI."),
                    Stmt::If {
                        cond: var("credit_before_coi"),
                        then_body: vec![credit_holding_stmt()],
                        else_body: vec![],
                    },
                ],
            ),
            (
                IulPhase::CreditAfterCoiIfStandard,
                vec![
                    Stmt::Comment("5. Standard IUL cycle: credit fixed holding after COI."),
                    Stmt::If {
                        cond: not(var("credit_before_coi")),
                        then_body: vec![credit_holding_stmt()],
                        else_body: vec![],
                    },
                ],
            ),
        ],
        finiteness: FinitenessContract::BoundedCashFlow {
            envelope_description: "Segment returns clamped to [floor, cap] per term; ring buffer fixed at <= 24 cohorts per strategy.",
            preserves_f32_finite: true,
        },
    }
}

/// Expense & COI bucket charge deduction (`MechanicId::IulChargeDeduction`).
pub fn iul_charge_deduction_mechanic() -> IulKernelMechanic {
    let mut db_coi_stmts = vec![Stmt::Comment(
        "4. Death benefit (LevelA vs IncreasingB + corridor) & COI deduction.",
    )];
    extend_total_av(&mut db_coi_stmts, "av_pre_coi");
    db_coi_stmts.extend([
        Stmt::Let {
            name: "av_pos",
            expr: max_e(var("av_pre_coi"), lit_f(0.0)),
        },
        Stmt::Let {
            name: "death_benefit",
            expr: select_e(
                var("db_increasing"),
                add(pol("face_amount"), var("av_pos")),
                max_e(
                    mul(var("av_pos"), pol("corridor_factor")),
                    pol("face_amount"),
                ),
            ),
        },
        Stmt::Let {
            name: "disc_db",
            expr: div(
                var("death_benefit"),
                max_e(
                    add(lit_f(1.0), pol("coi_discount_rate_monthly")),
                    lit_f(1e-6),
                ),
            ),
        },
        Stmt::Let {
            name: "naar",
            expr: max_e(sub(var("disc_db"), var("av_pos")), lit_f(0.0)),
        },
        Stmt::Let {
            name: "coi_charge",
            expr: mul(var("coi_rate"), var("naar")),
        },
        deduct_from_buckets_stmt(var("coi_charge")),
    ]);

    IulKernelMechanic {
        id: MechanicId::IulChargeDeduction,
        phases: vec![
            (
                IulPhase::PremiumAndExpenses,
                vec![
                    Stmt::Let {
                        name: "exp_charge",
                        expr: add(
                            add(
                                mul(max_e(var("av_bop"), lit_f(0.0)), pol("expense_av_monthly")),
                                pol("expense_per_policy_monthly"),
                            ),
                            add(
                                mul(pol("expense_per_unit_monthly"), var("face_per_thousand")),
                                mul(var("prem_due"), pol("premium_load_pct")),
                            ),
                        ),
                    },
                    deduct_from_buckets_stmt(var("exp_charge")),
                ],
            ),
            (IulPhase::DeathBenefitAndCoi, db_coi_stmts),
        ],
        finiteness: FinitenessContract::BoundedCashFlow {
            envelope_description: "Expense and COI deductions are finite linear functions of AV, face, premium, and NAAR.",
            preserves_f32_finite: true,
        },
    }
}

/// Mortality, lapse, surrender value, maturity, and NCF emission (`MechanicId::IulDeathAndLapse`).
pub fn iul_death_and_lapse_mechanic() -> IulKernelMechanic {
    let mut bop_stmts = vec![Stmt::Comment(
        "1. BOP account value, surrender charge, and optional standard-cycle BOP lapse.",
    )];
    extend_total_av(&mut bop_stmts, "av_bop");
    bop_stmts.extend([
        Stmt::Let {
            name: "year",
            expr: add(div(sub(var("cur_month"), lit_u(1)), lit_u(12)), lit_u(1)),
        },
        Stmt::Let {
            name: "sc_rate",
            expr: call("sc_rate", vec![var("year")]),
        },
        Stmt::Let {
            name: "sc_charge_bop",
            expr: mul(max_e(var("av_bop"), lit_f(0.0)), var("sc_rate")),
        },
        Stmt::Var {
            name: "lapse_payout",
            ty: IrType::Float,
            expr: lit_f(0.0),
        },
        Stmt::Var {
            name: "month_new_deposit",
            ty: IrType::Float,
            expr: lit_f(0.0),
        },
        Stmt::If {
            cond: not(var("credit_before_coi")),
            then_body: vec![
                Stmt::Let {
                    name: "csv_bop",
                    expr: max_e(sub(var("av_bop"), var("sc_charge_bop")), lit_f(0.0)),
                },
                Stmt::Assign {
                    name: "lapse_payout",
                    expr: mul(mul(var("w_m"), var("csv_bop")), var("inforce")),
                },
                Stmt::Assign {
                    name: "inforce",
                    expr: mul(var("inforce"), sub(lit_f(1.0), var("w_m"))),
                },
            ],
            else_body: vec![],
        },
    ]);

    let mut eop_stmts = vec![Stmt::Comment(
        "6. EOP mortality, optional EOP lapse (accumulation cycle), segment maturity/sweep, maturity endowment, and NCF.",
    )];
    extend_total_av(&mut eop_stmts, "av_pre_eop_mat");
    eop_stmts.extend([
        Stmt::Let {
            name: "death_claims",
            expr: mul(mul(var("q_m"), var("death_benefit")), var("inforce")),
        },
        Stmt::Assign {
            name: "inforce",
            expr: mul(var("inforce"), sub(lit_f(1.0), var("q_m"))),
        },
        Stmt::If {
            cond: var("credit_before_coi"),
            then_body: vec![
                Stmt::Let {
                    name: "csv_eop_l",
                    expr: max_e(sub(var("av_pre_eop_mat"), var("sc_charge_bop")), lit_f(0.0)),
                },
                Stmt::Assign {
                    name: "lapse_payout",
                    expr: mul(mul(var("w_m"), var("csv_eop_l")), var("inforce")),
                },
                Stmt::Assign {
                    name: "inforce",
                    expr: mul(var("inforce"), sub(lit_f(1.0), var("w_m"))),
                },
            ],
            else_body: vec![],
        },
        record_monthly_readings_stmt(),
        mature_and_sweep_segments_stmt(),
    ]);
    extend_total_av(&mut eop_stmts, "av_eop");
    eop_stmts.extend([
        Stmt::Var {
            name: "benefits",
            ty: IrType::Float,
            expr: add(var("death_claims"), var("lapse_payout")),
        },
        Stmt::Let {
            name: "terminated",
            expr: or(
                le(var("av_eop"), lit_f(0.0)),
                le(var("inforce"), const_f("INFORCE_FLOOR")),
            ),
        },
        Stmt::If {
            cond: and(
                and(
                    and(not(var("terminated")), var("matures_at_horizon")),
                    eq(add(var("m_u32"), lit_u(1)), var("max_months")),
                ),
                eq(var("max_months"), var("pol_rem_months")),
            ),
            then_body: vec![Stmt::Assign {
                name: "benefits",
                expr: add(
                    var("benefits"),
                    mul(max_e(var("av_eop"), lit_f(0.0)), var("inforce")),
                ),
            }],
            else_body: vec![],
        },
        Stmt::EmitNcf {
            ncf: mul(sub(var("premium_inflow"), var("benefits")), pol("weight")),
        },
        Stmt::Assign {
            name: "cur_month",
            expr: add(var("cur_month"), lit_u(1)),
        },
        Stmt::If {
            cond: var("terminated"),
            then_body: vec![Stmt::Terminate],
            else_body: vec![],
        },
    ]);

    IulKernelMechanic {
        id: MechanicId::IulDeathAndLapse,
        phases: vec![
            (IulPhase::BopLapseIfStandard, bop_stmts),
            (IulPhase::MortalityLapseAndNcf, eop_stmts),
        ],
        finiteness: FinitenessContract::BoundedCashFlow {
            envelope_description: "Mortality and lapse decrements in [0, 1]; surrender and maturity payouts bounded by positive AV.",
            preserves_f32_finite: true,
        },
    }
}

/// Ordered list of all 4 IUL mechanics comprising `KernelId::Iul`.
pub fn iul_mechanics() -> Vec<IulKernelMechanic> {
    vec![
        iul_fixed_holding_mechanic(),
        iul_indexed_segment_mechanic(),
        iul_charge_deduction_mechanic(),
        iul_death_and_lapse_mechanic(),
    ]
}

/// Validate an IUL mechanic's finiteness contract, schema policy fields, call
/// contracts, and nonzero-divisor invariants via shared `gpu::ir::validate`.
pub fn validate_iul_mechanic_finiteness(m: &IulKernelMechanic) -> Result<(), IrValidationError> {
    let owner = format!("IUL mechanic {:?}", m.id);
    validate_finiteness_contract(&owner, m.finiteness)?;
    let policy_fields = PolicyFieldCatalog::from_gpu_struct(&IUL_GPU_POLICY_LAYOUT);
    let ctx = ValidationContext {
        policy_fields: Some(&policy_fields),
        initial_nonzero: IUL_INITIAL_NONZERO,
        call_contracts: IUL_CALL_CONTRACTS,
        intrinsic_contracts: &[],
    };
    for (_phase, stmts) in &m.phases {
        validate_stmts(&owner, stmts, &ctx)?;
    }
    Ok(())
}

/// Policy flag unpacking and derived scalar initialization authored ONCE in
/// `gpu::ir` and emitted to both WGSL and Rust (#618).
fn iul_init_stmts() -> Vec<Stmt> {
    vec![
        Stmt::Let {
            name: "db_increasing",
            expr: ne(
                bit_and(var("flags"), const_u("IUL_FLAG_DB_INCREASING")),
                lit_u(0),
            ),
        },
        Stmt::Let {
            name: "charge_pro_rata",
            expr: ne(
                bit_and(var("flags"), const_u("IUL_FLAG_CHARGE_PRO_RATA")),
                lit_u(0),
            ),
        },
        Stmt::Let {
            name: "eligible_avg_monthly",
            expr: ne(
                bit_and(var("flags"), const_u("IUL_FLAG_ELIGIBLE_AVG_MONTHLY")),
                lit_u(0),
            ),
        },
        Stmt::Let {
            name: "credit_before_coi",
            expr: ne(
                bit_and(var("flags"), const_u("IUL_FLAG_CREDIT_BEFORE_COI")),
                lit_u(0),
            ),
        },
        Stmt::Let {
            name: "matures_at_horizon",
            expr: ne(
                bit_and(var("flags"), const_u("IUL_FLAG_MATURES_AT_HORIZON")),
                lit_u(0),
            ),
        },
        Stmt::Let {
            name: "face_per_thousand",
            expr: div(pol("face_amount"), lit_f(1000.0)),
        },
        Stmt::Var {
            name: "holding_av",
            ty: IrType::Float,
            expr: pol("holding_av"),
        },
        Stmt::Var {
            name: "pending_sweep",
            ty: IrType::Float,
            expr: select_e(
                gt(var("buy_in_delay"), lit_u(0)),
                pol("holding_av"),
                lit_f(0.0),
            ),
        },
        Stmt::Var {
            name: "inforce",
            ty: IrType::Float,
            expr: lit_f(1.0),
        },
        Stmt::Var {
            name: "idx_cur",
            ty: IrType::Float,
            expr: lit_f(1.0),
        },
    ]
}

/// Per-month mortality, COI, and lapse table lookup prologue authored ONCE in
/// `gpu::ir` and emitted to both WGSL and Rust (#618).
fn iul_month_prologue_stmts() -> Vec<Stmt> {
    let mort_len = Expr::TableLen {
        table_name: "mortality_table",
        wgsl_param: "mort_len",
    };
    let coi_len = Expr::TableLen {
        table_name: "coi_table",
        wgsl_param: "coi_len",
    };
    let lapse_len = Expr::TableLen {
        table_name: "lapse_table",
        wgsl_param: "lapse_len",
    };
    vec![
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
            name: "coi_rate",
            ty: IrType::Float,
            expr: var("q_m"),
        },
        Stmt::If {
            cond: gt(coi_len.clone(), lit_u(0)),
            then_body: vec![Stmt::Assign {
                name: "coi_rate",
                expr: Expr::Table {
                    name: "coi_table",
                    index: Box::new(min_e(var("age_idx"), sub(coi_len, lit_u(1)))),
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
            then_body: vec![Stmt::Assign {
                name: "w_m",
                expr: Expr::Table {
                    name: "lapse_table",
                    index: Box::new(min_e(
                        sub(var("cur_month"), lit_u(1)),
                        sub(lapse_len, lit_u(1)),
                    )),
                },
            }],
            else_body: vec![],
        },
    ]
}

/// Assemble and validate an [`IulKernelSpec`].
pub fn assemble_iul_kernel(
    mechanics: &[IulKernelMechanic],
) -> Result<IulKernelSpec, IrValidationError> {
    let mut seen = HashSet::new();
    let mut by_phase: BTreeMap<IulPhase, Vec<Stmt>> = BTreeMap::new();
    let mut ids = Vec::with_capacity(mechanics.len());

    for m in mechanics {
        if !seen.insert(m.id) {
            return Err(IrValidationError::new(format!(
                "duplicate IUL mechanic {:?}",
                m.id
            )));
        }
        validate_iul_mechanic_finiteness(m)?;
        ids.push(m.id);
        for (phase, stmts) in &m.phases {
            by_phase
                .entry(*phase)
                .or_default()
                .extend(stmts.iter().cloned());
        }
    }

    let policy_fields = PolicyFieldCatalog::from_gpu_struct(&IUL_GPU_POLICY_LAYOUT);
    let ctx = ValidationContext {
        policy_fields: Some(&policy_fields),
        initial_nonzero: &[],
        call_contracts: IUL_CALL_CONTRACTS,
        intrinsic_contracts: &[],
    };
    let init_stmts = iul_init_stmts();
    validate_stmts("IUL init_stmts", &init_stmts, &ctx)?;
    let month_prologue = iul_month_prologue_stmts();
    validate_stmts("IUL month_prologue", &month_prologue, &ctx)?;

    let mut month_body = Vec::new();
    for stmts in by_phase.into_values() {
        month_body.extend(stmts);
    }

    Ok(IulKernelSpec {
        mechanic_ids: ids,
        init_stmts,
        month_prologue,
        month_body,
    })
}

/// Authoritative `KernelId::Iul` IR specification.
pub fn iul_kernel_spec() -> IulKernelSpec {
    assemble_iul_kernel(&iul_mechanics()).expect("IUL kernel IR must assemble cleanly")
}

// ============================================================================
// WGSL Emitter (`iul_inner_loop.wgsl`)
// ============================================================================

struct IulWgslHooks;

impl WgslEmitHooks for IulWgslHooks {
    fn emit_call(&self, name: &str, args: &[String]) -> String {
        match (name, args) {
            ("sc_rate", [yr]) => format!("iul_sc_rate(policy, {yr})"),
            _ => panic!("unknown IUL WGSL call '{name}' with {} args", args.len()),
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

/// Emit the complete `iul_inner_loop.wgsl` compute shader from [`IulKernelSpec`].
pub fn emit_iul_wgsl(spec: &IulKernelSpec) -> String {
    use super::schema::{
        IUL_GPU_POLICY_LAYOUT, IUL_PARAMS_LAYOUT, emit_wgsl_const_f32, emit_wgsl_const_u32,
        emit_wgsl_sc_rate_fn, emit_wgsl_struct,
    };
    let mut out = String::new();
    out.push_str(
        r#"// AUTO-GENERATED from `actuarial-math/src/gpu/iul_kernel_ir.rs` — DO NOT EDIT BY HAND.
// Regenerate via:
//   cargo test -p actuarial-math --lib gpu::iul_kernel_ir::tests::regenerate_iul_kernel_files -- --ignored
//
// Indexed Universal Life (`KernelId::Iul`, #446 D6) compute shader:
// zero-atomic 256-wide `var<workgroup>` shared-memory tree reduction + VRAM-only Neumaier compensation.

"#,
    );
    emit_wgsl_const_f32(
        &mut out,
        "INFORCE_FLOOR",
        crate::policy_month::conventions::INFORCE_FLOOR,
    );
    emit_wgsl_const_u32(&mut out, "IUL_MAX_TERM_MONTHS", IUL_MAX_TERM_MONTHS);
    emit_wgsl_const_u32(&mut out, "IUL_FLAG_DB_INCREASING", IUL_FLAG_DB_INCREASING);
    emit_wgsl_const_u32(
        &mut out,
        "IUL_FLAG_CHARGE_PRO_RATA",
        IUL_FLAG_CHARGE_PRO_RATA,
    );
    emit_wgsl_const_u32(
        &mut out,
        "IUL_FLAG_ELIGIBLE_AVG_MONTHLY",
        IUL_FLAG_ELIGIBLE_AVG_MONTHLY,
    );
    emit_wgsl_const_u32(
        &mut out,
        "IUL_FLAG_CREDIT_BEFORE_COI",
        IUL_FLAG_CREDIT_BEFORE_COI,
    );
    emit_wgsl_const_u32(
        &mut out,
        "IUL_FLAG_MATURES_AT_HORIZON",
        IUL_FLAG_MATURES_AT_HORIZON,
    );
    out.push('\n');
    emit_wgsl_struct(&mut out, &IUL_GPU_POLICY_LAYOUT);
    out.push('\n');
    emit_wgsl_struct(&mut out, &IUL_PARAMS_LAYOUT);
    out.push_str(
        r#"
@group(0) @binding(0) var<storage, read> policies: array<IulPolicy>;
@group(0) @binding(1) var<storage, read> scenario_index_returns: array<f32>;
@group(0) @binding(2) var<storage, read> mortality_table: array<f32>;
@group(0) @binding(3) var<storage, read> lapse_table: array<f32>;
@group(0) @binding(4) var<storage, read> coi_table: array<f32>;
@group(0) @binding(5) var<storage, read_write> agg_ncf: array<f32>;
@group(0) @binding(6) var<storage, read_write> agg_comp: array<f32>;
@group(0) @binding(7) var<uniform> params: IulParams;

var<workgroup> shared_ncf: array<f32, 256>;

"#,
    );
    emit_wgsl_sc_rate_fn(&mut out, "iul_sc_rate", "IulPolicy");
    out.push('\n');
    let mut policy_init = String::from(
        r#"
        let age0 = policy.u0.x;
        let pol_rem_months = policy.u0.y;
        let max_months = min(pol_rem_months, params.max_months);
        var cur_month: u32 = max(policy.u0.z, 1u);
        let prem_interval = max(policy.u0.w, 1u);
        let t0 = clamp(policy.u1.x, 1u, IUL_MAX_TERM_MONTHS);
        let t1 = min(policy.u1.y, IUL_MAX_TERM_MONTHS);
        let buy_in_delay = policy.u1.z;
        let flags = policy.u1.w;
"#,
    );
    emit_wgsl_stmts(&mut policy_init, &spec.init_stmts, 8, &IulWgslHooks);
    policy_init.push_str(
        r#"        var idx_hist: array<f32, 25>;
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

"#,
    );
    let mut month_body = String::from(
        r#"                    let m_u32 = m;
                    let idx_r = scenario_index_returns[m * params.num_scenarios + scenario_idx];
"#,
    );
    emit_wgsl_stmts(&mut month_body, &spec.month_prologue, 20, &IulWgslHooks);
    emit_wgsl_stmts(&mut month_body, &spec.month_body, 20, &IulWgslHooks);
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
// Rust `f64` Emitter (`generated_iul_kernel.rs`)
// ============================================================================

struct IulRustHooks;

impl RustEmitHooks for IulRustHooks {
    fn emit_call(&self, name: &str, args: &[String]) -> String {
        match (name, args) {
            ("sc_rate", [yr]) => format!("iul_sc_rate_f64(policy, {yr})"),
            _ => panic!("unknown IUL Rust call '{name}' with {} args", args.len()),
        }
    }

    fn emit_ncf(&self, out: &mut String, pad: &str, ncf_expr: &str) {
        writeln!(out, "{pad}out_ncf[m] += {ncf_expr};").unwrap();
    }

    fn emit_terminate(&self, out: &mut String, pad: &str) {
        writeln!(out, "{pad}break;").unwrap();
    }
}

/// Emit the complete `generated_iul_kernel.rs` host `f64` mirror from [`IulKernelSpec`].
pub fn emit_iul_rust(spec: &IulKernelSpec) -> String {
    let mut out = String::new();
    out.push_str(
        r#"// AUTO-GENERATED from `actuarial-math/src/gpu/iul_kernel_ir.rs` — DO NOT EDIT BY HAND.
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
"#,
    );
    emit_rust_stmts(
        &mut out,
        &spec.init_stmts,
        4,
        FloatWidth::F64,
        &IulRustHooks,
    );
    out.push_str(
        r#"    let mut idx_hist = [1.0_f64; 25];
    let mut s0_val = [0.0_f64; 24];
    let mut s0_dep = [0.0_f64; 24];
    let mut s0_avg = [0.0_f64; 24];
    let mut s1_val = [0.0_f64; 24];
    let mut s1_dep = [0.0_f64; 24];
    let mut s1_avg = [0.0_f64; 24];

    for m in 0..(max_months as usize) {
        let m_u32 = m as u32;
        let idx_r = index_returns[m];
"#,
    );
    emit_rust_stmts(
        &mut out,
        &spec.month_prologue,
        8,
        FloatWidth::F64,
        &IulRustHooks,
    );
    emit_rust_stmts(
        &mut out,
        &spec.month_body,
        8,
        FloatWidth::F64,
        &IulRustHooks,
    );

    out.push_str("    }\n}\n");
    out
}

/// Rayon-parallel `f64` CPU reference runner for `KernelId::Iul`.
pub fn run_iul_ncf_cpu_f64(
    policies: &[IulPolicyF64],
    index_returns_month_major: &[f64],
    mortality_table: &[f64],
    lapse_table: &[f64],
    coi_table: &[f64],
    num_scenarios: usize,
    max_months: usize,
) -> AggregateCashFlows {
    let per_scen: Vec<Vec<f64>> = (0..num_scenarios)
        .into_par_iter()
        .map(|s| {
            let idx_ret: Vec<f64> = (0..max_months)
                .map(|m| index_returns_month_major[m * num_scenarios + s])
                .collect();
            let mut ncf = vec![0.0_f64; max_months];
            for p in policies {
                super::generated_iul_kernel::project_iul_pair_ncf_f64_into(
                    p,
                    &idx_ret,
                    mortality_table,
                    lapse_table,
                    coi_table,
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
    fn iul_mechanics_cover_all_registered_ids() {
        let mechs = iul_mechanics();
        let ids: HashSet<MechanicId> = mechs.iter().map(|m| m.id).collect();
        assert_eq!(ids.len(), mechs.len());
        for &expected in MechanicId::ALL_IUL {
            assert!(ids.contains(&expected), "missing IUL mechanic {expected:?}");
        }
        let spec = iul_kernel_spec();
        assert_eq!(spec.mechanic_ids.len(), MechanicId::ALL_IUL.len());
    }

    #[test]
    fn iul_ir_validator_rejects_unbacked_finiteness_contract() {
        let bad = IulKernelMechanic {
            id: MechanicId::IulIndexedSegment,
            phases: vec![],
            finiteness: FinitenessContract::BoundedCashFlow {
                envelope_description: "",
                preserves_f32_finite: false,
            },
        };
        let err = assemble_iul_kernel(&[bad]).expect_err("must reject invalid finiteness contract");
        assert!(err.message.contains("finiteness contract"));
    }

    #[test]
    fn iul_ir_validator_rejects_unknown_policy_field_against_schema() {
        let bad = IulKernelMechanic {
            id: MechanicId::IulFixedHolding,
            phases: vec![(
                IulPhase::PremiumAndExpenses,
                vec![Stmt::Let {
                    name: "bogus",
                    expr: pol("nonexistent_iul_field"),
                }],
            )],
            finiteness: FinitenessContract::BoundedCashFlow {
                envelope_description: "test mechanic",
                preserves_f32_finite: true,
            },
        };
        let err = assemble_iul_kernel(&[bad]).expect_err("must reject unknown IUL policy field");
        assert!(
            err.message
                .contains("unknown policy field 'nonexistent_iul_field'")
        );
    }

    #[test]
    fn assembled_iul_wgsl_is_byte_identical_to_checked_in_file() {
        let generated = emit_iul_wgsl(&iul_kernel_spec());
        let checked_in = include_str!("iul_inner_loop.wgsl");
        assert_eq!(
            generated, checked_in,
            "iul_inner_loop.wgsl drifted from iul_kernel_ir.rs — regenerate via regenerate_iul_kernel_files"
        );
    }

    #[test]
    fn assembled_iul_rust_is_byte_identical_to_checked_in_file() {
        let generated = emit_iul_rust(&iul_kernel_spec());
        let checked_in = include_str!("generated_iul_kernel.rs");
        assert_eq!(
            generated, checked_in,
            "generated_iul_kernel.rs drifted from iul_kernel_ir.rs — regenerate via regenerate_iul_kernel_files"
        );
    }

    #[test]
    fn iul_wgsl_and_rust_guard_short_empty_tables_and_month_zero() {
        use crate::gpu::generated_iul_kernel::project_iul_pair_ncf_f64_into;

        let wgsl = emit_iul_wgsl(&iul_kernel_spec());
        assert!(
            wgsl.contains("var cur_month: u32 = max(policy.u0.z, 1u);"),
            "IUL WGSL must clamp cur_month >= 1u"
        );
        assert!(
            wgsl.contains("if ((params.mort_len > 0u)) {"),
            "IUL WGSL must guard mortality_table with params.mort_len"
        );
        assert!(
            wgsl.contains("mortality_table[min(age_idx, (params.mort_len - 1u))]"),
            "IUL WGSL must clamp mortality_table index to params.mort_len - 1u"
        );
        assert!(
            wgsl.contains("if ((params.lapse_len > 0u)) {"),
            "IUL WGSL must guard lapse_table with params.lapse_len"
        );
        assert!(
            wgsl.contains("lapse_table[min((cur_month - 1u), (params.lapse_len - 1u))]"),
            "IUL WGSL must index lapse_table via cur_month - 1u"
        );

        let base_policy = IulPolicyF64 {
            holding_av: 25_000.0,
            face_amount: 100_000.0,
            premium_monthly: 500.0,
            weight: 1.0,
            corridor_factor: 1.05,
            strat0_cap: 0.10,
            strat0_par: 1.0,
            strat0_floor: 0.0,
            strat0_alloc: 1.0,
            attained_age_months: 500,
            remaining_months: 6,
            policy_month: 1,
            premium_interval_months: 1,
            strat0_term_months: 12,
            ..IulPolicyF64::default()
        };

        // 1. policy_month == 0 clamps to 1 without underflow and matches policy_month == 1.
        let mut pol_m0 = base_policy;
        pol_m0.policy_month = 0;
        let idx = [0.01_f64; 6];
        let short_mort = [0.002_f64; 8];
        let lapse = [0.004_f64; 12];
        let mut ncf_m0 = [0.0_f64; 6];
        let mut ncf_m1 = [0.0_f64; 6];
        project_iul_pair_ncf_f64_into(&pol_m0, &idx, &short_mort, &lapse, &[], &mut ncf_m0);
        project_iul_pair_ncf_f64_into(&base_policy, &idx, &short_mort, &lapse, &[], &mut ncf_m1);
        assert_eq!(ncf_m0, ncf_m1, "policy_month=0 must match policy_month=1");

        // 2. Empty or short mortality_table must NOT clamp age_idx used to index coi_table.
        let mut coi = vec![0.0_f64; 1000];
        for r in coi.iter_mut().skip(500) {
            *r = 0.05;
        }
        let mut pol_surrender = base_policy;
        pol_surrender.premium_monthly = 0.0;
        pol_surrender.remaining_months = 2;
        let lapse_full = [0.0, 1.0]; // surrender in month 2 reveals AV after month-1 COI charge
        let mut ncf_empty_mort = [0.0_f64; 2];
        let mut ncf_full_zero_mort = [0.0_f64; 2];
        let mut ncf_zero_coi = [0.0_f64; 2];
        project_iul_pair_ncf_f64_into(
            &pol_surrender,
            &[0.0; 2],
            &[],
            &lapse_full,
            &coi,
            &mut ncf_empty_mort,
        );
        project_iul_pair_ncf_f64_into(
            &pol_surrender,
            &[0.0; 2],
            &[0.0; 1440],
            &lapse_full,
            &coi,
            &mut ncf_full_zero_mort,
        );
        project_iul_pair_ncf_f64_into(
            &pol_surrender,
            &[0.0; 2],
            &[],
            &lapse_full,
            &[0.0; 1000],
            &mut ncf_zero_coi,
        );
        assert_eq!(
            ncf_empty_mort, ncf_full_zero_mort,
            "empty mortality_table must still index coi_table at attained age 500"
        );
        assert!(
            (ncf_empty_mort[1] - ncf_zero_coi[1]).abs() > 100.0,
            "COI at attained age 500 must meaningfully reduce surrender value vs zero COI"
        );

        // 3. Empty lapse_table with cur_month > 1 must return 0.0 lapse without OOB/underflow.
        let mut pol_mid_dur = base_policy;
        pol_mid_dur.policy_month = 25;
        let mut ncf_empty_lapse = [0.0_f64; 6];
        let mut ncf_zero_lapse = [0.0_f64; 6];
        project_iul_pair_ncf_f64_into(
            &pol_mid_dur,
            &idx,
            &short_mort,
            &[],
            &[],
            &mut ncf_empty_lapse,
        );
        project_iul_pair_ncf_f64_into(
            &pol_mid_dur,
            &idx,
            &short_mort,
            &[0.0; 60],
            &[],
            &mut ncf_zero_lapse,
        );
        assert_eq!(
            ncf_empty_lapse, ncf_zero_lapse,
            "empty lapse_table with cur_month=25 must match all-zero lapse_table"
        );
    }

    #[test]
    #[ignore = "run explicitly to regenerate iul_inner_loop.wgsl and generated_iul_kernel.rs"]
    fn regenerate_iul_kernel_files() {
        let spec = iul_kernel_spec();
        let gpu_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/gpu");
        std::fs::write(gpu_dir.join("iul_inner_loop.wgsl"), emit_iul_wgsl(&spec))
            .expect("write iul_inner_loop.wgsl");
        std::fs::write(
            gpu_dir.join("generated_iul_kernel.rs"),
            emit_iul_rust(&spec),
        )
        .expect("write generated_iul_kernel.rs");
    }
}
