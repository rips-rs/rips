//! Single-source-of-truth Variable Annuity (`KernelId::VariableAnnuity`)
//! month-step kernel IR, composable VA mechanic descriptors, static IR &
//! finiteness-contract validator, and dual WGSL (`va_inner_loop.wgsl`) +
//! Rust `f64` (`generated_va_kernel.rs`) emitters (Issue #455).
//!
//! Every rider change (GMDB, finite-balance GMWB, lifetime GLWB, GMAB, GMMB,
//! GMIB LumpSum / LifeAnnuityStream) is authored ONCE here and emitted to both
//! `va_inner_loop.wgsl` and `generated_va_kernel.rs`. CI drift tests assert
//! byte-identity between the emitter output and the checked-in files so the
//! GPU shader and the CPU `f64` mirror can never diverge.
//!
//! To regenerate both checked-in files after editing VA mechanics:
//! ```bash
//! cargo test -p actuarial-math --lib gpu::va_kernel_ir::tests::regenerate_va_kernel_files -- --ignored
//! ```

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

use super::ir::builders::{
    add, and, bit_and, bit_or, call, const_f, const_u, div, eq, ge, gt, intrinsic, le, lit_bool,
    lit_f, lit_u, lt, max_e, min_e, mod_e, mul, ne, not, or, select_e, shl, shr, sub, var,
};
use super::ir::emit_rust::{self, RustEmitHooks};
use super::ir::emit_wgsl::{self, WgslEmitHooks};
use super::ir::validate::{self, ValidationContext};
use super::ir::{
    ArithMode, CallContract, DualTypeEnv, Expr, FloatWidth, HelperFn, IntrinsicContract, IrType,
    IrValidationError, NoopDualStmtHooks, PolicyFieldCatalog, Stmt, UnaryOp, fmt_f,
};
use super::mechanics::MechanicId;

/// Ordered hook points within one VA policy month (`step_va_month`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum VaPhase {
    Consideration,
    AnniversaryReset,
    BenefitBaseGrowth,
    Withdrawal,
    WithdrawalPostAdjust,
    SeparateAccountGrowth,
    RiderFees,
    DepletionAndGlwb,
    SubaccountRescale,
    GmabMaturity,
    Benefits,
    MaturityAndExhaustion,
    DecrementsAndFlows,
}

/// Static policy parameter fields shared between `VaGpuPolicy` (WGSL) and
/// `VaPolicyF64` (Rust).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaPolicyField {
    MePlusAdminMonthly,
    FreeWithdrawalPct,
    WithdrawalUtilization,
    InitialGmdbBase,
    InitialLbBase,
    GmdbFeeRate,
    GmdbRollupRate,
    GmdbCapMultiple,
    LbFeeRate,
    LbRollupRate,
    LbCapMultiple,
    WbRateOrGmibRg,
    GmibPvFactor,
    SinglePremium,
    GawaPctInitial,
    MaintenanceExpenseMonthly,
    Sc(u8),
}

impl VaPolicyField {
    const fn name(self) -> &'static str {
        match self {
            Self::MePlusAdminMonthly => "me_plus_admin_monthly",
            Self::FreeWithdrawalPct => "free_withdrawal_pct",
            Self::WithdrawalUtilization => "withdrawal_utilization",
            Self::InitialGmdbBase => "initial_gmdb_base",
            Self::InitialLbBase => "initial_lb_base",
            Self::GmdbFeeRate => "gmdb_fee_rate",
            Self::GmdbRollupRate => "gmdb_rollup_rate",
            Self::GmdbCapMultiple => "gmdb_cap_multiple",
            Self::LbFeeRate => "lb_fee_rate",
            Self::LbRollupRate => "lb_rollup_rate",
            Self::LbCapMultiple => "lb_cap_multiple",
            Self::WbRateOrGmibRg => "wb_rate_or_gmib_rg",
            Self::GmibPvFactor => "gmib_pv_factor",
            Self::SinglePremium => "single_premium",
            Self::GawaPctInitial => "gawa_pct_initial",
            Self::MaintenanceExpenseMonthly => "maintenance_expense_monthly",
            Self::Sc(0) => "sc_0",
            Self::Sc(1) => "sc_1",
            Self::Sc(2) => "sc_2",
            Self::Sc(3) => "sc_3",
            Self::Sc(4) => "sc_4",
            Self::Sc(5) => "sc_5",
            Self::Sc(6) => "sc_6",
            Self::Sc(_) => "sc_7",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "me_plus_admin_monthly" => Self::MePlusAdminMonthly,
            "free_withdrawal_pct" => Self::FreeWithdrawalPct,
            "withdrawal_utilization" => Self::WithdrawalUtilization,
            "initial_gmdb_base" => Self::InitialGmdbBase,
            "initial_lb_base" => Self::InitialLbBase,
            "gmdb_fee_rate" => Self::GmdbFeeRate,
            "gmdb_rollup_rate" => Self::GmdbRollupRate,
            "gmdb_cap_multiple" => Self::GmdbCapMultiple,
            "lb_fee_rate" => Self::LbFeeRate,
            "lb_rollup_rate" => Self::LbRollupRate,
            "lb_cap_multiple" => Self::LbCapMultiple,
            "wb_rate_or_gmib_rg" => Self::WbRateOrGmibRg,
            "gmib_pv_factor" => Self::GmibPvFactor,
            "single_premium" => Self::SinglePremium,
            "gawa_pct_initial" => Self::GawaPctInitial,
            "maintenance_expense_monthly" => Self::MaintenanceExpenseMonthly,
            "sc_0" => Self::Sc(0),
            "sc_1" => Self::Sc(1),
            "sc_2" => Self::Sc(2),
            "sc_3" => Self::Sc(3),
            "sc_4" => Self::Sc(4),
            "sc_5" => Self::Sc(5),
            "sc_6" => Self::Sc(6),
            "sc_7" => Self::Sc(7),
            _ => return None,
        })
    }

    const ALL_CATALOG_ENTRIES: &'static [(&'static str, IrType)] = &[
        ("me_plus_admin_monthly", IrType::Float),
        ("free_withdrawal_pct", IrType::Float),
        ("withdrawal_utilization", IrType::Float),
        ("initial_gmdb_base", IrType::Float),
        ("initial_lb_base", IrType::Float),
        ("gmdb_fee_rate", IrType::Float),
        ("gmdb_rollup_rate", IrType::Float),
        ("gmdb_cap_multiple", IrType::Float),
        ("lb_fee_rate", IrType::Float),
        ("lb_rollup_rate", IrType::Float),
        ("lb_cap_multiple", IrType::Float),
        ("wb_rate_or_gmib_rg", IrType::Float),
        ("gmib_pv_factor", IrType::Float),
        ("single_premium", IrType::Float),
        ("gawa_pct_initial", IrType::Float),
        ("maintenance_expense_monthly", IrType::Float),
        ("sc_0", IrType::Float),
        ("sc_1", IrType::Float),
        ("sc_2", IrType::Float),
        ("sc_3", IrType::Float),
        ("sc_4", IrType::Float),
        ("sc_5", IrType::Float),
        ("sc_6", IrType::Float),
        ("sc_7", IrType::Float),
    ];

    const fn wgsl_expr(self) -> &'static str {
        match self {
            Self::MePlusAdminMonthly => "p.contract0.x",
            Self::FreeWithdrawalPct => "p.contract0.y",
            Self::WithdrawalUtilization => "p.contract0.z",
            Self::InitialGmdbBase => "p.contract0.w",
            Self::InitialLbBase => "p.contract1.x",
            Self::GmdbFeeRate => "p.contract1.y",
            Self::GmdbRollupRate => "p.contract1.z",
            Self::GmdbCapMultiple => "p.contract1.w",
            Self::LbFeeRate => "p.lb0.x",
            Self::LbRollupRate => "p.lb0.y",
            Self::LbCapMultiple => "p.lb0.z",
            Self::WbRateOrGmibRg => "p.lb0.w",
            Self::GmibPvFactor => "p.lb1.x",
            Self::SinglePremium => "p.lb1.y",
            Self::GawaPctInitial => "p.lb1.z",
            Self::MaintenanceExpenseMonthly => "p.lb1.w",
            Self::Sc(0) => "p.sc0.x",
            Self::Sc(1) => "p.sc0.y",
            Self::Sc(2) => "p.sc0.z",
            Self::Sc(3) => "p.sc0.w",
            Self::Sc(4) => "p.sc1.x",
            Self::Sc(5) => "p.sc1.y",
            Self::Sc(6) => "p.sc1.z",
            Self::Sc(_) => "p.sc1.w",
        }
    }

    fn wgsl_expr_mode(self, mode: ArithMode) -> String {
        match mode {
            ArithMode::Primal => self.wgsl_expr().to_string(),
            ArithMode::Dual => match self {
                Self::MePlusAdminMonthly => "seeds.me_plus_admin_monthly".to_string(),
                Self::GmdbFeeRate => "seeds.gmdb_fee_rate".to_string(),
                Self::LbFeeRate => "seeds.lb_fee_rate".to_string(),
                Self::WbRateOrGmibRg => "seeds.wb_rate_or_gmib_rg".to_string(),
                Self::GmibPvFactor => "seeds.gmib_pv_factor".to_string(),
                other => format!("d_const({})", other.wgsl_expr()),
            },
        }
    }

    const fn rust_expr(self) -> &'static str {
        match self {
            Self::MePlusAdminMonthly => "p.me_plus_admin_monthly",
            Self::FreeWithdrawalPct => "p.free_withdrawal_pct",
            Self::WithdrawalUtilization => "p.withdrawal_utilization",
            Self::InitialGmdbBase => "p.initial_gmdb_base",
            Self::InitialLbBase => "p.initial_lb_base",
            Self::GmdbFeeRate => "p.gmdb_fee_rate",
            Self::GmdbRollupRate => "p.gmdb_rollup_rate",
            Self::GmdbCapMultiple => "p.gmdb_cap_multiple",
            Self::LbFeeRate => "p.lb_fee_rate",
            Self::LbRollupRate => "p.lb_rollup_rate",
            Self::LbCapMultiple => "p.lb_cap_multiple",
            Self::WbRateOrGmibRg => "p.wb_rate_or_gmib_rg",
            Self::GmibPvFactor => "p.gmib_pv_factor",
            Self::SinglePremium => "p.single_premium",
            Self::GawaPctInitial => "p.gawa_pct_initial",
            Self::MaintenanceExpenseMonthly => "p.maintenance_expense_monthly",
            Self::Sc(0) => "p.sc[0]",
            Self::Sc(1) => "p.sc[1]",
            Self::Sc(2) => "p.sc[2]",
            Self::Sc(3) => "p.sc[3]",
            Self::Sc(4) => "p.sc[4]",
            Self::Sc(5) => "p.sc[5]",
            Self::Sc(6) => "p.sc[6]",
            Self::Sc(_) => "p.sc[7]",
        }
    }

    fn rust_expr_mode(self, mode: ArithMode) -> String {
        match mode {
            ArithMode::Primal => self.rust_expr().to_string(),
            ArithMode::Dual => match self {
                Self::MePlusAdminMonthly => "seeds.me_plus_admin_monthly".to_string(),
                Self::GmdbFeeRate => "seeds.gmdb_fee_rate".to_string(),
                Self::LbFeeRate => "seeds.lb_fee_rate".to_string(),
                Self::WbRateOrGmibRg => "seeds.wb_rate_or_gmib_rg".to_string(),
                Self::GmibPvFactor => "seeds.gmib_pv_factor".to_string(),
                other => format!("Dual::<f64, N>::constant({})", other.rust_expr()),
            },
        }
    }
}

/// Static call contracts for all VA helper functions invoked via [`Expr::Call`].
const VA_CALL_CONTRACTS: &[CallContract] = &[
    CallContract::finite("freq_falls_due", 2),
    CallContract {
        name: "freq_per_year",
        arg_count: 1,
        preserves_finite: true,
        always_nonzero: true,
    },
    CallContract::finite("sc_rate_for_year", 1),
    CallContract::finite("apply_growth", 13),
    CallContract::finite("va_table_index", 4),
];

/// Static contracts for VA separate-account intrinsic statements invoked via [`Stmt::Intrinsic`].
const VA_INTRINSIC_CONTRACTS: &[IntrinsicContract] = &[
    IntrinsicContract::finite("va_sa_add_prem", 1),
    IntrinsicContract::finite("va_sa_zero", 0),
    IntrinsicContract::finite("va_sa_growth", 4),
    IntrinsicContract::finite("va_sa_rescale", 5),
];

fn va_policy_field_catalog() -> PolicyFieldCatalog {
    PolicyFieldCatalog::from_entries(VaPolicyField::ALL_CATALOG_ENTRIES)
}

fn va_validation_context(catalog: &PolicyFieldCatalog) -> ValidationContext<'_> {
    ValidationContext {
        policy_fields: Some(catalog),
        call_contracts: VA_CALL_CONTRACTS,
        intrinsic_contracts: VA_INTRINSIC_CONTRACTS,
        initial_nonzero: &[],
    }
}

/// Single-source IR definition of a shared VA helper function emitted to both
/// WGSL (`va_inner_loop.wgsl`) and Rust `f64` (`generated_va_kernel.rs`) (B1).
#[derive(Debug, Clone)]
pub struct VaHelperFn {
    pub name: &'static str,
    pub takes_policy: bool,
    pub params: Vec<(&'static str, IrType)>,
    pub ret: IrType,
    pub body: Vec<Stmt>,
}

/// Mandatory finiteness / bounded-magnitude contract for each VA mechanic.
///
/// `va_inner_sp` reduces policy PVs in `f32` workgroup shared memory (zero
/// `i32` fixed-point atomics, so no `i32` overflow). Each mechanic must still
/// declare either [`VaFinitenessContract::BoundedCashFlow`] (naming its
/// worst-case per-month dollar envelope and finiteness invariant) or
/// [`VaFinitenessContract::None`] (permitted ONLY when static IR inspection
/// proves the mechanic neither emits claims/fees nor increases `av`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaFinitenessContract {
    None {
        rationale: &'static str,
    },
    BoundedCashFlow {
        envelope_description: &'static str,
        preserves_f32_finite: bool,
    },
}

/// Self-contained specification of one VA kernel mechanic.
#[derive(Debug, Clone)]
pub struct VaKernelMechanic {
    pub id: MechanicId,
    pub phases: Vec<(VaPhase, Vec<Stmt>)>,
    pub finiteness: VaFinitenessContract,
}

/// Assembled, statically validated VA month-step specification.
#[derive(Debug, Clone)]
pub struct VaKernelSpec {
    pub mechanics: Vec<MechanicId>,
    pub helpers: Vec<VaHelperFn>,
    pub annuitized_body: Vec<Stmt>,
    pub month_body: Vec<Stmt>,
}

// ── Concise VA AST Builder Helpers ──────────────────────────────────────

fn lit_b(v: bool) -> Expr {
    lit_bool(v)
}
fn pol(f: VaPolicyField) -> Expr {
    Expr::Policy(f.name())
}
fn c_u(name: &'static str) -> Expr {
    const_u(name)
}
fn c_f(name: &'static str) -> Expr {
    const_f(name)
}
fn rem(a: Expr, b: Expr) -> Expr {
    mod_e(a, b)
}
fn sa_add_prem(prem: Expr) -> Stmt {
    intrinsic("va_sa_add_prem", vec![prem])
}
fn sa_zero() -> Stmt {
    intrinsic("va_sa_zero", vec![])
}
fn sa_growth(
    av_before: &'static str,
    reb_var: &'static str,
    month_var: &'static str,
    target_var: &'static str,
) -> Stmt {
    intrinsic(
        "va_sa_growth",
        vec![
            var(av_before),
            var(reb_var),
            var(month_var),
            var(target_var),
        ],
    )
}
fn sa_rescale(
    av_var: &'static str,
    reb_var: &'static str,
    only_when_unblended: bool,
    min_sum_threshold: f64,
    fallback_to_alloc: bool,
) -> Stmt {
    intrinsic(
        "va_sa_rescale",
        vec![
            var(av_var),
            var(reb_var),
            lit_bool(only_when_unblended),
            lit_f(min_sum_threshold),
            lit_bool(fallback_to_alloc),
        ],
    )
}

// ── Composable VA Mechanics (all 7 `MechanicId::ALL_VA`) ────────────────

/// Core VA separate-account mechanics: month-1 consideration, free-withdrawal
/// allowance, discretionary withdrawal, surrender charge lookup, 7-class
/// separate-account growth & rebalancing, M&E/admin charges, post-fee
/// subaccount rescale, mortality/lapse decrements, and flow accounting.
pub fn va_separate_account_mechanic() -> VaKernelMechanic {
    VaKernelMechanic {
        id: MechanicId::VaSeparateAccount,
        phases: vec![
            (
                VaPhase::Consideration,
                vec![
                    Stmt::Comment("1. Consideration (month 1 single premium)."),
                    Stmt::If {
                        cond: and(
                            eq(var("month"), lit_u(1)),
                            gt(pol(VaPolicyField::SinglePremium), lit_f(0.0)),
                        ),
                        then_body: vec![
                            Stmt::Let {
                                name: "prem",
                                expr: pol(VaPolicyField::SinglePremium),
                            },
                            Stmt::Assign {
                                name: "av",
                                expr: add(var("av"), var("prem")),
                            },
                            sa_add_prem(var("prem")),
                            Stmt::If {
                                cond: var("gmdb_elected"),
                                then_body: vec![
                                    Stmt::Assign {
                                        name: "gmdb_base",
                                        expr: add(var("gmdb_base"), var("prem")),
                                    },
                                    Stmt::If {
                                        cond: le(var("initial_gmdb"), lit_f(0.0)),
                                        then_body: vec![Stmt::Assign {
                                            name: "initial_gmdb",
                                            expr: var("gmdb_base"),
                                        }],
                                        else_body: vec![],
                                    },
                                ],
                                else_body: vec![],
                            },
                            Stmt::If {
                                cond: ne(var("lb_kind"), lit_u(0)),
                                then_body: vec![
                                    Stmt::Assign {
                                        name: "lb_base",
                                        expr: add(var("lb_base"), var("prem")),
                                    },
                                    Stmt::If {
                                        cond: le(var("initial_lb"), lit_f(0.0)),
                                        then_body: vec![Stmt::Assign {
                                            name: "initial_lb",
                                            expr: var("lb_base"),
                                        }],
                                        else_body: vec![],
                                    },
                                    Stmt::If {
                                        cond: eq(var("lb_kind"), lit_u(1)),
                                        then_body: vec![Stmt::Assign {
                                            name: "gmwb_bal_or_gawa",
                                            expr: add(var("gmwb_bal_or_gawa"), var("prem")),
                                        }],
                                        else_body: vec![],
                                    },
                                    Stmt::If {
                                        cond: and(
                                            ge(var("lb_kind"), lit_u(3)),
                                            eq(var("maturity_month"), lit_u(0)),
                                        ),
                                        then_body: vec![Stmt::Assign {
                                            name: "maturity_month",
                                            expr: var("rider_term_months"),
                                        }],
                                        else_body: vec![],
                                    },
                                ],
                                else_body: vec![],
                            },
                        ],
                        else_body: vec![],
                    },
                ],
            ),
            (
                VaPhase::AnniversaryReset,
                vec![
                    Stmt::Comment("2. Anniversary free-withdrawal reset."),
                    Stmt::If {
                        cond: var("anniversary"),
                        then_body: vec![
                            Stmt::Assign {
                                name: "free_wd_base",
                                expr: var("av"),
                            },
                            Stmt::Assign {
                                name: "free_wd_rem",
                                expr: mul(
                                    pol(VaPolicyField::FreeWithdrawalPct),
                                    var("free_wd_base"),
                                ),
                            },
                        ],
                        else_body: vec![],
                    },
                ],
            ),
            (
                VaPhase::Withdrawal,
                vec![
                    Stmt::Comment(
                        "4. Withdrawal (default elective withdrawal when not GMWB/GLWB).",
                    ),
                    Stmt::Let {
                        name: "av_before_wd",
                        expr: var("av"),
                    },
                    Stmt::Var {
                        name: "gmwb_shortfall",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                    Stmt::Var {
                        name: "w",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                    Stmt::Var {
                        name: "guaranteed",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                    Stmt::Var {
                        name: "excess",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                    Stmt::If {
                        cond: and(ne(var("lb_kind"), lit_u(1)), ne(var("lb_kind"), lit_u(2))),
                        then_body: vec![
                            Stmt::Let {
                                name: "requested",
                                expr: mul(
                                    pol(VaPolicyField::WithdrawalUtilization),
                                    var("free_wd_rem"),
                                ),
                            },
                            Stmt::Let {
                                name: "wd",
                                expr: max_e(
                                    min_e(var("requested"), var("av_before_wd")),
                                    lit_f(0.0),
                                ),
                            },
                            Stmt::Assign {
                                name: "w",
                                expr: var("wd"),
                            },
                            Stmt::Assign {
                                name: "excess",
                                expr: max_e(sub(var("wd"), var("free_wd_rem")), lit_f(0.0)),
                            },
                        ],
                        else_body: vec![],
                    },
                ],
            ),
            (
                VaPhase::WithdrawalPostAdjust,
                vec![
                    Stmt::Let {
                        name: "sc_rate",
                        expr: call("sc_rate_for_year", vec![var("year")]),
                    },
                    Stmt::Let {
                        name: "wd_charge",
                        expr: mul(var("sc_rate"), var("excess")),
                    },
                    Stmt::Assign {
                        name: "av",
                        expr: sub(var("av"), var("w")),
                    },
                    Stmt::Assign {
                        name: "free_wd_rem",
                        expr: max_e(
                            sub(var("free_wd_rem"), sub(var("w"), var("guaranteed"))),
                            lit_f(0.0),
                        ),
                    },
                ],
            ),
            (
                VaPhase::SeparateAccountGrowth,
                vec![
                    Stmt::Comment("5. Separate-account growth & contract charges."),
                    Stmt::Let {
                        name: "av_before_growth",
                        expr: var("av"),
                    },
                    Stmt::Var {
                        name: "av_after_fund",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                    sa_growth("av_before_growth", "reb", "month", "av_after_fund"),
                    Stmt::Let {
                        name: "charge_factor",
                        expr: sub(lit_f(1.0), pol(VaPolicyField::MePlusAdminMonthly)),
                    },
                    Stmt::Let {
                        name: "av_after_charges",
                        expr: max_e(mul(var("av_after_fund"), var("charge_factor")), lit_f(0.0)),
                    },
                    Stmt::Let {
                        name: "contract_charges",
                        expr: sub(var("av_after_fund"), var("av_after_charges")),
                    },
                    Stmt::Assign {
                        name: "av",
                        expr: var("av_after_charges"),
                    },
                ],
            ),
            (
                VaPhase::RiderFees,
                vec![
                    Stmt::Comment("6. Rider fees."),
                    Stmt::Var {
                        name: "gmdb_fee",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                    Stmt::Var {
                        name: "lb_fee_active",
                        ty: IrType::Bool,
                        expr: lit_b(false),
                    },
                    Stmt::Var {
                        name: "lb_fee",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                ],
            ),
            (
                VaPhase::DepletionAndGlwb,
                vec![
                    Stmt::Comment("7. Depletion & GLWB/GMWB insurer payment."),
                    Stmt::Var {
                        name: "glwb_payment",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                ],
            ),
            (
                VaPhase::SubaccountRescale,
                vec![
                    Stmt::Comment("Rescale subaccounts after charges & fees."),
                    sa_rescale("av", "reb", true, 0.0, false),
                ],
            ),
            (
                VaPhase::GmabMaturity,
                vec![
                    Stmt::Comment("8. GMAB maturity event."),
                    Stmt::Var {
                        name: "gmab_topup",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                    Stmt::Let {
                        name: "at_maturity",
                        expr: and(
                            gt(var("maturity_month"), lit_u(0)),
                            ge(var("month"), var("maturity_month")),
                        ),
                    },
                ],
            ),
            (
                VaPhase::Benefits,
                vec![
                    Stmt::Comment("9. Death benefit & surrender charge."),
                    Stmt::Let {
                        name: "is_depleted",
                        expr: ne(bit_and(var("flags"), c_u("FLAG_DEPLETED")), lit_u(0)),
                    },
                    Stmt::Var {
                        name: "death_benefit",
                        ty: IrType::Float,
                        expr: var("av"),
                    },
                    Stmt::If {
                        cond: and(var("is_depleted"), ne(var("lb_kind"), lit_u(1))),
                        then_body: vec![Stmt::Assign {
                            name: "death_benefit",
                            expr: lit_f(0.0),
                        }],
                        else_body: vec![Stmt::If {
                            cond: var("gmdb_elected"),
                            then_body: vec![Stmt::Assign {
                                name: "death_benefit",
                                expr: max_e(var("av"), var("gmdb_base")),
                            }],
                            else_body: vec![],
                        }],
                    },
                    Stmt::Let {
                        name: "surrender_charge",
                        expr: mul(
                            var("sc_rate"),
                            max_e(sub(var("av"), var("free_wd_rem")), lit_f(0.0)),
                        ),
                    },
                    Stmt::Let {
                        name: "av_pre_mat",
                        expr: var("av"),
                    },
                ],
            ),
            (
                VaPhase::MaturityAndExhaustion,
                vec![
                    Stmt::Comment("10. Maturity / annuitization / exhaustion."),
                    Stmt::Var {
                        name: "maturity_benefit",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                    Stmt::Var {
                        name: "gmib_payment",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                    Stmt::Var {
                        name: "glwb_maturity_payment",
                        ty: IrType::Float,
                        expr: lit_f(0.0),
                    },
                    Stmt::Var {
                        name: "retire_after",
                        ty: IrType::Bool,
                        expr: lit_b(false),
                    },
                    Stmt::Var {
                        name: "maturity_handled",
                        ty: IrType::Bool,
                        expr: lit_b(false),
                    },
                ],
            ),
            (
                VaPhase::DecrementsAndFlows,
                vec![
                    Stmt::If {
                        cond: not(var("maturity_handled")),
                        then_body: vec![
                            Stmt::Var {
                                name: "guarantee_owed",
                                ty: IrType::Bool,
                                expr: lit_b(false),
                            },
                            Stmt::If {
                                cond: eq(var("lb_kind"), lit_u(1)),
                                then_body: vec![Stmt::Assign {
                                    name: "guarantee_owed",
                                    expr: gt(var("gmwb_bal_or_gawa"), lit_f(1e-3)),
                                }],
                                else_body: vec![Stmt::If {
                                    cond: eq(var("lb_kind"), lit_u(2)),
                                    then_body: vec![Stmt::Assign {
                                        name: "guarantee_owed",
                                        expr: and(
                                            var("is_depleted"),
                                            or(
                                                ge(var("issue_age"), var("for_life_min_age")),
                                                gt(var("lb_base"), lit_f(0.0)),
                                            ),
                                        ),
                                    }],
                                    else_body: vec![],
                                }],
                            },
                            Stmt::Let {
                                name: "lb_active_base",
                                expr: select_e(
                                    and(
                                        eq(var("lb_kind"), lit_u(3)),
                                        eq(var("maturity_month"), lit_u(0)),
                                    ),
                                    lit_f(0.0),
                                    var("lb_base"),
                                ),
                            },
                            Stmt::If {
                                cond: and(
                                    and(
                                        le(var("av"), lit_f(0.0)),
                                        le(var("gmdb_base"), lit_f(0.0)),
                                    ),
                                    and(
                                        le(var("lb_active_base"), lit_f(0.0)),
                                        not(var("guarantee_owed")),
                                    ),
                                ),
                                then_body: vec![Stmt::Assign {
                                    name: "retire_after",
                                    expr: lit_b(true),
                                }],
                                else_body: vec![],
                            },
                        ],
                        else_body: vec![],
                    },
                    Stmt::Comment("11. Decrements (deaths first, then lapses)."),
                    Stmt::Let {
                        name: "deaths",
                        expr: mul(var("bom"), var("q_m")),
                    },
                    Stmt::Let {
                        name: "after_death",
                        expr: sub(var("bom"), var("deaths")),
                    },
                    Stmt::Let {
                        name: "lapses",
                        expr: mul(var("after_death"), var("w_m_base")),
                    },
                    Stmt::Let {
                        name: "eom",
                        expr: sub(var("after_death"), var("lapses")),
                    },
                    Stmt::Comment("12. Guarantee claims & fees."),
                    Stmt::Let {
                        name: "db_excess",
                        expr: max_e(sub(var("death_benefit"), var("av_pre_mat")), lit_f(0.0)),
                    },
                    Stmt::Let {
                        name: "mat_excess",
                        expr: max_e(sub(var("maturity_benefit"), var("av_pre_mat")), lit_f(0.0)),
                    },
                    Stmt::Let {
                        name: "guarantee_claims",
                        expr: add(
                            add(
                                mul(var("deaths"), var("db_excess")),
                                mul(var("bom"), add(var("glwb_payment"), var("gmab_topup"))),
                            ),
                            mul(
                                var("eom"),
                                add(
                                    add(var("mat_excess"), var("gmib_payment")),
                                    var("glwb_maturity_payment"),
                                ),
                            ),
                        ),
                    },
                    Stmt::Let {
                        name: "rider_fees",
                        expr: mul(var("bom"), add(var("gmdb_fee"), var("lb_fee"))),
                    },
                    Stmt::Let {
                        name: "total_fees",
                        expr: add(
                            mul(
                                var("bom"),
                                add(
                                    add(var("contract_charges"), var("gmdb_fee")),
                                    add(var("lb_fee"), var("wd_charge")),
                                ),
                            ),
                            mul(var("lapses"), var("surrender_charge")),
                        ),
                    },
                    Stmt::Let {
                        name: "expenses",
                        expr: mul(var("bom"), pol(VaPolicyField::MaintenanceExpenseMonthly)),
                    },
                    Stmt::Var {
                        name: "next_inforce",
                        ty: IrType::Float,
                        expr: var("eom"),
                    },
                    Stmt::If {
                        cond: or(var("retire_after"), le(var("eom"), c_f("INFORCE_FLOOR"))),
                        then_body: vec![
                            Stmt::Assign {
                                name: "next_inforce",
                                expr: lit_f(0.0),
                            },
                            Stmt::Assign {
                                name: "flags",
                                expr: bit_or(var("flags"), c_u("FLAG_RETIRED")),
                            },
                        ],
                        else_body: vec![],
                    },
                ],
            ),
        ],
        finiteness: VaFinitenessContract::BoundedCashFlow {
            envelope_description: "Separate-account AV bounded by opening AV + single premium compounded by scenario returns; charges capped at AV; decrements in [0, 1].",
            preserves_f32_finite: true,
        },
    }
}

/// Guaranteed Minimum Death Benefit (`VaGmdb`) mechanic: benefit-base growth,
/// pro-rata withdrawal adjustment, and GMDB rider fee deduction.
pub fn va_gmdb_mechanic() -> VaKernelMechanic {
    VaKernelMechanic {
        id: MechanicId::VaGmdb,
        phases: vec![
            (
                VaPhase::BenefitBaseGrowth,
                vec![
                    Stmt::Comment("3. Benefit-base growth (GMDB & living benefits)."),
                    Stmt::If {
                        cond: var("gmdb_elected"),
                        then_body: vec![Stmt::Assign {
                            name: "gmdb_base",
                            expr: call(
                                "apply_growth",
                                vec![
                                    var("gmdb_growth_kind"),
                                    var("gmdb_step_freq"),
                                    var("gmdb_stop_age"),
                                    var("gmdb_stop_on_wd"),
                                    pol(VaPolicyField::GmdbRollupRate),
                                    pol(VaPolicyField::GmdbCapMultiple),
                                    var("gmdb_base"),
                                    var("av"),
                                    var("initial_gmdb"),
                                    var("month"),
                                    var("anniversary"),
                                    var("attained_age"),
                                    var("has_wd"),
                                ],
                            ),
                        }],
                        else_body: vec![],
                    },
                ],
            ),
            (
                VaPhase::WithdrawalPostAdjust,
                vec![Stmt::If {
                    cond: and(var("gmdb_elected"), gt(var("av_before_wd"), lit_f(0.0))),
                    then_body: vec![Stmt::Assign {
                        name: "gmdb_base",
                        expr: mul(
                            var("gmdb_base"),
                            sub(lit_f(1.0), div(var("w"), var("av_before_wd"))),
                        ),
                    }],
                    else_body: vec![],
                }],
            ),
            (
                VaPhase::RiderFees,
                vec![Stmt::If {
                    cond: and(
                        and(
                            var("gmdb_elected"),
                            gt(pol(VaPolicyField::GmdbFeeRate), lit_f(0.0)),
                        ),
                        call("freq_falls_due", vec![var("gmdb_fee_freq"), var("month")]),
                    ),
                    then_body: vec![
                        Stmt::Let {
                            name: "base",
                            expr: select_e(
                                eq(var("gmdb_fee_basis"), lit_u(1)),
                                var("av"),
                                var("gmdb_base"),
                            ),
                        },
                        Stmt::Assign {
                            name: "gmdb_fee",
                            expr: min_e(
                                mul(
                                    div(
                                        pol(VaPolicyField::GmdbFeeRate),
                                        call("freq_per_year", vec![var("gmdb_fee_freq")]),
                                    ),
                                    var("base"),
                                ),
                                var("av"),
                            ),
                        },
                        Stmt::Assign {
                            name: "av",
                            expr: sub(var("av"), var("gmdb_fee")),
                        },
                    ],
                    else_body: vec![],
                }],
            ),
        ],
        finiteness: VaFinitenessContract::BoundedCashFlow {
            envelope_description: "GMDB death excess bounded by max(gmdb_base - av, 0) * q_m; GMDB fee capped at av.",
            preserves_f32_finite: true,
        },
    }
}

/// Finite-balance GMWB (`lb_kind == 1`) mechanic: anniversary scheduled
/// withdrawal, shortfall insurer payment, depletion flag, fee gating, and
/// maturity settlement.
pub fn va_finite_gmwb_mechanic() -> VaKernelMechanic {
    VaKernelMechanic {
        id: MechanicId::VaFiniteGmwb,
        phases: vec![
            (
                VaPhase::Withdrawal,
                vec![Stmt::If {
                    cond: eq(var("lb_kind"), lit_u(1)),
                    then_body: vec![
                        Stmt::Let {
                            name: "due_now",
                            expr: and(
                                and(var("anniversary"), gt(var("month"), lit_u(1))),
                                and(
                                    ge(var("attained_age"), var("wd_start_age")),
                                    and(
                                        gt(var("gmwb_bal_or_gawa"), lit_f(1e-3)),
                                        gt(var("lb_base"), lit_f(0.0)),
                                    ),
                                ),
                            ),
                        },
                        Stmt::If {
                            cond: var("due_now"),
                            then_body: vec![
                                Stmt::Assign {
                                    name: "flags",
                                    expr: bit_or(var("flags"), c_u("FLAG_HAS_WITHDRAWN")),
                                },
                                Stmt::Let {
                                    name: "wag",
                                    expr: mul(var("lb_base"), pol(VaPolicyField::WbRateOrGmibRg)),
                                },
                                Stmt::Let {
                                    name: "wa",
                                    expr: max_e(
                                        min_e(var("wag"), var("gmwb_bal_or_gawa")),
                                        lit_f(0.0),
                                    ),
                                },
                                Stmt::Assign {
                                    name: "gawa_rem_or_pay",
                                    expr: var("wag"),
                                },
                                Stmt::Assign {
                                    name: "gmwb_bal_or_gawa",
                                    expr: max_e(
                                        sub(var("gmwb_bal_or_gawa"), var("wa")),
                                        lit_f(0.0),
                                    ),
                                },
                                Stmt::If {
                                    cond: lt(var("gmwb_bal_or_gawa"), lit_f(1e-3)),
                                    then_body: vec![
                                        Stmt::Assign {
                                            name: "gmwb_bal_or_gawa",
                                            expr: lit_f(0.0),
                                        },
                                        Stmt::Assign {
                                            name: "lb_base",
                                            expr: lit_f(0.0),
                                        },
                                    ],
                                    else_body: vec![],
                                },
                                Stmt::Let {
                                    name: "from_av",
                                    expr: max_e(min_e(var("wa"), var("av_before_wd")), lit_f(0.0)),
                                },
                                Stmt::Assign {
                                    name: "gmwb_shortfall",
                                    expr: max_e(sub(var("wa"), var("from_av")), lit_f(0.0)),
                                },
                                Stmt::Assign {
                                    name: "w",
                                    expr: var("from_av"),
                                },
                                Stmt::Assign {
                                    name: "guaranteed",
                                    expr: var("from_av"),
                                },
                            ],
                            else_body: vec![],
                        },
                    ],
                    else_body: vec![],
                }],
            ),
            (
                VaPhase::RiderFees,
                vec![Stmt::If {
                    cond: eq(var("lb_kind"), lit_u(1)),
                    then_body: vec![Stmt::Assign {
                        name: "lb_fee_active",
                        expr: and(
                            eq(bit_and(var("flags"), c_u("FLAG_DEPLETED")), lit_u(0)),
                            or(
                                gt(var("lb_base"), lit_f(0.0)),
                                gt(var("gmwb_bal_or_gawa"), lit_f(0.0)),
                            ),
                        ),
                    }],
                    else_body: vec![],
                }],
            ),
            (
                VaPhase::DepletionAndGlwb,
                vec![
                    Stmt::If {
                        cond: and(
                            eq(var("lb_kind"), lit_u(1)),
                            and(
                                eq(bit_and(var("flags"), c_u("FLAG_DEPLETED")), lit_u(0)),
                                le(var("av"), c_f("AV_DEPLETION_THRESHOLD")),
                            ),
                        ),
                        then_body: vec![Stmt::Assign {
                            name: "flags",
                            expr: bit_or(var("flags"), c_u("FLAG_DEPLETED")),
                        }],
                        else_body: vec![],
                    },
                    Stmt::If {
                        cond: eq(var("lb_kind"), lit_u(1)),
                        then_body: vec![Stmt::Assign {
                            name: "glwb_payment",
                            expr: var("gmwb_shortfall"),
                        }],
                        else_body: vec![],
                    },
                ],
            ),
            (
                VaPhase::MaturityAndExhaustion,
                vec![Stmt::If {
                    cond: and(var("at_maturity"), eq(var("lb_kind"), lit_u(1))),
                    then_body: vec![
                        Stmt::Assign {
                            name: "glwb_maturity_payment",
                            expr: max_e(sub(var("gmwb_bal_or_gawa"), var("av")), lit_f(0.0)),
                        },
                        Stmt::Assign {
                            name: "maturity_benefit",
                            expr: var("av"),
                        },
                        Stmt::Assign {
                            name: "gmwb_bal_or_gawa",
                            expr: lit_f(0.0),
                        },
                        Stmt::Assign {
                            name: "lb_base",
                            expr: lit_f(0.0),
                        },
                        Stmt::Assign {
                            name: "retire_after",
                            expr: lit_b(true),
                        },
                        Stmt::Assign {
                            name: "maturity_handled",
                            expr: lit_b(true),
                        },
                    ],
                    else_body: vec![],
                }],
            ),
        ],
        finiteness: VaFinitenessContract::BoundedCashFlow {
            envelope_description: "GMWB shortfall and maturity payout bounded by remaining finite gmwb_balance.",
            preserves_f32_finite: true,
        },
    }
}

/// Lifetime GLWB (`lb_kind == 2`) mechanic: shared living-benefit base growth,
/// anniversary GAWA reset, guaranteed withdrawal & excess pro-rata scaling,
/// depletion transition, and post-depletion lifetime insurer payout.
pub fn va_lifetime_glwb_mechanic() -> VaKernelMechanic {
    VaKernelMechanic {
        id: MechanicId::VaLifetimeGlwb,
        phases: vec![
            (
                VaPhase::AnniversaryReset,
                vec![Stmt::If {
                    cond: and(var("anniversary"), eq(var("lb_kind"), lit_u(2))),
                    then_body: vec![Stmt::Assign {
                        name: "gawa_rem_or_pay",
                        expr: var("gmwb_bal_or_gawa"),
                    }],
                    else_body: vec![],
                }],
            ),
            (
                VaPhase::BenefitBaseGrowth,
                vec![Stmt::If {
                    cond: and(
                        ne(var("lb_kind"), lit_u(0)),
                        or(
                            ne(var("lb_kind"), lit_u(3)),
                            gt(var("maturity_month"), lit_u(0)),
                        ),
                    ),
                    then_body: vec![
                        Stmt::Let {
                            name: "prev_lb",
                            expr: var("lb_base"),
                        },
                        Stmt::Assign {
                            name: "lb_base",
                            expr: call(
                                "apply_growth",
                                vec![
                                    var("lb_growth_kind"),
                                    var("lb_step_freq"),
                                    var("lb_stop_age"),
                                    var("lb_stop_on_wd"),
                                    pol(VaPolicyField::LbRollupRate),
                                    pol(VaPolicyField::LbCapMultiple),
                                    var("lb_base"),
                                    var("av"),
                                    var("initial_lb"),
                                    var("month"),
                                    var("anniversary"),
                                    var("attained_age"),
                                    var("has_wd"),
                                ],
                            ),
                        },
                        Stmt::If {
                            cond: and(
                                and(eq(var("lb_kind"), lit_u(1)), not(var("has_wd"))),
                                and(
                                    gt(var("lb_base"), var("prev_lb")),
                                    gt(var("gmwb_bal_or_gawa"), lit_f(0.0)),
                                ),
                            ),
                            then_body: vec![Stmt::Assign {
                                name: "gmwb_bal_or_gawa",
                                expr: add(
                                    var("gmwb_bal_or_gawa"),
                                    sub(var("lb_base"), var("prev_lb")),
                                ),
                            }],
                            else_body: vec![],
                        },
                        Stmt::If {
                            cond: and(
                                eq(var("lb_kind"), lit_u(2)),
                                and(var("has_wd"), gt(var("lb_base"), var("prev_lb"))),
                            ),
                            then_body: vec![
                                Stmt::Assign {
                                    name: "gmwb_bal_or_gawa",
                                    expr: mul(pol(VaPolicyField::GawaPctInitial), var("lb_base")),
                                },
                                Stmt::If {
                                    cond: var("anniversary"),
                                    then_body: vec![Stmt::Assign {
                                        name: "gawa_rem_or_pay",
                                        expr: var("gmwb_bal_or_gawa"),
                                    }],
                                    else_body: vec![],
                                },
                            ],
                            else_body: vec![],
                        },
                    ],
                    else_body: vec![],
                }],
            ),
            (
                VaPhase::Withdrawal,
                vec![Stmt::If {
                    cond: eq(var("lb_kind"), lit_u(2)),
                    then_body: vec![
                        Stmt::Let {
                            name: "due",
                            expr: and(
                                and(not(var("was_depleted")), var("anniversary")),
                                and(
                                    ge(var("attained_age"), var("wd_start_age")),
                                    gt(var("lb_base"), lit_f(0.0)),
                                ),
                            ),
                        },
                        Stmt::If {
                            cond: var("due"),
                            then_body: vec![
                                Stmt::If {
                                    cond: or(
                                        eq(
                                            bit_and(var("flags"), c_u("FLAG_HAS_WITHDRAWN")),
                                            lit_u(0),
                                        ),
                                        le(var("gmwb_bal_or_gawa"), lit_f(0.0)),
                                    ),
                                    then_body: vec![
                                        Stmt::Assign {
                                            name: "gmwb_bal_or_gawa",
                                            expr: mul(
                                                pol(VaPolicyField::GawaPctInitial),
                                                var("lb_base"),
                                            ),
                                        },
                                        Stmt::Assign {
                                            name: "gawa_rem_or_pay",
                                            expr: var("gmwb_bal_or_gawa"),
                                        },
                                        Stmt::Assign {
                                            name: "flags",
                                            expr: bit_or(var("flags"), c_u("FLAG_HAS_WITHDRAWN")),
                                        },
                                    ],
                                    else_body: vec![],
                                },
                                Stmt::Let {
                                    name: "wd",
                                    expr: max_e(
                                        min_e(var("gawa_rem_or_pay"), var("av_before_wd")),
                                        lit_f(0.0),
                                    ),
                                },
                                Stmt::Assign {
                                    name: "w",
                                    expr: var("wd"),
                                },
                                Stmt::Assign {
                                    name: "guaranteed",
                                    expr: var("wd"),
                                },
                            ],
                            else_body: vec![],
                        },
                    ],
                    else_body: vec![],
                }],
            ),
            (
                VaPhase::WithdrawalPostAdjust,
                vec![Stmt::If {
                    cond: eq(var("lb_kind"), lit_u(2)),
                    then_body: vec![
                        Stmt::Let {
                            name: "cv_pre",
                            expr: sub(var("av_before_wd"), var("guaranteed")),
                        },
                        Stmt::Var {
                            name: "factor",
                            ty: IrType::Float,
                            expr: lit_f(1.0),
                        },
                        Stmt::If {
                            cond: and(gt(var("excess"), lit_f(0.0)), gt(var("cv_pre"), lit_f(0.0))),
                            then_body: vec![Stmt::Assign {
                                name: "factor",
                                expr: max_e(
                                    sub(lit_f(1.0), div(var("excess"), var("cv_pre"))),
                                    lit_f(0.0),
                                ),
                            }],
                            else_body: vec![],
                        },
                        Stmt::Assign {
                            name: "lb_base",
                            expr: max_e(
                                mul(sub(var("lb_base"), var("guaranteed")), var("factor")),
                                lit_f(0.0),
                            ),
                        },
                        Stmt::Assign {
                            name: "gmwb_bal_or_gawa",
                            expr: mul(var("gmwb_bal_or_gawa"), var("factor")),
                        },
                        Stmt::Assign {
                            name: "gawa_rem_or_pay",
                            expr: max_e(sub(var("gawa_rem_or_pay"), var("guaranteed")), lit_f(0.0)),
                        },
                    ],
                    else_body: vec![],
                }],
            ),
            (
                VaPhase::RiderFees,
                vec![Stmt::If {
                    cond: eq(var("lb_kind"), lit_u(2)),
                    then_body: vec![Stmt::Assign {
                        name: "lb_fee_active",
                        expr: and(
                            eq(bit_and(var("flags"), c_u("FLAG_DEPLETED")), lit_u(0)),
                            gt(var("lb_base"), lit_f(0.0)),
                        ),
                    }],
                    else_body: vec![],
                }],
            ),
            (
                VaPhase::DepletionAndGlwb,
                vec![
                    Stmt::If {
                        cond: and(
                            eq(var("lb_kind"), lit_u(2)),
                            and(
                                eq(bit_and(var("flags"), c_u("FLAG_DEPLETED")), lit_u(0)),
                                le(var("av"), c_f("AV_DEPLETION_THRESHOLD")),
                            ),
                        ),
                        then_body: vec![Stmt::Assign {
                            name: "flags",
                            expr: bit_or(var("flags"), c_u("FLAG_DEPLETED")),
                        }],
                        else_body: vec![],
                    },
                    Stmt::If {
                        cond: and(
                            eq(var("lb_kind"), lit_u(2)),
                            and(var("was_depleted"), var("anniversary")),
                        ),
                        then_body: vec![Stmt::If {
                            cond: ge(var("issue_age"), var("for_life_min_age")),
                            then_body: vec![Stmt::Assign {
                                name: "glwb_payment",
                                expr: var("gmwb_bal_or_gawa"),
                            }],
                            else_body: vec![
                                Stmt::Let {
                                    name: "pay",
                                    expr: min_e(var("gmwb_bal_or_gawa"), var("lb_base")),
                                },
                                Stmt::Assign {
                                    name: "lb_base",
                                    expr: max_e(sub(var("lb_base"), var("pay")), lit_f(0.0)),
                                },
                                Stmt::Assign {
                                    name: "glwb_payment",
                                    expr: var("pay"),
                                },
                            ],
                        }],
                        else_body: vec![],
                    },
                ],
            ),
        ],
        finiteness: VaFinitenessContract::BoundedCashFlow {
            envelope_description: "GLWB annual insurer payment bounded by gawa_pct_initial * lb_base.",
            preserves_f32_finite: true,
        },
    }
}

/// Guaranteed Minimum Accumulation Benefit (`lb_kind == 3`) mechanic: active
/// fee gating (`maturity_month > 0`) and maturity top-up / optional auto-renewal.
pub fn va_gmab_mechanic() -> VaKernelMechanic {
    VaKernelMechanic {
        id: MechanicId::VaGmab,
        phases: vec![
            (
                VaPhase::RiderFees,
                vec![Stmt::If {
                    cond: eq(var("lb_kind"), lit_u(3)),
                    then_body: vec![Stmt::Assign {
                        name: "lb_fee_active",
                        expr: gt(var("maturity_month"), lit_u(0)),
                    }],
                    else_body: vec![],
                }],
            ),
            (
                VaPhase::GmabMaturity,
                vec![Stmt::If {
                    cond: and(var("at_maturity"), eq(var("lb_kind"), lit_u(3))),
                    then_body: vec![Stmt::If {
                        cond: lt(var("av"), var("lb_base")),
                        then_body: vec![
                            Stmt::Assign {
                                name: "gmab_topup",
                                expr: sub(var("lb_base"), var("av")),
                            },
                            Stmt::Assign {
                                name: "av",
                                expr: var("lb_base"),
                            },
                            sa_rescale("av", "reb", false, 1e-4, true),
                            Stmt::Assign {
                                name: "maturity_month",
                                expr: lit_u(0),
                            },
                        ],
                        else_body: vec![Stmt::If {
                            cond: var("gmab_auto_renew"),
                            then_body: vec![
                                Stmt::Assign {
                                    name: "lb_base",
                                    expr: var("av"),
                                },
                                Stmt::Assign {
                                    name: "maturity_month",
                                    expr: add(var("month"), var("rider_term_months")),
                                },
                            ],
                            else_body: vec![Stmt::Assign {
                                name: "maturity_month",
                                expr: lit_u(0),
                            }],
                        }],
                    }],
                    else_body: vec![],
                }],
            ),
        ],
        finiteness: VaFinitenessContract::BoundedCashFlow {
            envelope_description: "GMAB top-up bounded by max(lb_base - av, 0) once at maturity; post-maturity fee strictly 0.",
            preserves_f32_finite: true,
        },
    }
}

/// Guaranteed Minimum Maturity Benefit (`lb_kind == 4`) mechanic: active fee
/// gating and maturity settlement paying `max(av, lb_base)` before retiring.
pub fn va_gmmb_mechanic() -> VaKernelMechanic {
    VaKernelMechanic {
        id: MechanicId::VaGmmb,
        phases: vec![
            (
                VaPhase::RiderFees,
                vec![Stmt::If {
                    cond: eq(var("lb_kind"), lit_u(4)),
                    then_body: vec![Stmt::Assign {
                        name: "lb_fee_active",
                        expr: lit_b(true),
                    }],
                    else_body: vec![],
                }],
            ),
            (
                VaPhase::MaturityAndExhaustion,
                vec![Stmt::If {
                    cond: and(var("at_maturity"), eq(var("lb_kind"), lit_u(4))),
                    then_body: vec![
                        Stmt::Assign {
                            name: "maturity_benefit",
                            expr: max_e(var("av"), var("lb_base")),
                        },
                        Stmt::Assign {
                            name: "retire_after",
                            expr: lit_b(true),
                        },
                        Stmt::Assign {
                            name: "maturity_handled",
                            expr: lit_b(true),
                        },
                    ],
                    else_body: vec![],
                }],
            ),
        ],
        finiteness: VaFinitenessContract::BoundedCashFlow {
            envelope_description: "GMMB maturity excess bounded by max(lb_base - av, 0) once at maturity.",
            preserves_f32_finite: true,
        },
    }
}

/// Guaranteed Minimum Income Benefit (`lb_kind == 5` LumpSumPv, `lb_kind == 6`
/// LifeAnnuityStream) mechanic: pro-rata withdrawal adjustment, living-benefit
/// fee deduction (shared across `lb_kind != 0`), and maturity/annuitization.
pub fn va_gmib_mechanic() -> VaKernelMechanic {
    VaKernelMechanic {
        id: MechanicId::VaGmib,
        phases: vec![
            (
                VaPhase::WithdrawalPostAdjust,
                vec![Stmt::If {
                    cond: and(
                        and(ge(var("lb_kind"), lit_u(3)), le(var("lb_kind"), lit_u(6))),
                        and(
                            gt(var("av_before_wd"), lit_f(0.0)),
                            gt(var("w"), lit_f(0.0)),
                        ),
                    ),
                    then_body: vec![Stmt::Assign {
                        name: "lb_base",
                        expr: mul(
                            var("lb_base"),
                            max_e(
                                sub(lit_f(1.0), div(var("w"), var("av_before_wd"))),
                                lit_f(0.0),
                            ),
                        ),
                    }],
                    else_body: vec![],
                }],
            ),
            (
                VaPhase::RiderFees,
                vec![
                    Stmt::If {
                        cond: or(eq(var("lb_kind"), lit_u(5)), eq(var("lb_kind"), lit_u(6))),
                        then_body: vec![Stmt::Assign {
                            name: "lb_fee_active",
                            expr: lit_b(true),
                        }],
                        else_body: vec![],
                    },
                    Stmt::If {
                        cond: and(
                            and(
                                var("lb_fee_active"),
                                gt(pol(VaPolicyField::LbFeeRate), lit_f(0.0)),
                            ),
                            call("freq_falls_due", vec![var("lb_fee_freq"), var("month")]),
                        ),
                        then_body: vec![
                            Stmt::Let {
                                name: "base",
                                expr: select_e(
                                    eq(var("lb_fee_basis"), lit_u(1)),
                                    var("av"),
                                    var("lb_base"),
                                ),
                            },
                            Stmt::Assign {
                                name: "lb_fee",
                                expr: min_e(
                                    mul(
                                        div(
                                            pol(VaPolicyField::LbFeeRate),
                                            call("freq_per_year", vec![var("lb_fee_freq")]),
                                        ),
                                        var("base"),
                                    ),
                                    var("av"),
                                ),
                            },
                            Stmt::Assign {
                                name: "av",
                                expr: sub(var("av"), var("lb_fee")),
                            },
                        ],
                        else_body: vec![],
                    },
                ],
            ),
            (
                VaPhase::MaturityAndExhaustion,
                vec![
                    Stmt::If {
                        cond: and(var("at_maturity"), eq(var("lb_kind"), lit_u(5))),
                        then_body: vec![
                            Stmt::Let {
                                name: "v_ib",
                                expr: mul(var("lb_base"), pol(VaPolicyField::GmibPvFactor)),
                            },
                            Stmt::Assign {
                                name: "gmib_payment",
                                expr: max_e(sub(var("v_ib"), var("av")), lit_f(0.0)),
                            },
                            Stmt::Assign {
                                name: "maturity_benefit",
                                expr: var("av"),
                            },
                            Stmt::Assign {
                                name: "retire_after",
                                expr: lit_b(true),
                            },
                            Stmt::Assign {
                                name: "maturity_handled",
                                expr: lit_b(true),
                            },
                        ],
                        else_body: vec![],
                    },
                    Stmt::If {
                        cond: and(var("at_maturity"), eq(var("lb_kind"), lit_u(6))),
                        then_body: vec![
                            Stmt::Let {
                                name: "v_ib",
                                expr: mul(var("lb_base"), pol(VaPolicyField::GmibPvFactor)),
                            },
                            Stmt::If {
                                cond: gt(var("v_ib"), var("av")),
                                then_body: vec![
                                    Stmt::Let {
                                        name: "annual_pay",
                                        expr: mul(
                                            var("lb_base"),
                                            pol(VaPolicyField::WbRateOrGmibRg),
                                        ),
                                    },
                                    Stmt::Assign {
                                        name: "flags",
                                        expr: bit_or(
                                            bit_or(var("flags"), c_u("FLAG_ANNUITIZED")),
                                            shl(
                                                bit_and(var("month"), lit_u(0xFFFF)),
                                                c_u("FLAG_ANNUITIZATION_MONTH_SHIFT"),
                                            ),
                                        ),
                                    },
                                    Stmt::Assign {
                                        name: "gawa_rem_or_pay",
                                        expr: var("annual_pay"),
                                    },
                                    Stmt::Assign {
                                        name: "av",
                                        expr: lit_f(0.0),
                                    },
                                    sa_zero(),
                                    Stmt::Assign {
                                        name: "gmib_payment",
                                        expr: var("annual_pay"),
                                    },
                                ],
                                else_body: vec![
                                    Stmt::Assign {
                                        name: "maturity_benefit",
                                        expr: var("av"),
                                    },
                                    Stmt::Assign {
                                        name: "retire_after",
                                        expr: lit_b(true),
                                    },
                                ],
                            },
                            Stmt::Assign {
                                name: "maturity_handled",
                                expr: lit_b(true),
                            },
                        ],
                        else_body: vec![],
                    },
                ],
            ),
        ],
        finiteness: VaFinitenessContract::BoundedCashFlow {
            envelope_description: "GMIB LumpSum bounded by max(lb_base * gmib_pv_factor - av, 0); LifeAnnuityStream annual payment bounded by lb_base * r_g.",
            preserves_f32_finite: true,
        },
    }
}

/// Ordered list of all 7 VA mechanics comprising `KernelId::VariableAnnuity`.
pub fn va_mechanics() -> Vec<VaKernelMechanic> {
    vec![
        va_separate_account_mechanic(),
        va_gmdb_mechanic(),
        va_finite_gmwb_mechanic(),
        va_lifetime_glwb_mechanic(),
        va_gmab_mechanic(),
        va_gmmb_mechanic(),
        va_gmib_mechanic(),
    ]
}

/// All 5 shared VA helper functions authored ONCE in IR and emitted identically
/// into both `va_inner_loop.wgsl` and `generated_va_kernel.rs` (B1).
pub fn va_helper_fns() -> Vec<VaHelperFn> {
    let since_issue = sub(max_e(var("month"), lit_u(1)), lit_u(1));
    let sc_chain = select_e(
        eq(var("year"), lit_u(1)),
        pol(VaPolicyField::Sc(0)),
        select_e(
            eq(var("year"), lit_u(2)),
            pol(VaPolicyField::Sc(1)),
            select_e(
                eq(var("year"), lit_u(3)),
                pol(VaPolicyField::Sc(2)),
                select_e(
                    eq(var("year"), lit_u(4)),
                    pol(VaPolicyField::Sc(3)),
                    select_e(
                        eq(var("year"), lit_u(5)),
                        pol(VaPolicyField::Sc(4)),
                        select_e(
                            eq(var("year"), lit_u(6)),
                            pol(VaPolicyField::Sc(5)),
                            select_e(
                                eq(var("year"), lit_u(7)),
                                pol(VaPolicyField::Sc(6)),
                                select_e(
                                    eq(var("year"), lit_u(8)),
                                    pol(VaPolicyField::Sc(7)),
                                    lit_f(0.0),
                                ),
                            ),
                        ),
                    ),
                ),
            ),
        ),
    );

    vec![
        VaHelperFn {
            name: "freq_falls_due",
            takes_policy: false,
            params: vec![("freq", IrType::U32), ("month", IrType::U32)],
            ret: IrType::Bool,
            body: vec![
                Stmt::Let {
                    name: "since_issue",
                    expr: since_issue.clone(),
                },
                Stmt::If {
                    cond: eq(var("freq"), lit_u(0)),
                    then_body: vec![Stmt::Return(lit_b(true))],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: eq(var("freq"), lit_u(1)),
                    then_body: vec![Stmt::Return(eq(
                        rem(var("since_issue"), lit_u(3)),
                        lit_u(0),
                    ))],
                    else_body: vec![],
                },
                Stmt::Return(eq(rem(var("since_issue"), lit_u(12)), lit_u(0))),
            ],
        },
        VaHelperFn {
            name: "freq_per_year",
            takes_policy: false,
            params: vec![("freq", IrType::U32)],
            ret: IrType::Float,
            body: vec![
                Stmt::If {
                    cond: eq(var("freq"), lit_u(0)),
                    then_body: vec![Stmt::Return(lit_f(12.0))],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: eq(var("freq"), lit_u(1)),
                    then_body: vec![Stmt::Return(lit_f(4.0))],
                    else_body: vec![],
                },
                Stmt::Return(lit_f(1.0)),
            ],
        },
        VaHelperFn {
            name: "rebalancing_falls_due",
            takes_policy: false,
            params: vec![("reb", IrType::U32), ("month", IrType::U32)],
            ret: IrType::Bool,
            body: vec![
                Stmt::Let {
                    name: "since_issue",
                    expr: since_issue,
                },
                Stmt::If {
                    cond: eq(var("reb"), lit_u(0)),
                    then_body: vec![Stmt::Return(lit_b(true))],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: eq(var("reb"), lit_u(1)),
                    then_body: vec![Stmt::Return(eq(
                        rem(var("since_issue"), lit_u(3)),
                        lit_u(0),
                    ))],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: eq(var("reb"), lit_u(2)),
                    then_body: vec![Stmt::Return(eq(
                        rem(var("since_issue"), lit_u(12)),
                        lit_u(0),
                    ))],
                    else_body: vec![],
                },
                Stmt::Return(eq(var("month"), lit_u(1))),
            ],
        },
        VaHelperFn {
            name: "sc_rate_for_year",
            takes_policy: true,
            params: vec![("year", IrType::U32)],
            ret: IrType::Float,
            body: vec![Stmt::Return(sc_chain)],
        },
        VaHelperFn {
            name: "apply_growth",
            takes_policy: false,
            params: vec![
                ("kind", IrType::U32),
                ("step_freq", IrType::U32),
                ("stop_age", IrType::U32),
                ("stop_on_wd", IrType::Bool),
                ("rate", IrType::Float),
                ("cap_mult", IrType::Float),
                ("base", IrType::Float),
                ("av", IrType::Float),
                ("initial_base", IrType::Float),
                ("month", IrType::U32),
                ("anniversary", IrType::Bool),
                ("attained_age", IrType::U32),
                ("has_withdrawn", IrType::Bool),
            ],
            ret: IrType::Float,
            body: vec![
                Stmt::If {
                    cond: or(le(var("month"), lit_u(1)), eq(var("kind"), lit_u(0))),
                    then_body: vec![Stmt::Return(var("base"))],
                    else_body: vec![],
                },
                Stmt::Let {
                    name: "stopped_age",
                    expr: and(
                        gt(var("stop_age"), lit_u(0)),
                        ge(var("attained_age"), var("stop_age")),
                    ),
                },
                Stmt::If {
                    cond: eq(var("kind"), lit_u(1)),
                    then_body: vec![
                        Stmt::If {
                            cond: or(
                                or(not(var("anniversary")), le(var("base"), lit_f(0.0))),
                                or(
                                    var("stopped_age"),
                                    and(var("stop_on_wd"), var("has_withdrawn")),
                                ),
                            ),
                            then_body: vec![Stmt::Return(var("base"))],
                            else_body: vec![],
                        },
                        Stmt::Var {
                            name: "next_b",
                            ty: IrType::Float,
                            expr: mul(var("base"), add(lit_f(1.0), var("rate"))),
                        },
                        Stmt::If {
                            cond: and(
                                gt(var("cap_mult"), lit_f(0.0)),
                                gt(var("initial_base"), lit_f(0.0)),
                            ),
                            then_body: vec![Stmt::Assign {
                                name: "next_b",
                                expr: min_e(
                                    var("next_b"),
                                    mul(var("initial_base"), var("cap_mult")),
                                ),
                            }],
                            else_body: vec![],
                        },
                        Stmt::Return(max_e(var("next_b"), var("base"))),
                    ],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: eq(var("kind"), lit_u(2)),
                    then_body: vec![
                        Stmt::If {
                            cond: or(
                                not(call("freq_falls_due", vec![var("step_freq"), var("month")])),
                                var("stopped_age"),
                            ),
                            then_body: vec![Stmt::Return(var("base"))],
                            else_body: vec![],
                        },
                        Stmt::Return(max_e(var("base"), var("av"))),
                    ],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: not(var("anniversary")),
                    then_body: vec![Stmt::Return(var("base"))],
                    else_body: vec![],
                },
                Stmt::Var {
                    name: "ru",
                    ty: IrType::Float,
                    expr: var("base"),
                },
                Stmt::If {
                    cond: and(
                        and(gt(var("base"), lit_f(0.0)), not(var("stopped_age"))),
                        not(and(var("stop_on_wd"), var("has_withdrawn"))),
                    ),
                    then_body: vec![
                        Stmt::Assign {
                            name: "ru",
                            expr: mul(var("base"), add(lit_f(1.0), var("rate"))),
                        },
                        Stmt::If {
                            cond: and(
                                gt(var("cap_mult"), lit_f(0.0)),
                                gt(var("initial_base"), lit_f(0.0)),
                            ),
                            then_body: vec![Stmt::Assign {
                                name: "ru",
                                expr: min_e(var("ru"), mul(var("initial_base"), var("cap_mult"))),
                            }],
                            else_body: vec![],
                        },
                        Stmt::Assign {
                            name: "ru",
                            expr: max_e(var("ru"), var("base")),
                        },
                    ],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: var("stopped_age"),
                    then_body: vec![Stmt::Return(var("ru"))],
                    else_body: vec![],
                },
                Stmt::Return(max_e(var("ru"), var("av"))),
            ],
        },
    ]
}

/// Single-source pure scalar VA helpers shared across both primal and Greeks
/// WGSL shaders and Rust `f64` host runners (`va_nested.rs`, `va_greeks.rs`, #618).
pub fn va_common_scalar_helpers() -> Vec<HelperFn> {
    vec![
        HelperFn {
            name_wgsl: "va_state_is_live",
            name_rust: "va_state_is_live_f64",
            params: vec![("flags", IrType::U32), ("inforce", IrType::Float)],
            ret_ty: IrType::Bool,
            body: vec![Stmt::Return(and(
                eq(bit_and(var("flags"), c_u("FLAG_RETIRED")), lit_u(0)),
                gt(var("inforce"), c_f("INFORCE_FLOOR")),
            ))],
        },
        HelperFn {
            name_wgsl: "va_table_index",
            name_rust: "va_table_index_u32",
            params: vec![
                ("offset", IrType::U32),
                ("cell", IrType::U32),
                ("stride", IrType::U32),
                ("policy_month", IrType::U32),
            ],
            ret_ty: IrType::U32,
            body: vec![
                Stmt::Let {
                    name: "yr",
                    expr: min_e(
                        div(
                            sub(max_e(var("policy_month"), lit_u(1)), lit_u(1)),
                            lit_u(12),
                        ),
                        sub(var("stride"), lit_u(1)),
                    ),
                },
                Stmt::Return(add(
                    add(var("offset"), mul(var("cell"), var("stride"))),
                    var("yr"),
                )),
            ],
        },
    ]
}

/// Shared IR body for `lookup_va_table` (WGSL `tables_buf`) / `lookup_va_table_f64`
/// (Rust `&[f64]`), guarding both `stride == 0` and empty table (#618).
fn va_table_lookup_body() -> Vec<Stmt> {
    vec![
        Stmt::If {
            cond: or(
                eq(var("stride"), lit_u(0)),
                eq(
                    Expr::TableLen {
                        table_name: "table",
                        wgsl_param: "tables_buf",
                    },
                    lit_u(0),
                ),
            ),
            then_body: vec![Stmt::Return(lit_f(0.0))],
            else_body: vec![],
        },
        Stmt::Return(Expr::Table {
            name: "table",
            index: Box::new(call(
                "va_table_index",
                vec![
                    var("offset"),
                    var("cell"),
                    var("stride"),
                    var("policy_month"),
                ],
            )),
        }),
    ]
}

/// Single-source VA Greeks scalar seeding & GBM rho-drift tangent helpers
/// authored ONCE in `gpu::ir` and emitted to both `va_greeks_inner_loop.wgsl`
/// (`f32`) and `generated_va_greeks_kernel.rs` (`f64`) (#618).
pub fn va_greeks_seeding_helpers() -> Vec<HelperFn> {
    vec![
        HelperFn {
            name_wgsl: "monthly_decrement_mult_deriv",
            name_rust: "monthly_decrement_mult_deriv_f64",
            params: vec![("r_m", IrType::Float)],
            ret_ty: IrType::Float,
            body: vec![
                // IEEE-754 NaN-safe guard: `r_m > 0.0 && r_m < 1.0` is false for NaN, ±Inf, <= 0, >= 1.
                Stmt::If {
                    cond: and(gt(var("r_m"), lit_f(0.0)), lt(var("r_m"), lit_f(1.0))),
                    then_body: vec![
                        Stmt::Let {
                            name: "s",
                            expr: sub(lit_f(1.0), var("r_m")),
                        },
                        Stmt::Let {
                            name: "s2",
                            expr: mul(var("s"), var("s")),
                        },
                        Stmt::Let {
                            name: "s4",
                            expr: mul(var("s2"), var("s2")),
                        },
                        Stmt::Let {
                            name: "s8",
                            expr: mul(var("s4"), var("s4")),
                        },
                        Stmt::Let {
                            name: "s11",
                            expr: mul(mul(var("s8"), var("s2")), var("s")),
                        },
                        Stmt::Let {
                            name: "denom",
                            expr: mul(lit_f(12.0), var("s11")),
                        },
                        Stmt::If {
                            cond: gt(var("denom"), lit_f(0.0)),
                            then_body: vec![
                                Stmt::Let {
                                    name: "q_annual",
                                    expr: mul(
                                        mul(
                                            mul(var("r_m"), add(lit_f(1.0), var("s"))),
                                            add(lit_f(1.0), var("s2")),
                                        ),
                                        add(add(lit_f(1.0), var("s4")), var("s8")),
                                    ),
                                },
                                Stmt::Return(div(var("q_annual"), var("denom"))),
                            ],
                            else_body: vec![],
                        },
                    ],
                    else_body: vec![],
                },
                Stmt::Return(lit_f(0.0)),
            ],
        },
        HelperFn {
            name_wgsl: "lane_fee_me_d",
            name_rust: "lane_fee_me_d_f64",
            params: vec![("kind", IrType::U32), ("param", IrType::U32)],
            ret_ty: IrType::Float,
            body: vec![
                Stmt::Let {
                    name: "enabled",
                    expr: and(
                        eq(var("kind"), c_u("VA_LANE_FEE")),
                        or(eq(var("param"), lit_u(0)), eq(var("param"), lit_u(1))),
                    ),
                },
                Stmt::Return(select_e(
                    var("enabled"),
                    div(lit_f(1.0), lit_f(12.0)),
                    lit_f(0.0),
                )),
            ],
        },
        HelperFn {
            name_wgsl: "lane_fee_rider_d",
            name_rust: "lane_fee_rider_d_f64",
            params: vec![
                ("kind", IrType::U32),
                ("param", IrType::U32),
                ("elected", IrType::Bool),
            ],
            ret_ty: IrType::Float,
            body: vec![
                Stmt::Let {
                    name: "enabled",
                    expr: and(
                        and(
                            eq(var("kind"), c_u("VA_LANE_FEE")),
                            or(eq(var("param"), lit_u(0)), eq(var("param"), lit_u(2))),
                        ),
                        var("elected"),
                    ),
                },
                Stmt::Return(select_e(var("enabled"), lit_f(1.0), lit_f(0.0))),
            ],
        },
        HelperFn {
            name_wgsl: "lane_gmib_pv_d",
            name_rust: "lane_gmib_pv_d_f64",
            params: vec![
                ("kind", IrType::U32),
                ("d_dr", IrType::Float),
                ("d_dmort", IrType::Float),
            ],
            ret_ty: IrType::Float,
            body: vec![
                Stmt::If {
                    cond: eq(var("kind"), c_u("VA_LANE_RHO")),
                    then_body: vec![Stmt::Return(var("d_dr"))],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: eq(var("kind"), c_u("VA_LANE_MORTALITY")),
                    then_body: vec![Stmt::Return(var("d_dmort"))],
                    else_body: vec![],
                },
                Stmt::Return(lit_f(0.0)),
            ],
        },
        HelperFn {
            name_wgsl: "lane_mort_seed_d",
            name_rust: "lane_mort_seed_d_f64",
            params: vec![("kind", IrType::U32), ("d_val", IrType::Float)],
            ret_ty: IrType::Float,
            body: vec![Stmt::Return(select_e(
                eq(var("kind"), c_u("VA_LANE_MORTALITY")),
                var("d_val"),
                lit_f(0.0),
            ))],
        },
        HelperFn {
            name_wgsl: "lane_delta_weight",
            name_rust: "lane_delta_weight_f64",
            params: vec![
                ("kind", IrType::U32),
                ("param", IrType::U32),
                ("c", IrType::U32),
            ],
            ret_ty: IrType::Float,
            body: vec![
                Stmt::If {
                    cond: eq(var("kind"), c_u("VA_LANE_DELTA")),
                    then_body: vec![
                        Stmt::If {
                            cond: eq(var("param"), lit_u(0)),
                            then_body: vec![Stmt::Return(lit_f(1.0))],
                            else_body: vec![],
                        },
                        Stmt::If {
                            cond: or(
                                or(eq(var("c"), lit_u(0)), eq(var("c"), lit_u(3))),
                                or(eq(var("c"), lit_u(4)), eq(var("c"), lit_u(6))),
                            ),
                            then_body: vec![Stmt::Return(lit_f(1.0))],
                            else_body: vec![],
                        },
                        Stmt::If {
                            cond: eq(var("c"), lit_u(2)),
                            then_body: vec![Stmt::Return(c_f("VA_BALANCED_EQUITY_WEIGHT"))],
                            else_body: vec![],
                        },
                        Stmt::Return(lit_f(0.0)),
                    ],
                    else_body: vec![],
                },
                Stmt::If {
                    cond: and(
                        eq(var("kind"), c_u("VA_LANE_ASSET_CLASS_DELTA")),
                        eq(var("param"), var("c")),
                    ),
                    then_body: vec![Stmt::Return(lit_f(1.0))],
                    else_body: vec![],
                },
                Stmt::Return(lit_f(0.0)),
            ],
        },
        HelperFn {
            name_wgsl: "lane_gbm_mask",
            name_rust: "lane_gbm_mask_f64",
            params: vec![("kind", IrType::U32), ("param", IrType::U32)],
            ret_ty: IrType::Float,
            body: vec![Stmt::Return(select_e(
                and(
                    eq(var("kind"), c_u("VA_LANE_RHO")),
                    eq(var("param"), lit_u(1)),
                ),
                lit_f(1.0),
                lit_f(0.0),
            ))],
        },
        HelperFn {
            name_wgsl: "gbm_rho_drift_tangent",
            name_rust: "gbm_rho_drift_tangent_f64",
            params: vec![
                ("c", IrType::U32),
                ("r_c", IrType::Float),
                ("r_eq", IrType::Float),
                ("r_fi", IrType::Float),
                ("r_rf", IrType::Float),
            ],
            ret_ty: IrType::Float,
            body: vec![
                Stmt::If {
                    cond: or(
                        or(eq(var("c"), lit_u(0)), eq(var("c"), lit_u(3))),
                        or(eq(var("c"), lit_u(4)), eq(var("c"), lit_u(6))),
                    ),
                    then_body: vec![Stmt::Return(div(add(lit_f(1.0), var("r_c")), lit_f(12.0)))],
                    else_body: vec![],
                },
                Stmt::Let {
                    name: "denom",
                    expr: mul(lit_f(12.0), add(lit_f(1.0), var("r_rf"))),
                },
                Stmt::If {
                    cond: gt(var("denom"), lit_f(0.0)),
                    then_body: vec![
                        Stmt::If {
                            cond: or(eq(var("c"), lit_u(1)), eq(var("c"), lit_u(5))),
                            then_body: vec![Stmt::Return(div(
                                add(lit_f(1.0), var("r_c")),
                                var("denom"),
                            ))],
                            else_body: vec![],
                        },
                        Stmt::If {
                            cond: eq(var("c"), lit_u(2)),
                            then_body: vec![
                                Stmt::Let {
                                    name: "d_eq",
                                    expr: div(add(lit_f(1.0), var("r_eq")), lit_f(12.0)),
                                },
                                Stmt::Let {
                                    name: "d_fi",
                                    expr: div(add(lit_f(1.0), var("r_fi")), var("denom")),
                                },
                                Stmt::Return(add(
                                    mul(c_f("VA_BALANCED_EQUITY_WEIGHT"), var("d_eq")),
                                    mul(c_f("VA_BALANCED_FI_WEIGHT"), var("d_fi")),
                                )),
                            ],
                            else_body: vec![],
                        },
                    ],
                    else_body: vec![],
                },
                Stmt::Return(lit_f(0.0)),
            ],
        },
    ]
}

/// Post-annuitization (`FLAG_ANNUITIZED`) payout phase authored ONCE in IR (B1).
pub fn va_annuitized_step_stmts() -> Vec<Stmt> {
    vec![
        Stmt::Let {
            name: "am",
            expr: shr(var("flags"), c_u("FLAG_ANNUITIZATION_MONTH_SHIFT")),
        },
        Stmt::Var {
            name: "gmib_pay",
            ty: IrType::Float,
            expr: lit_f(0.0),
        },
        Stmt::If {
            cond: and(
                gt(var("month"), var("am")),
                eq(rem(sub(var("month"), var("am")), lit_u(12)), lit_u(0)),
            ),
            then_body: vec![Stmt::Assign {
                name: "gmib_pay",
                expr: var("gawa_rem_or_pay"),
            }],
            else_body: vec![],
        },
        Stmt::Let {
            name: "eom",
            expr: mul(var("bom"), sub(lit_f(1.0), var("q_m"))),
        },
        Stmt::Var {
            name: "next_inforce",
            ty: IrType::Float,
            expr: var("eom"),
        },
        Stmt::If {
            cond: le(var("eom"), c_f("INFORCE_FLOOR")),
            then_body: vec![
                Stmt::Assign {
                    name: "next_inforce",
                    expr: lit_f(0.0),
                },
                Stmt::Assign {
                    name: "flags",
                    expr: bit_or(var("flags"), c_u("FLAG_RETIRED")),
                },
            ],
            else_body: vec![],
        },
        Stmt::Let {
            name: "guarantee_claims",
            expr: mul(var("eom"), var("gmib_pay")),
        },
        Stmt::Let {
            name: "rider_fees",
            expr: lit_f(0.0),
        },
        Stmt::Let {
            name: "total_fees",
            expr: lit_f(0.0),
        },
        Stmt::Let {
            name: "expenses",
            expr: mul(var("bom"), pol(VaPolicyField::MaintenanceExpenseMonthly)),
        },
    ]
}

// ── Static IR & Finiteness-Contract Validation ──────────────────────────

const VA_CASHFLOW_SENSITIVE_VARS: &[&str] = &[
    "guarantee_claims",
    "rider_fees",
    "total_fees",
    "expenses",
    "gmdb_fee",
    "lb_fee",
    "glwb_payment",
    "gmab_topup",
    "gmib_payment",
    "maturity_benefit",
    "death_benefit",
    "gmwb_shortfall",
];

fn scan_va_cashflow_effects(stmts: &[Stmt], violations: &mut Vec<String>) {
    for stmt in stmts {
        match stmt {
            Stmt::Let { name, .. } | Stmt::Var { name, .. } | Stmt::Assign { name, .. } => {
                if *name == "av" || VA_CASHFLOW_SENSITIVE_VARS.contains(name) {
                    violations.push(format!("writes cash-flow/AV variable '{name}'"));
                }
            }
            Stmt::Intrinsic {
                name: "va_sa_add_prem" | "va_sa_growth",
                ..
            } => {
                violations.push("mutates separate-account value".to_string());
            }
            Stmt::If {
                then_body,
                else_body,
                ..
            } => {
                scan_va_cashflow_effects(then_body, violations);
                scan_va_cashflow_effects(else_body, violations);
            }
            Stmt::For { body, .. } | Stmt::Block(body) => {
                scan_va_cashflow_effects(body, violations);
            }
            Stmt::Comment(_)
            | Stmt::Intrinsic { .. }
            | Stmt::Return(_)
            | Stmt::ArrayAssign { .. }
            | Stmt::Break
            | Stmt::EmitNcf { .. }
            | Stmt::Terminate => {}
        }
    }
}

/// Statically verify that a VA mechanic's [`VaFinitenessContract`] matches its IR
/// and passes shared `gpu::ir` finiteness, nonzero-divisor, policy-field, and
/// intrinsic-contract checks.
pub fn validate_va_mechanic_finiteness(mech: &VaKernelMechanic) -> Result<(), IrValidationError> {
    match mech.finiteness {
        VaFinitenessContract::BoundedCashFlow {
            envelope_description,
            preserves_f32_finite,
        } => {
            if envelope_description.trim().is_empty() {
                return Err(IrValidationError::new(format!(
                    "VA mechanic {:?} declares BoundedCashFlow with an empty envelope_description",
                    mech.id
                )));
            }
            if !preserves_f32_finite {
                return Err(IrValidationError::new(format!(
                    "VA mechanic {:?} does not preserve f32 finiteness",
                    mech.id
                )));
            }
        }
        VaFinitenessContract::None { rationale } => {
            if rationale.trim().is_empty() {
                return Err(IrValidationError::new(format!(
                    "VA mechanic {:?} declares VaFinitenessContract::None with an empty rationale",
                    mech.id
                )));
            }
            let mut violations = Vec::new();
            for (_phase, stmts) in &mech.phases {
                scan_va_cashflow_effects(stmts, &mut violations);
            }
            if !violations.is_empty() {
                return Err(IrValidationError::new(format!(
                    "VA mechanic {:?} cannot declare VaFinitenessContract::None because its IR {}",
                    mech.id,
                    violations.join("; ")
                )));
            }
        }
    }
    let catalog = va_policy_field_catalog();
    let ctx = va_validation_context(&catalog);
    let owner = format!("VA mechanic {:?}", mech.id);
    for (_phase, stmts) in &mech.phases {
        validate::validate_stmts(&owner, stmts, &ctx)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct VarInfo {
    ty: IrType,
    mutable: bool,
}

fn predeclared_va_vars() -> HashMap<&'static str, VarInfo> {
    let mut m = HashMap::new();
    let mut ins = |name: &'static str, ty: IrType, mutable: bool| {
        m.insert(name, VarInfo { ty, mutable });
    };
    // Function inputs / unpacked header lets
    ins("bom", IrType::Float, false);
    ins("q_m", IrType::Float, false);
    ins("w_m_base", IrType::Float, false);
    ins("month", IrType::U32, false);
    ins("year", IrType::U32, false);
    ins("anniversary", IrType::Bool, false);
    ins("attained_age", IrType::U32, false);
    ins("issue_age", IrType::U32, false);
    ins("reb", IrType::U32, false);
    ins("lb_kind", IrType::U32, false);
    ins("gmdb_elected", IrType::Bool, false);
    ins("gmab_auto_renew", IrType::Bool, false);
    ins("gmdb_fee_basis", IrType::U32, false);
    ins("lb_fee_basis", IrType::U32, false);
    ins("gmdb_fee_freq", IrType::U32, false);
    ins("lb_fee_freq", IrType::U32, false);
    ins("gmdb_growth_kind", IrType::U32, false);
    ins("lb_growth_kind", IrType::U32, false);
    ins("gmdb_stop_on_wd", IrType::Bool, false);
    ins("lb_stop_on_wd", IrType::Bool, false);
    ins("gmdb_step_freq", IrType::U32, false);
    ins("lb_step_freq", IrType::U32, false);
    ins("gmdb_stop_age", IrType::U32, false);
    ins("lb_stop_age", IrType::U32, false);
    ins("wd_start_age", IrType::U32, false);
    ins("for_life_min_age", IrType::U32, false);
    ins("rider_term_months", IrType::U32, false);
    ins("was_depleted", IrType::Bool, false);
    ins("has_wd", IrType::Bool, false);
    // Mutable state locals
    ins("flags", IrType::U32, true);
    ins("av", IrType::Float, true);
    ins("gmdb_base", IrType::Float, true);
    ins("lb_base", IrType::Float, true);
    ins("gmwb_bal_or_gawa", IrType::Float, true);
    ins("free_wd_base", IrType::Float, true);
    ins("free_wd_rem", IrType::Float, true);
    ins("gawa_rem_or_pay", IrType::Float, true);
    ins("maturity_month", IrType::U32, true);
    ins("initial_gmdb", IrType::Float, true);
    ins("initial_lb", IrType::Float, true);
    m
}

struct VaScope {
    vars: HashMap<&'static str, VarInfo>,
    frames: Vec<HashMap<&'static str, VarInfo>>,
}

impl VaScope {
    fn new(vars: HashMap<&'static str, VarInfo>) -> Self {
        Self {
            vars,
            frames: Vec::new(),
        }
    }
}

impl DualTypeEnv for VaScope {
    fn expr_type(&self, expr: &Expr) -> IrType {
        check_va_expr(expr, &self.vars).expect("validated VA IR expr")
    }

    fn push_scope(&mut self) {
        self.frames.push(self.vars.clone());
    }

    fn pop_scope(&mut self) {
        self.vars = self.frames.pop().expect("balanced VA scope pop");
    }

    fn define(&mut self, name: &'static str, ty: IrType, mutable: bool) {
        self.vars.insert(name, VarInfo { ty, mutable });
    }
}

fn check_va_expr(
    expr: &Expr,
    scope: &HashMap<&'static str, VarInfo>,
) -> Result<IrType, IrValidationError> {
    match expr {
        Expr::LitF(_) | Expr::ConstF(_) => Ok(IrType::Float),
        Expr::LitU(_) | Expr::ConstU(_) => Ok(IrType::U32),
        Expr::LitBool(_) => Ok(IrType::Bool),
        Expr::Var(name) => scope
            .get(name)
            .map(|v| v.ty)
            .ok_or_else(|| IrValidationError::new(format!("undefined VA IR variable '{name}'"))),
        Expr::Policy(name) => {
            if VaPolicyField::from_name(name).is_none() {
                return Err(IrValidationError::new(format!(
                    "unknown VA policy field '{name}'"
                )));
            }
            Ok(IrType::Float)
        }
        Expr::Bin(op, a, b) => {
            let ta = check_va_expr(a, scope)?;
            let tb = check_va_expr(b, scope)?;
            if ta != tb {
                return Err(IrValidationError::new(format!(
                    "VA IR binary op {op:?} type mismatch: {ta:?} vs {tb:?}"
                )));
            }
            Ok(ta)
        }
        Expr::Cmp(op, a, b) => {
            let ta = check_va_expr(a, scope)?;
            let tb = check_va_expr(b, scope)?;
            if ta != tb {
                return Err(IrValidationError::new(format!(
                    "VA IR cmp op {op:?} type mismatch: {ta:?} vs {tb:?}"
                )));
            }
            Ok(IrType::Bool)
        }
        Expr::Logic(op, a, b) => {
            let ta = check_va_expr(a, scope)?;
            let tb = check_va_expr(b, scope)?;
            if ta != IrType::Bool || tb != IrType::Bool {
                return Err(IrValidationError::new(format!(
                    "VA IR logic op {op:?} expects Bool, got {ta:?} and {tb:?}"
                )));
            }
            Ok(IrType::Bool)
        }
        Expr::Unary(UnaryOp::Not, a) => {
            let ta = check_va_expr(a, scope)?;
            if ta != IrType::Bool {
                return Err(IrValidationError::new(format!(
                    "VA IR Not expects Bool, got {ta:?}"
                )));
            }
            Ok(IrType::Bool)
        }
        Expr::Select {
            cond,
            if_true,
            if_false,
        } => {
            let tc = check_va_expr(cond, scope)?;
            if tc != IrType::Bool {
                return Err(IrValidationError::new(format!(
                    "VA IR Select condition must be Bool, got {tc:?}"
                )));
            }
            let tt = check_va_expr(if_true, scope)?;
            let tf = check_va_expr(if_false, scope)?;
            if tt != tf {
                return Err(IrValidationError::new(format!(
                    "VA IR Select arm type mismatch: {tt:?} vs {tf:?}"
                )));
            }
            Ok(tt)
        }
        Expr::Call { name, args } => {
            for a in args {
                check_va_expr(a, scope)?;
            }
            match *name {
                "freq_falls_due" => Ok(IrType::Bool),
                "freq_per_year" | "sc_rate_for_year" | "apply_growth" => Ok(IrType::Float),
                other => Err(IrValidationError::new(format!(
                    "unknown VA helper call '{other}'"
                ))),
            }
        }
        other => Err(IrValidationError::new(format!(
            "unsupported VA IR expression: {other:?}"
        ))),
    }
}

fn check_va_stmts(
    stmts: &[Stmt],
    scope: &mut HashMap<&'static str, VarInfo>,
    expected_return: Option<IrType>,
) -> Result<(), IrValidationError> {
    for stmt in stmts {
        match stmt {
            Stmt::Comment(_) => {}
            Stmt::Return(expr) => {
                let ety = check_va_expr(expr, scope)?;
                let Some(ret_ty) = expected_return else {
                    return Err(IrValidationError::new(
                        "unexpected Return statement outside VA helper function",
                    ));
                };
                if ety != ret_ty {
                    return Err(IrValidationError::new(format!(
                        "VA helper Return type mismatch: expected {ret_ty:?}, got {ety:?}"
                    )));
                }
            }
            Stmt::Let { name, expr } => {
                let ty = check_va_expr(expr, scope)?;
                scope.insert(name, VarInfo { ty, mutable: false });
            }
            Stmt::Var { name, ty, expr } => {
                let ety = check_va_expr(expr, scope)?;
                if ety != *ty {
                    return Err(IrValidationError::new(format!(
                        "VA IR var '{name}' declared {ty:?} but initialized with {ety:?}"
                    )));
                }
                scope.insert(
                    name,
                    VarInfo {
                        ty: *ty,
                        mutable: true,
                    },
                );
            }
            Stmt::Assign { name, expr } => {
                let info = scope.get(name).copied().ok_or_else(|| {
                    IrValidationError::new(format!("assign to undefined VA IR variable '{name}'"))
                })?;
                if !info.mutable {
                    return Err(IrValidationError::new(format!(
                        "assign to immutable VA IR binding '{name}'"
                    )));
                }
                let ety = check_va_expr(expr, scope)?;
                if ety != info.ty {
                    return Err(IrValidationError::new(format!(
                        "assign to '{name}' type mismatch: expected {:?}, got {ety:?}",
                        info.ty
                    )));
                }
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                let tc = check_va_expr(cond, scope)?;
                if tc != IrType::Bool {
                    return Err(IrValidationError::new(format!(
                        "VA IR if condition must be Bool, got {tc:?}"
                    )));
                }
                let mut then_scope = scope.clone();
                check_va_stmts(then_body, &mut then_scope, expected_return)?;
                let mut else_scope = scope.clone();
                check_va_stmts(else_body, &mut else_scope, expected_return)?;
            }
            Stmt::Intrinsic { name, args } => match (*name, args.as_slice()) {
                ("va_sa_add_prem", [prem]) => {
                    let tp = check_va_expr(prem, scope)?;
                    if tp != IrType::Float {
                        return Err(IrValidationError::new(format!(
                            "va_sa_add_prem expects Float, got {tp:?}"
                        )));
                    }
                }
                ("va_sa_zero", []) => {}
                (
                    "va_sa_growth",
                    [
                        Expr::Var(av_before),
                        Expr::Var(reb_var),
                        Expr::Var(month_var),
                        Expr::Var(target_var),
                    ],
                ) => {
                    for (n, expected, need_mut) in [
                        (*av_before, IrType::Float, false),
                        (*reb_var, IrType::U32, false),
                        (*month_var, IrType::U32, false),
                        (*target_var, IrType::Float, true),
                    ] {
                        let info = scope.get(n).copied().ok_or_else(|| {
                            IrValidationError::new(format!(
                                "va_sa_growth references undefined var '{n}'"
                            ))
                        })?;
                        if info.ty != expected {
                            return Err(IrValidationError::new(format!(
                                "va_sa_growth var '{n}' expected {expected:?}, got {:?}",
                                info.ty
                            )));
                        }
                        if need_mut && !info.mutable {
                            return Err(IrValidationError::new(format!(
                                "va_sa_growth target '{n}' must be mutable"
                            )));
                        }
                    }
                }
                (
                    "va_sa_rescale",
                    [
                        Expr::Var(av_var),
                        Expr::Var(reb_var),
                        Expr::LitBool(_),
                        Expr::LitF(_),
                        Expr::LitBool(_),
                    ],
                ) => {
                    for (n, expected) in [(*av_var, IrType::Float), (*reb_var, IrType::U32)] {
                        let info = scope.get(n).copied().ok_or_else(|| {
                            IrValidationError::new(format!(
                                "va_sa_rescale references undefined var '{n}'"
                            ))
                        })?;
                        if info.ty != expected {
                            return Err(IrValidationError::new(format!(
                                "va_sa_rescale var '{n}' expected {expected:?}, got {:?}",
                                info.ty
                            )));
                        }
                    }
                }
                _ => {
                    return Err(IrValidationError::new(format!(
                        "invalid VA IR intrinsic '{name}' with {} args",
                        args.len()
                    )));
                }
            },
            other => {
                return Err(IrValidationError::new(format!(
                    "unsupported VA IR statement: {other:?}"
                )));
            }
        }
    }
    Ok(())
}

/// Assemble and statically validate a [`VaKernelSpec`] from composable VA
/// mechanics.
pub fn assemble_va_kernel(
    mechanics: &[VaKernelMechanic],
) -> Result<VaKernelSpec, IrValidationError> {
    let mut seen = HashSet::new();
    let mut by_phase: BTreeMap<VaPhase, Vec<Stmt>> = BTreeMap::new();
    let mut ids = Vec::with_capacity(mechanics.len());

    for mech in mechanics {
        if !seen.insert(mech.id) {
            return Err(IrValidationError::new(format!(
                "duplicate VA mechanic {:?}",
                mech.id
            )));
        }
        validate_va_mechanic_finiteness(mech)?;
        ids.push(mech.id);
        for (phase, stmts) in &mech.phases {
            by_phase
                .entry(*phase)
                .or_default()
                .extend(stmts.iter().cloned());
        }
    }

    let mut month_body = Vec::new();
    for (_phase, mut stmts) in by_phase {
        month_body.append(&mut stmts);
    }

    let catalog = va_policy_field_catalog();
    let ctx = va_validation_context(&catalog);

    for h in &va_common_scalar_helpers() {
        validate::validate_stmts(h.name_wgsl, &h.body, &ctx)?;
    }
    validate::validate_stmts("lookup_va_table", &va_table_lookup_body(), &ctx)?;
    for h in &va_greeks_seeding_helpers() {
        validate::validate_stmts(h.name_wgsl, &h.body, &ctx)?;
    }

    let helpers = va_helper_fns();
    for h in &helpers {
        validate::validate_stmts(h.name, &h.body, &ctx)?;
        let mut h_scope = HashMap::new();
        for &(pname, pty) in &h.params {
            h_scope.insert(
                pname,
                VarInfo {
                    ty: pty,
                    mutable: false,
                },
            );
        }
        check_va_stmts(&h.body, &mut h_scope, Some(h.ret))?;
    }

    let annuitized_body = va_annuitized_step_stmts();
    validate::validate_stmts("va_annuitized_step_stmts", &annuitized_body, &ctx)?;
    let mut ann_scope = predeclared_va_vars();
    check_va_stmts(&annuitized_body, &mut ann_scope, None)?;
    for required_out in [
        "guarantee_claims",
        "rider_fees",
        "total_fees",
        "expenses",
        "next_inforce",
    ] {
        if !ann_scope.contains_key(required_out) {
            return Err(IrValidationError::new(format!(
                "VA annuitized branch missing required output binding '{required_out}'"
            )));
        }
    }

    validate::validate_stmts("va_month_body", &month_body, &ctx)?;
    let mut scope = predeclared_va_vars();
    check_va_stmts(&month_body, &mut scope, None)?;

    for required_out in [
        "guarantee_claims",
        "rider_fees",
        "total_fees",
        "expenses",
        "next_inforce",
    ] {
        if !scope.contains_key(required_out) {
            return Err(IrValidationError::new(format!(
                "assembled VA kernel missing required output binding '{required_out}'"
            )));
        }
    }

    Ok(VaKernelSpec {
        mechanics: ids,
        helpers,
        annuitized_body,
        month_body,
    })
}

/// Assemble the authoritative `KernelId::VariableAnnuity` [`VaKernelSpec`].
pub fn va_kernel_spec() -> VaKernelSpec {
    assemble_va_kernel(&va_mechanics())
        .expect("va_mechanics() must assemble a statically valid VA kernel IR")
}

// ── WGSL Emitter (`va_inner_loop.wgsl` & `va_greeks_inner_loop.wgsl`) ───

struct VaWgslHooks;

impl WgslEmitHooks for VaWgslHooks {
    fn emit_call(&self, name: &str, args: &[String]) -> String {
        match name {
            "sc_rate_for_year" => format!("sc_rate_for_year(p, {})", args.join(", ")),
            other => format!("{other}({})", args.join(", ")),
        }
    }

    fn emit_ncf(&self, _out: &mut String, _pad: &str, _ncf_expr: &str) {
        unreachable!("VA IR does not emit EmitNcf")
    }

    fn emit_terminate(&self, _out: &mut String, _pad: &str) {
        unreachable!("VA IR does not emit Terminate")
    }

    fn emit_policy(&self, field: &str, mode: ArithMode, _is_float: bool) -> String {
        VaPolicyField::from_name(field)
            .unwrap_or_else(|| panic!("unknown VA policy field '{field}'"))
            .wgsl_expr_mode(mode)
    }

    fn emit_table(&self, _name: &str, index: &str) -> String {
        format!("tables_buf[{index}]")
    }

    fn emit_table_len(&self, _table_name: &str, wgsl_param: &str) -> String {
        format!("arrayLength(&{wgsl_param})")
    }

    fn emit_intrinsic(
        &self,
        out: &mut String,
        pad: &str,
        name: &str,
        raw_args: &[Expr],
        rendered: &[String],
        mode: ArithMode,
    ) {
        match name {
            "va_sa_add_prem" => {
                let p_expr = &rendered[0];
                match mode {
                    ArithMode::Primal => {
                        writeln!(out, "{pad}sa0 = sa0 + {p_expr} * p.alloc0;").unwrap();
                        writeln!(out, "{pad}sa1 = sa1 + {p_expr} * p.alloc1;").unwrap();
                    }
                    ArithMode::Dual => {
                        writeln!(out, "{pad}for (var c: u32 = 0u; c < 7u; c = c + 1u) {{").unwrap();
                        writeln!(out, "{pad}    sa[c] = sa[c] + {p_expr} * alloc_arr[c];").unwrap();
                        writeln!(out, "{pad}}}").unwrap();
                    }
                }
            }
            "va_sa_zero" => match mode {
                ArithMode::Primal => {
                    writeln!(out, "{pad}sa0 = vec4<f32>(0.0, 0.0, 0.0, 0.0);").unwrap();
                    writeln!(out, "{pad}sa1 = vec4<f32>(0.0, 0.0, 0.0, 0.0);").unwrap();
                }
                ArithMode::Dual => {
                    writeln!(out, "{pad}for (var c: u32 = 0u; c < 7u; c = c + 1u) {{").unwrap();
                    writeln!(out, "{pad}    sa[c] = vec4<f32>(0.0);").unwrap();
                    writeln!(out, "{pad}}}").unwrap();
                }
            },
            "va_sa_growth" => {
                let [
                    Expr::Var(av_before),
                    Expr::Var(reb_var),
                    Expr::Var(month_var),
                    Expr::Var(target_var),
                ] = raw_args
                else {
                    panic!("invalid va_sa_growth args: {raw_args:?}");
                };
                match mode {
                    ArithMode::Primal => {
                        writeln!(out, "{pad}let ones4 = vec4<f32>(1.0, 1.0, 1.0, 1.0);").unwrap();
                        writeln!(out, "{pad}let zeros4 = vec4<f32>(0.0, 0.0, 0.0, 0.0);").unwrap();
                        writeln!(out, "{pad}if ({reb_var} == 0u) {{").unwrap();
                        writeln!(
                            out,
                            "{pad}    let f0 = p.alloc0 * (ones4 + r0) * p.exp_factor0;"
                        )
                        .unwrap();
                        writeln!(
                            out,
                            "{pad}    let f1 = p.alloc1 * (ones4 + r1) * p.exp_factor1;"
                        )
                        .unwrap();
                        writeln!(out, "{pad}    let factor = sum_sa(f0, f1);").unwrap();
                        writeln!(
                            out,
                            "{pad}    {target_var} = max({av_before} * factor, 0.0);"
                        )
                        .unwrap();
                        writeln!(out, "{pad}    sa0 = {target_var} * p.alloc0;").unwrap();
                        writeln!(out, "{pad}    sa1 = {target_var} * p.alloc1;").unwrap();
                        writeln!(out, "{pad}}} else {{").unwrap();
                        writeln!(out, "{pad}    let s_sum = sum_sa(sa0, sa1);").unwrap();
                        writeln!(
                            out,
                            "{pad}    if (rebalancing_falls_due({reb_var}, {month_var}) || s_sum <= 0.0) {{"
                        )
                        .unwrap();
                        writeln!(out, "{pad}        sa0 = {av_before} * p.alloc0;").unwrap();
                        writeln!(out, "{pad}        sa1 = {av_before} * p.alloc1;").unwrap();
                        writeln!(out, "{pad}    }} else {{").unwrap();
                        writeln!(out, "{pad}        let k = {av_before} / s_sum;").unwrap();
                        writeln!(out, "{pad}        sa0 = sa0 * k;").unwrap();
                        writeln!(out, "{pad}        sa1 = sa1 * k;").unwrap();
                        writeln!(out, "{pad}    }}").unwrap();
                        writeln!(
                            out,
                            "{pad}    sa0 = max(sa0 * ((ones4 + r0) * p.exp_factor0), zeros4);"
                        )
                        .unwrap();
                        writeln!(
                            out,
                            "{pad}    sa1 = max(sa1 * ((ones4 + r1) * p.exp_factor1), zeros4);"
                        )
                        .unwrap();
                        writeln!(out, "{pad}    sa1.w = 0.0;").unwrap();
                        writeln!(out, "{pad}    {target_var} = max(sum_sa(sa0, sa1), 0.0);")
                            .unwrap();
                        writeln!(out, "{pad}}}").unwrap();
                    }
                    ArithMode::Dual => {
                        writeln!(out, "{pad}if ({reb_var} == 0u) {{").unwrap();
                        writeln!(out, "{pad}    var factor = vec4<f32>(0.0);").unwrap();
                        writeln!(out, "{pad}    for (var c: u32 = 0u; c < 7u; c = c + 1u) {{")
                            .unwrap();
                        writeln!(
                            out,
                            "{pad}        factor = factor + (d_const(1.0) + ret_arr[c]) * (alloc_arr[c] * exp_arr[c]);"
                        )
                        .unwrap();
                        writeln!(out, "{pad}    }}").unwrap();
                        writeln!(
                            out,
                            "{pad}    {target_var} = d_max(d_mul({av_before}, factor), vec4<f32>(0.0));"
                        )
                        .unwrap();
                        writeln!(out, "{pad}    for (var c: u32 = 0u; c < 7u; c = c + 1u) {{")
                            .unwrap();
                        writeln!(out, "{pad}        sa[c] = {target_var} * alloc_arr[c];").unwrap();
                        writeln!(out, "{pad}    }}").unwrap();
                        writeln!(out, "{pad}}} else {{").unwrap();
                        writeln!(out, "{pad}    let s_sum = sum_sa_dual(sa);").unwrap();
                        writeln!(
                            out,
                            "{pad}    if (rebalancing_falls_due({reb_var}, {month_var}) || s_sum.x <= 0.0) {{"
                        )
                        .unwrap();
                        writeln!(
                            out,
                            "{pad}        for (var c: u32 = 0u; c < 7u; c = c + 1u) {{"
                        )
                        .unwrap();
                        writeln!(out, "{pad}            sa[c] = {av_before} * alloc_arr[c];")
                            .unwrap();
                        writeln!(out, "{pad}        }}").unwrap();
                        writeln!(out, "{pad}    }} else {{").unwrap();
                        writeln!(out, "{pad}        let k = d_div({av_before}, s_sum);").unwrap();
                        writeln!(
                            out,
                            "{pad}        for (var c: u32 = 0u; c < 7u; c = c + 1u) {{"
                        )
                        .unwrap();
                        writeln!(out, "{pad}            sa[c] = d_mul(sa[c], k);").unwrap();
                        writeln!(out, "{pad}        }}").unwrap();
                        writeln!(out, "{pad}    }}").unwrap();
                        writeln!(out, "{pad}    var grown_sum = vec4<f32>(0.0);").unwrap();
                        writeln!(out, "{pad}    for (var c: u32 = 0u; c < 7u; c = c + 1u) {{")
                            .unwrap();
                        writeln!(
                            out,
                            "{pad}        sa[c] = d_max(d_mul(sa[c], (d_const(1.0) + ret_arr[c]) * exp_arr[c]), vec4<f32>(0.0));"
                        )
                        .unwrap();
                        writeln!(out, "{pad}        grown_sum = grown_sum + sa[c];").unwrap();
                        writeln!(out, "{pad}    }}").unwrap();
                        writeln!(
                            out,
                            "{pad}    {target_var} = d_max(grown_sum, vec4<f32>(0.0));"
                        )
                        .unwrap();
                        writeln!(out, "{pad}}}").unwrap();
                    }
                }
            }
            "va_sa_rescale" => {
                let [
                    Expr::Var(av_var),
                    Expr::Var(reb_var),
                    Expr::LitBool(only_when_unblended),
                    Expr::LitF(min_sum_threshold),
                    Expr::LitBool(fallback_to_alloc),
                ] = raw_args
                else {
                    panic!("invalid va_sa_rescale args: {raw_args:?}");
                };
                let thr = fmt_f(*min_sum_threshold);
                match mode {
                    ArithMode::Primal => {
                        if *only_when_unblended {
                            writeln!(out, "{pad}if ({reb_var} != 0u) {{").unwrap();
                            writeln!(out, "{pad}    let s_sum_r = sum_sa(sa0, sa1);").unwrap();
                            writeln!(out, "{pad}    if (s_sum_r > {thr}) {{").unwrap();
                            writeln!(out, "{pad}        let k_r = {av_var} / s_sum_r;").unwrap();
                            writeln!(out, "{pad}        sa0 = sa0 * k_r;").unwrap();
                            writeln!(out, "{pad}        sa1 = sa1 * k_r;").unwrap();
                            writeln!(out, "{pad}        sa1.w = 0.0;").unwrap();
                            writeln!(out, "{pad}    }}").unwrap();
                            writeln!(out, "{pad}}} else {{").unwrap();
                            writeln!(out, "{pad}    sa0 = {av_var} * p.alloc0;").unwrap();
                            writeln!(out, "{pad}    sa1 = {av_var} * p.alloc1;").unwrap();
                            writeln!(out, "{pad}}}").unwrap();
                        } else {
                            writeln!(out, "{pad}let s_sum_r = sum_sa(sa0, sa1);").unwrap();
                            writeln!(out, "{pad}if (s_sum_r > {thr}) {{").unwrap();
                            writeln!(out, "{pad}    let k_r = {av_var} / s_sum_r;").unwrap();
                            writeln!(out, "{pad}    sa0 = sa0 * k_r;").unwrap();
                            writeln!(out, "{pad}    sa1 = sa1 * k_r;").unwrap();
                            writeln!(out, "{pad}    sa1.w = 0.0;").unwrap();
                            if *fallback_to_alloc {
                                writeln!(out, "{pad}}} else {{").unwrap();
                                writeln!(out, "{pad}    sa0 = {av_var} * p.alloc0;").unwrap();
                                writeln!(out, "{pad}    sa1 = {av_var} * p.alloc1;").unwrap();
                            }
                            writeln!(out, "{pad}}}").unwrap();
                        }
                    }
                    ArithMode::Dual => {
                        if *only_when_unblended {
                            writeln!(out, "{pad}if ({reb_var} != 0u) {{").unwrap();
                            writeln!(out, "{pad}    let s_sum_r = sum_sa_dual(sa);").unwrap();
                            writeln!(out, "{pad}    if (s_sum_r.x > {thr}) {{").unwrap();
                            writeln!(out, "{pad}        let k_r = d_div({av_var}, s_sum_r);")
                                .unwrap();
                            writeln!(
                                out,
                                "{pad}        for (var c: u32 = 0u; c < 7u; c = c + 1u) {{"
                            )
                            .unwrap();
                            writeln!(out, "{pad}            sa[c] = d_mul(sa[c], k_r);").unwrap();
                            writeln!(out, "{pad}        }}").unwrap();
                            writeln!(out, "{pad}    }}").unwrap();
                            writeln!(out, "{pad}}} else {{").unwrap();
                            writeln!(out, "{pad}    for (var c: u32 = 0u; c < 7u; c = c + 1u) {{")
                                .unwrap();
                            writeln!(out, "{pad}        sa[c] = {av_var} * alloc_arr[c];").unwrap();
                            writeln!(out, "{pad}    }}").unwrap();
                            writeln!(out, "{pad}}}").unwrap();
                        } else {
                            writeln!(out, "{pad}let s_sum_r = sum_sa_dual(sa);").unwrap();
                            writeln!(out, "{pad}if (s_sum_r.x > {thr}) {{").unwrap();
                            writeln!(out, "{pad}    let k_r = d_div({av_var}, s_sum_r);").unwrap();
                            writeln!(out, "{pad}    for (var c: u32 = 0u; c < 7u; c = c + 1u) {{")
                                .unwrap();
                            writeln!(out, "{pad}        sa[c] = d_mul(sa[c], k_r);").unwrap();
                            writeln!(out, "{pad}    }}").unwrap();
                            if *fallback_to_alloc {
                                writeln!(out, "{pad}}} else {{").unwrap();
                                writeln!(
                                    out,
                                    "{pad}    for (var c: u32 = 0u; c < 7u; c = c + 1u) {{"
                                )
                                .unwrap();
                                writeln!(out, "{pad}        sa[c] = {av_var} * alloc_arr[c];")
                                    .unwrap();
                                writeln!(out, "{pad}    }}").unwrap();
                            }
                            writeln!(out, "{pad}}}").unwrap();
                        }
                    }
                }
            }
            other => panic!("unknown VA WGSL intrinsic '{other}'"),
        }
    }
}

fn emit_wgsl_stmts_mode(
    out: &mut String,
    stmts: &[Stmt],
    indent: usize,
    mode: ArithMode,
    scope: HashMap<&'static str, VarInfo>,
) {
    match mode {
        ArithMode::Primal => emit_wgsl::emit_wgsl_stmts(out, stmts, indent, &VaWgslHooks),
        ArithMode::Dual => {
            let mut env = VaScope::new(scope);
            let mut dual_hooks = NoopDualStmtHooks;
            emit_wgsl::emit_wgsl_dual_stmts(
                out,
                stmts,
                indent,
                &mut env,
                &VaWgslHooks,
                &mut dual_hooks,
            );
        }
    }
}

fn emit_wgsl_helper_fn_mode(out: &mut String, h: &VaHelperFn, mode: ArithMode) {
    let mut scope = HashMap::new();
    let mut sig_params: Vec<String> = Vec::with_capacity(h.params.len() + 1);
    if h.takes_policy {
        sig_params.push("p: VaGpuPolicy".to_string());
    }
    for &(pname, pty) in &h.params {
        sig_params.push(format!(
            "{pname}: {}",
            emit_wgsl::wgsl_type_for_mode(pty, mode)
        ));
        scope.insert(
            pname,
            VarInfo {
                ty: pty,
                mutable: false,
            },
        );
    }
    writeln!(
        out,
        "fn {}({}) -> {} {{",
        h.name,
        sig_params.join(", "),
        emit_wgsl::wgsl_type_for_mode(h.ret, mode)
    )
    .unwrap();
    emit_wgsl_stmts_mode(out, &h.body, 4, mode, scope);
    writeln!(out, "}}\n").unwrap();
}

fn emit_va_wgsl_shared_constants(out: &mut String) {
    use super::schema::{emit_wgsl_const_f32, emit_wgsl_const_u32};
    use super::va_nested::{
        FLAG_ANNUITIZATION_MONTH_SHIFT, FLAG_ANNUITIZED, FLAG_DEPLETED, FLAG_HAS_WITHDRAWN,
        FLAG_RETIRED, VA_AV_DEPLETION_THRESHOLD,
    };
    emit_wgsl_const_u32(out, "FLAG_HAS_WITHDRAWN", FLAG_HAS_WITHDRAWN);
    emit_wgsl_const_u32(out, "FLAG_DEPLETED", FLAG_DEPLETED);
    emit_wgsl_const_u32(out, "FLAG_ANNUITIZED", FLAG_ANNUITIZED);
    emit_wgsl_const_u32(out, "FLAG_RETIRED", FLAG_RETIRED);
    emit_wgsl_const_u32(
        out,
        "FLAG_ANNUITIZATION_MONTH_SHIFT",
        FLAG_ANNUITIZATION_MONTH_SHIFT,
    );
    out.push('\n');
    emit_wgsl_const_f32(
        out,
        "INFORCE_FLOOR",
        crate::policy_month::conventions::INFORCE_FLOOR,
    );
    emit_wgsl_const_f32(out, "AV_DEPLETION_THRESHOLD", VA_AV_DEPLETION_THRESHOLD);
    out.push('\n');
}

fn emit_va_wgsl_table_lookups(out: &mut String) {
    for h in &va_common_scalar_helpers() {
        emit_wgsl::emit_wgsl_helper_fn(out, h, &VaWgslHooks);
    }
    out.push_str(
        "fn lookup_va_table(offset: u32, cell: u32, stride: u32, policy_month: u32) -> f32 {\n",
    );
    emit_wgsl::emit_wgsl_stmts(out, &va_table_lookup_body(), 4, &VaWgslHooks);
    out.push_str(
        r#"}

fn lookup_q(mort_cell: u32, policy_month: u32) -> f32 {
    return lookup_va_table(0u, mort_cell, params.mort_stride, policy_month);
}

fn lookup_w(lapse_cell: u32, policy_month: u32) -> f32 {
    return lookup_va_table(params.lapse_offset, lapse_cell, params.lapse_stride, policy_month);
}

"#,
    );
}

/// Emit the complete WGSL source for `actuarial-math/src/gpu/va_inner_loop.wgsl`.
pub fn emit_va_wgsl(spec: &VaKernelSpec) -> String {
    use super::schema::{
        VA_GPU_POLICY_LAYOUT, VA_PATH_STATE_LAYOUT, VA_UNIFORM_PARAMS_LAYOUT, emit_wgsl_struct,
    };
    let mut out = String::with_capacity(24 * 1024);
    out.push_str(
        r#"// AUTO-GENERATED from `actuarial-math/src/gpu/va_kernel_ir.rs` — DO NOT EDIT BY HAND.
// Regenerate via:
//   cargo test -p actuarial-math --lib gpu::va_kernel_ir::tests::regenerate_va_kernel_files -- --ignored
//
// Monthly Nested Stochastic Variable Annuity (AG 43 / VM-21) GPU Kernels
// (`spec/va-nested-stochastic`, `KernelId::VariableAnnuity`).

"#,
    );
    emit_va_wgsl_shared_constants(&mut out);
    emit_wgsl_struct(&mut out, &VA_PATH_STATE_LAYOUT);
    out.push('\n');
    emit_wgsl_struct(&mut out, &VA_GPU_POLICY_LAYOUT);
    out.push('\n');
    emit_wgsl_struct(&mut out, &VA_UNIFORM_PARAMS_LAYOUT);
    out.push_str(
        r#"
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

"#,
    );
    emit_va_wgsl_table_lookups(&mut out);

    for h in &spec.helpers {
        emit_wgsl_helper_fn_mode(&mut out, h, ArithMode::Primal);
    }

    out.push_str(
        r#"fn step_va_month(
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
"#,
    );

    emit_wgsl_stmts_mode(
        &mut out,
        &spec.annuitized_body,
        8,
        ArithMode::Primal,
        predeclared_va_vars(),
    );

    out.push_str(
        r#"        st.v1.w = next_inforce;
        st.u0 = vec4<u32>(month + 1u, st.u0.y + 1u, maturity_month, flags);
        return StepOutcome(st, guarantee_claims, rider_fees, total_fees, expenses);
    }

    let was_depleted = (flags & FLAG_DEPLETED) != 0u;
    let has_wd = (flags & FLAG_HAS_WITHDRAWN) != 0u;
    var initial_gmdb = p.contract0.w;
    var initial_lb = p.contract1.x;

"#,
    );

    emit_wgsl_stmts_mode(
        &mut out,
        &spec.month_body,
        4,
        ArithMode::Primal,
        predeclared_va_vars(),
    );

    out.push_str(
        r#"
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
"#,
    );
    super::aggregate::emit_wgsl_workgroup_reduce_256(
        &mut out,
        "            ",
        "shared_pv",
        "month_pv",
        "li == 0u && n < params.num_scenarios",
        &["    rpart[base_out + t] = shared_pv[0u] + shared_pv[1u];"],
        true,
    );
    out.push_str(
        r#"        }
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
"#,
    );
    super::aggregate::emit_wgsl_workgroup_reduce_256(
        &mut out,
        "    ",
        "shared_pv",
        "pv_val",
        "li == 0u",
        &[
            "    let out_idx = (sp_local * params.num_scenarios + n) * params.num_p_groups + p_grp;",
            "    rpart[out_idx] = shared_pv[0u] + shared_pv[1u];",
        ],
        false,
    );
    out.push_str("}\n");
    out
}

/// Emit the complete forward-mode AD (`vec4<f32>`) WGSL source for
/// `actuarial-math/src/gpu/va_greeks_inner_loop.wgsl`
/// (`spec/pathwise-ad-greeks` REQ-201, REQ-204, `KernelId::VariableAnnuityGreeks`).
pub fn emit_va_wgsl_dual(spec: &VaKernelSpec) -> String {
    use super::schema::{
        VA_GPU_POLICY_LAYOUT, VA_GREEKS_POLICY_META_LAYOUT, VA_GREEKS_UNIFORM_PARAMS_LAYOUT,
        VA_PATH_STATE_LAYOUT, emit_wgsl_const_f32, emit_wgsl_const_u32, emit_wgsl_struct,
    };
    use super::va_greeks::{
        VA_BALANCED_EQUITY_WEIGHT, VA_BALANCED_FI_WEIGHT, VA_LANE_ASSET_CLASS_DELTA, VA_LANE_DELTA,
        VA_LANE_FEE, VA_LANE_LAPSE, VA_LANE_MORTALITY, VA_LANE_NONE, VA_LANE_RHO, VA_LANE_VEGA,
        VA_RF_CLAMP_MAX, VA_RF_CLAMP_MIN,
    };
    let mut out = String::with_capacity(32 * 1024);
    out.push_str(
        r#"// AUTO-GENERATED from `actuarial-math/src/gpu/va_kernel_ir.rs` — DO NOT EDIT BY HAND.
// Regenerate via:
//   cargo test -p actuarial-math --lib gpu::va_kernel_ir::tests::regenerate_va_kernel_files -- --ignored
//
// Forward-mode AD (`vec4<f32>` = `[primal, d_delta, d_rho, d_fee]`) Variable
// Annuity GPU Kernel (`spec/pathwise-ad-greeks`, `KernelId::VariableAnnuityGreeks`).

"#,
    );
    emit_va_wgsl_shared_constants(&mut out);
    emit_wgsl_struct(&mut out, &VA_PATH_STATE_LAYOUT);
    out.push('\n');
    emit_wgsl_struct(&mut out, &VA_GPU_POLICY_LAYOUT);
    out.push('\n');
    emit_wgsl_struct(&mut out, &VA_GREEKS_POLICY_META_LAYOUT);
    out.push('\n');
    emit_wgsl_struct(&mut out, &VA_GREEKS_UNIFORM_PARAMS_LAYOUT);
    out.push_str(
        r#"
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

"#,
    );
    super::dual_wgsl::emit_wgsl_dual_vec4_preamble(&mut out);
    out.push_str(
        r#"

fn sum_sa_dual(sa: array<vec4<f32>, 7>) -> vec4<f32> {
    return sa[0] + sa[1] + sa[2] + sa[3] + sa[4] + sa[5] + sa[6];
}

"#,
    );
    emit_va_wgsl_table_lookups(&mut out);
    emit_wgsl_const_u32(&mut out, "VA_LANE_NONE", VA_LANE_NONE);
    emit_wgsl_const_u32(&mut out, "VA_LANE_DELTA", VA_LANE_DELTA);
    emit_wgsl_const_u32(
        &mut out,
        "VA_LANE_ASSET_CLASS_DELTA",
        VA_LANE_ASSET_CLASS_DELTA,
    );
    emit_wgsl_const_u32(&mut out, "VA_LANE_RHO", VA_LANE_RHO);
    emit_wgsl_const_u32(&mut out, "VA_LANE_FEE", VA_LANE_FEE);
    emit_wgsl_const_u32(&mut out, "VA_LANE_MORTALITY", VA_LANE_MORTALITY);
    emit_wgsl_const_u32(&mut out, "VA_LANE_LAPSE", VA_LANE_LAPSE);
    emit_wgsl_const_u32(&mut out, "VA_LANE_VEGA", VA_LANE_VEGA);
    emit_wgsl_const_f32(
        &mut out,
        "VA_BALANCED_EQUITY_WEIGHT",
        VA_BALANCED_EQUITY_WEIGHT,
    );
    emit_wgsl_const_f32(&mut out, "VA_BALANCED_FI_WEIGHT", VA_BALANCED_FI_WEIGHT);
    emit_wgsl_const_f32(&mut out, "VA_RF_CLAMP_MIN", VA_RF_CLAMP_MIN);
    emit_wgsl_const_f32(&mut out, "VA_RF_CLAMP_MAX", VA_RF_CLAMP_MAX);
    out.push('\n');
    for h in &va_greeks_seeding_helpers() {
        emit_wgsl::emit_wgsl_helper_fn(&mut out, h, &VaWgslHooks);
    }
    out.push_str(
        r#"fn build_dual_seeds_canonical(p: VaGpuPolicy, pmeta: VaGreeksPolicyMeta) -> DualSeeds {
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

"#,
    );

    for h in &spec.helpers {
        emit_wgsl_helper_fn_mode(&mut out, h, ArithMode::Dual);
    }

    out.push_str(
        r#"fn step_va_month_dual(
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
"#,
    );

    emit_wgsl_stmts_mode(
        &mut out,
        &spec.annuitized_body,
        8,
        ArithMode::Dual,
        predeclared_va_vars(),
    );

    out.push_str(
        r#"        st.sa = sa;
        st.inforce = next_inforce;
        st.u0 = vec4<u32>(month + 1u, st.u0.y + 1u, maturity_month, flags);
        return DualStepOutcome(st, guarantee_claims, rider_fees, total_fees, expenses);
    }

    let was_depleted = (flags & FLAG_DEPLETED) != 0u;
    let has_wd = (flags & FLAG_HAS_WITHDRAWN) != 0u;
    var initial_gmdb = d_const(p.contract0.w);
    var initial_lb = d_const(p.contract1.x);

"#,
    );

    emit_wgsl_stmts_mode(
        &mut out,
        &spec.month_body,
        4,
        ArithMode::Dual,
        predeclared_va_vars(),
    );

    out.push_str(
        r#"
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

"#,
    );
    emit_va_greeks_entry_point(&mut out, "va_greeks_inner_sp", true);
    emit_va_greeks_entry_point(&mut out, "va_greeks_inner_sp_chunk", false);
    out
}

fn emit_va_greeks_entry_point(out: &mut String, entry_name: &str, canonical_base_chunk: bool) {
    let lane_setup = if canonical_base_chunk {
        ""
    } else {
        r#"    let lk = params.lane_kind;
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
"#
    };
    let build_seeds_call = if canonical_base_chunk {
        "build_dual_seeds_canonical(p, pmeta)"
    } else {
        "build_dual_seeds(p, pmeta)"
    };
    let seed_state_call = if canonical_base_chunk {
        "seed_dual_state_canonical(raw_st, p)"
    } else {
        "seed_dual_state(raw_st, p)"
    };
    let dec_step = if canonical_base_chunk {
        r#"                    let q_m = d_const(lookup_q(mort_cell, st.u0.x));
                    let w_m = d_const(lookup_w(lapse_cell, st.u0.x));"#
    } else {
        r#"                    let q_raw = lookup_q(mort_cell, st.u0.x);
                    let w_raw = lookup_w(lapse_cell, st.u0.x);
                    var q_m = d_const(q_raw);
                    if (has_mort) { q_m = seed_decrement_dual(q_raw, VA_LANE_MORTALITY); }
                    var w_m = d_const(w_raw);
                    if (has_lapse) { w_m = seed_decrement_dual(w_raw, VA_LANE_LAPSE); }"#
    };
    let ret_call = if canonical_base_chunk {
        "build_dual_returns_canonical(returns_buf[r_idx], returns_buf[r_idx + 1u], r_rf, d_rf)"
    } else {
        "build_dual_returns(returns_buf[r_idx], returns_buf[r_idx + 1u], r_rf, d_rf, has_gbm, has_vega, r_idx, vega_slot_stride)"
    };
    let disc_expr = if canonical_base_chunk {
        "let disc = vec4<f32>(disc_val, 0.0, -(active_rate_months / 12.0) * disc_val, 0.0);"
    } else {
        "let disc = vec4<f32>(disc_val, (-(active_rate_months / 12.0) * disc_val) * rho_mask);"
    };
    out.push_str(&format!(
        r#"/// Entry point `{entry_name}`: evaluate batched `(policy, inner_scenario, switch_point)`
/// forward-mode AD continuations and tree-reduce 256 policies per workgroup
/// into `rpart: array<vec4<f32>>` (`[primal, d_lane0, d_lane1, d_lane2]`).
///
/// Dispatch grid: `(num_p_groups, num_scenarios, batch_sp_count)`.
@compute @workgroup_size(256)
fn {entry_name}(
    @builtin(local_invocation_id) lid: vec3<u32>,
    @builtin(workgroup_id) wg_id: vec3<u32>,
) {{
    let li = lid.x;
    let p_grp = wg_id.x;
    let n = wg_id.y;
    let sp_local = wg_id.z;
    let i = p_grp * 256u + li;
    let has_rf = params.has_rf != 0u;
{lane_setup}
    if (params.metric == 2u) {{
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
        if (i < params.num_policies && n < params.num_scenarios) {{
            p = policies[i];
            horizon = min((p.cfg0.z >> 20u) & 0xFFFu, params.max_inner_months);
            if (sp < horizon) {{
                let raw_st = snaps[slot * params.num_policies + i];
                if (va_state_is_live(raw_st.u0.w, raw_st.v1.w)) {{
                    pol_live = true;
                    mort_cell = p.cfg0.w & 0xFFFFu;
                    lapse_cell = (p.cfg0.w >> 16u) & 0xFFFFu;
                    let pmeta = policy_meta[i];
                    seeds = {build_seeds_call};
                    st = {seed_state_call};
                }}
            }}
        }}

        let base_out = ((sp_local * params.num_scenarios + n) * params.num_p_groups + p_grp)
            * params.max_inner_months;

        for (var t: u32 = 0u; t < params.max_inner_months; t = t + 1u) {{
            var month_pv4 = vec4<f32>(0.0);
            if (pol_live && t >= sp && t < horizon) {{
                if (va_state_is_live(st.u0.w, st.inforce.x)) {{
{dec_step}
                    let r_idx = 2u * (rn_off + t);
                    let r_rf = select(0.0, tables_buf[params.rf_offset + rn_off + t], has_rf);
                    let d_rf = select(1.0, select(0.0, 1.0, r_rf > VA_RF_CLAMP_MIN && r_rf < VA_RF_CLAMP_MAX), has_rf);
                    active_rate_months = active_rate_months + d_rf;
                    let ret_arr = {ret_call};
                    let out = step_va_month_dual(st, p, seeds, ret_arr, q_m, w_m);
                    st = out.state;
                    let disc_val = tables_buf[d_off + t + 1u] * inv_d_sp;
                    {disc_expr}
                    month_pv4 = d_mul((out.guarantee_claims + out.expenses - out.total_fees), disc);
                }} else {{
                    pol_live = false;
                }}
            }}
"#
    ));
    super::aggregate::emit_wgsl_workgroup_reduce_256(
        out,
        "            ",
        "shared_pv4",
        "month_pv4",
        "li == 0u && n < params.num_scenarios",
        &["    rpart[base_out + t] = shared_pv4[0u] + shared_pv4[1u];"],
        true,
    );
    out.push_str(&format!(
        r#"        }}
        return;
    }}

    var pv_val = vec4<f32>(0.0);
    if (i < params.num_policies && n < params.num_scenarios) {{
        let slot = params.sp_slot_start + sp_local;
        let sp = sp_map[params.sp_list_offset + slot];
        let p = policies[i];
        let horizon = min((p.cfg0.z >> 20u) & 0xFFFu, params.max_inner_months);
        if (sp < horizon) {{
            let raw_st = snaps[slot * params.num_policies + i];
            if (va_state_is_live(raw_st.u0.w, raw_st.v1.w)) {{
                let mort_cell = p.cfg0.w & 0xFFFFu;
                let lapse_cell = (p.cfg0.w >> 16u) & 0xFFFFu;
                let rn_off = n * params.max_inner_months;
                let disc_stride = params.max_inner_months + 1u;
                let d_off = params.disc_offset + n * disc_stride;
                let inv_d_sp = 1.0 / tables_buf[d_off + sp];
                let pmeta = policy_meta[i];
                let seeds = {build_seeds_call};
                var st = {seed_state_call};
                var active_rate_months: f32 = 0.0;

                var pv = vec4<f32>(0.0);
                for (var t: u32 = sp; t < horizon; t = t + 1u) {{
                    if (!va_state_is_live(st.u0.w, st.inforce.x)) {{
                        break;
                    }}
{dec_step}
                    let r_idx = 2u * (rn_off + t);
                    let r_rf = select(0.0, tables_buf[params.rf_offset + rn_off + t], has_rf);
                    let d_rf = select(1.0, select(0.0, 1.0, r_rf > VA_RF_CLAMP_MIN && r_rf < VA_RF_CLAMP_MAX), has_rf);
                    active_rate_months = active_rate_months + d_rf;
                    let ret_arr = {ret_call};
                    let out = step_va_month_dual(st, p, seeds, ret_arr, q_m, w_m);
                    st = out.state;
                    let disc_val = tables_buf[d_off + t + 1u] * inv_d_sp;
                    {disc_expr}
                    if (params.metric == 0u) {{
                        pv = pv + d_mul(out.guarantee_claims, disc);
                    }} else {{
                        pv = pv + d_mul((out.guarantee_claims - out.rider_fees), disc);
                    }}
                }}
                pv_val = pv;
            }}
        }}
    }}

    // 256-wide workgroup tree reduction in shared memory (uniform barriers).
"#
    ));
    super::aggregate::emit_wgsl_workgroup_reduce_256(
        out,
        "    ",
        "shared_pv4",
        "pv_val",
        "li == 0u",
        &[
            "    let out_idx = (sp_local * params.num_scenarios + n) * params.num_p_groups + p_grp;",
            "    rpart[out_idx] = shared_pv4[0u] + shared_pv4[1u];",
        ],
        false,
    );
    out.push_str("}\n");
    if canonical_base_chunk {
        out.push('\n');
    }
}

// ── Rust Emitter (`generated_va_kernel.rs` & `generated_va_greeks_kernel.rs`) ──

struct VaRustHooks;

impl RustEmitHooks for VaRustHooks {
    fn emit_call(&self, name: &str, args: &[String]) -> String {
        self.emit_call_mode(name, args, ArithMode::Primal)
    }

    fn emit_call_mode(&self, name: &str, args: &[String], mode: ArithMode) -> String {
        match (name, mode) {
            ("freq_falls_due", _) => format!("freq_falls_due({})", args.join(", ")),
            ("freq_per_year", ArithMode::Primal) => format!("freq_per_year({})", args.join(", ")),
            ("freq_per_year", ArithMode::Dual) => {
                format!("freq_per_year::<N>({})", args.join(", "))
            }
            ("sc_rate_for_year", ArithMode::Primal) => {
                format!("sc_rate_for_year(p, {})", args.join(", "))
            }
            ("sc_rate_for_year", ArithMode::Dual) => {
                format!("sc_rate_for_year::<N>(p, {})", args.join(", "))
            }
            ("apply_growth", ArithMode::Primal) => format!("apply_growth({})", args.join(", ")),
            ("apply_growth", ArithMode::Dual) => format!("apply_growth::<N>({})", args.join(", ")),
            ("va_table_index", _) => format!("va_table_index_u32({})", args.join(", ")),
            (other, _) => panic!("unknown VA Rust helper call '{other}'"),
        }
    }

    fn emit_ncf(&self, _out: &mut String, _pad: &str, _ncf_expr: &str) {
        unreachable!("VA IR does not emit EmitNcf")
    }

    fn emit_terminate(&self, _out: &mut String, _pad: &str) {
        unreachable!("VA IR does not emit Terminate")
    }

    fn emit_policy(&self, field: &str, mode: ArithMode, _is_float: bool) -> String {
        VaPolicyField::from_name(field)
            .unwrap_or_else(|| panic!("unknown VA policy field '{field}'"))
            .rust_expr_mode(mode)
    }

    fn dual_float_type(&self) -> &'static str {
        "Dual<f64, N>"
    }

    fn dual_const(&self, expr: &str) -> String {
        format!("Dual::<f64, N>::constant({expr})")
    }

    fn emit_dual_float_lit(&self, v: f64) -> String {
        format!("Dual::<f64, N>::constant({}_f64)", fmt_f(v))
    }

    fn emit_select(&self, cond: &str, if_true: &str, if_false: &str) -> String {
        format!("(if {cond} {{ {if_true} }} else {{ {if_false} }})")
    }

    fn emit_intrinsic(
        &self,
        out: &mut String,
        pad: &str,
        name: &str,
        raw_args: &[Expr],
        rendered: &[String],
        mode: ArithMode,
    ) {
        let zero_lit = match mode {
            ArithMode::Primal => "0.0_f64",
            ArithMode::Dual => "Dual::<f64, N>::zero()",
        };
        let zero_short = match mode {
            ArithMode::Primal => "0.0",
            ArithMode::Dual => "Dual::zero()",
        };
        let one_plus_ret = match mode {
            ArithMode::Primal => "(1.0 + returns[c])",
            ArithMode::Dual => "(Dual::one() + returns[c])",
        };
        let sum_sa_decl = match mode {
            ArithMode::Primal => "let s_sum: f64 = sa.iter().take(7).sum();",
            ArithMode::Dual => "let s_sum: Dual<f64, N> = sum_sa_dual(&sa);",
        };
        let sum_sa_r_decl = match mode {
            ArithMode::Primal => "let s_sum_r: f64 = sa.iter().take(7).sum();",
            ArithMode::Dual => "let s_sum_r: Dual<f64, N> = sum_sa_dual(&sa);",
        };
        let val_suffix = match mode {
            ArithMode::Primal => "",
            ArithMode::Dual => ".val",
        };

        match name {
            "va_sa_add_prem" => {
                let p_expr = &rendered[0];
                writeln!(out, "{pad}for c in 0..7 {{").unwrap();
                writeln!(out, "{pad}    sa[c] += {p_expr} * p.alloc[c];").unwrap();
                writeln!(out, "{pad}}}").unwrap();
            }
            "va_sa_zero" => {
                writeln!(out, "{pad}for c in 0..7 {{").unwrap();
                writeln!(out, "{pad}    sa[c] = {zero_short};").unwrap();
                writeln!(out, "{pad}}}").unwrap();
            }
            "va_sa_growth" => {
                let [
                    Expr::Var(av_before),
                    Expr::Var(reb_var),
                    Expr::Var(month_var),
                    Expr::Var(target_var),
                ] = raw_args
                else {
                    panic!("invalid va_sa_growth args: {raw_args:?}");
                };
                let alloc_mul = match mode {
                    ArithMode::Primal => "p.alloc[c] * (1.0 + returns[c]) * p.exp_factor[c]",
                    ArithMode::Dual => "p.alloc[c] * (Dual::one() + returns[c]) * p.exp_factor[c]",
                };
                writeln!(out, "{pad}if {reb_var} == 0 {{").unwrap();
                writeln!(out, "{pad}    let mut factor = {zero_lit};").unwrap();
                writeln!(out, "{pad}    for c in 0..7 {{").unwrap();
                writeln!(out, "{pad}        factor += {alloc_mul};").unwrap();
                writeln!(out, "{pad}    }}").unwrap();
                writeln!(
                    out,
                    "{pad}    {target_var} = ({av_before} * factor).max({zero_short});"
                )
                .unwrap();
                writeln!(out, "{pad}    for c in 0..7 {{").unwrap();
                writeln!(out, "{pad}        sa[c] = {target_var} * p.alloc[c];").unwrap();
                writeln!(out, "{pad}    }}").unwrap();
                writeln!(out, "{pad}}} else {{").unwrap();
                writeln!(out, "{pad}    {sum_sa_decl}").unwrap();
                writeln!(
                    out,
                    "{pad}    if rebalancing_falls_due({reb_var}, {month_var}) || s_sum{val_suffix} <= 0.0 {{"
                )
                .unwrap();
                writeln!(out, "{pad}        for c in 0..7 {{").unwrap();
                writeln!(out, "{pad}            sa[c] = {av_before} * p.alloc[c];").unwrap();
                writeln!(out, "{pad}        }}").unwrap();
                writeln!(out, "{pad}    }} else {{").unwrap();
                writeln!(out, "{pad}        let k = {av_before} / s_sum;").unwrap();
                writeln!(out, "{pad}        for c in 0..7 {{").unwrap();
                writeln!(out, "{pad}            sa[c] *= k;").unwrap();
                writeln!(out, "{pad}        }}").unwrap();
                writeln!(out, "{pad}    }}").unwrap();
                writeln!(out, "{pad}    let mut grown_sum = {zero_lit};").unwrap();
                writeln!(out, "{pad}    for c in 0..7 {{").unwrap();
                writeln!(
                    out,
                    "{pad}        sa[c] = (sa[c] * ({one_plus_ret} * p.exp_factor[c])).max({zero_short});"
                )
                .unwrap();
                writeln!(out, "{pad}        grown_sum += sa[c];").unwrap();
                writeln!(out, "{pad}    }}").unwrap();
                writeln!(out, "{pad}    {target_var} = grown_sum.max({zero_short});").unwrap();
                writeln!(out, "{pad}}}").unwrap();
            }
            "va_sa_rescale" => {
                let [
                    Expr::Var(av_var),
                    Expr::Var(reb_var),
                    Expr::LitBool(only_when_unblended),
                    Expr::LitF(min_sum_threshold),
                    Expr::LitBool(fallback_to_alloc),
                ] = raw_args
                else {
                    panic!("invalid va_sa_rescale args: {raw_args:?}");
                };
                let thr = fmt_f(*min_sum_threshold);
                if *only_when_unblended {
                    writeln!(out, "{pad}if {reb_var} != 0 {{").unwrap();
                    writeln!(out, "{pad}    {sum_sa_r_decl}").unwrap();
                    writeln!(out, "{pad}    if s_sum_r{val_suffix} > {thr}_f64 {{").unwrap();
                    writeln!(out, "{pad}        let k_r = {av_var} / s_sum_r;").unwrap();
                    writeln!(out, "{pad}        for c in 0..7 {{").unwrap();
                    writeln!(out, "{pad}            sa[c] *= k_r;").unwrap();
                    writeln!(out, "{pad}        }}").unwrap();
                    writeln!(out, "{pad}    }}").unwrap();
                    writeln!(out, "{pad}}} else {{").unwrap();
                    writeln!(out, "{pad}    for c in 0..7 {{").unwrap();
                    writeln!(out, "{pad}        sa[c] = {av_var} * p.alloc[c];").unwrap();
                    writeln!(out, "{pad}    }}").unwrap();
                    writeln!(out, "{pad}}}").unwrap();
                } else {
                    writeln!(out, "{pad}{sum_sa_r_decl}").unwrap();
                    writeln!(out, "{pad}if s_sum_r{val_suffix} > {thr}_f64 {{").unwrap();
                    writeln!(out, "{pad}    let k_r = {av_var} / s_sum_r;").unwrap();
                    writeln!(out, "{pad}    for c in 0..7 {{").unwrap();
                    writeln!(out, "{pad}        sa[c] *= k_r;").unwrap();
                    writeln!(out, "{pad}    }}").unwrap();
                    if *fallback_to_alloc {
                        writeln!(out, "{pad}}} else {{").unwrap();
                        writeln!(out, "{pad}    for c in 0..7 {{").unwrap();
                        writeln!(out, "{pad}        sa[c] = {av_var} * p.alloc[c];").unwrap();
                        writeln!(out, "{pad}    }}").unwrap();
                    }
                    writeln!(out, "{pad}}}").unwrap();
                }
            }
            other => panic!("unknown VA Rust intrinsic '{other}'"),
        }
    }
}

fn emit_rust_stmts_mode(
    out: &mut String,
    stmts: &[Stmt],
    indent: usize,
    mode: ArithMode,
    scope: HashMap<&'static str, VarInfo>,
) {
    match mode {
        ArithMode::Primal => {
            emit_rust::emit_rust_stmts(out, stmts, indent, FloatWidth::F64, &VaRustHooks);
        }
        ArithMode::Dual => {
            let mut env = VaScope::new(scope);
            let mut dual_hooks = NoopDualStmtHooks;
            emit_rust::emit_rust_dual_stmts(
                out,
                stmts,
                indent,
                &mut env,
                &VaRustHooks,
                &mut dual_hooks,
            );
        }
    }
}

fn emit_rust_type_mode(ty: IrType, mode: ArithMode) -> &'static str {
    match (ty, mode) {
        (IrType::Float, ArithMode::Dual) => VaRustHooks.dual_float_type(),
        _ => emit_rust::rust_type_for_mode(ty, FloatWidth::F64, mode),
    }
}

fn helper_uses_float(h: &VaHelperFn) -> bool {
    h.ret == IrType::Float || h.params.iter().any(|&(_, t)| t == IrType::Float)
}

fn emit_rust_helper_fn_mode(out: &mut String, h: &VaHelperFn, mode: ArithMode) {
    let mut scope = HashMap::new();
    let mut sig_params: Vec<String> = Vec::with_capacity(h.params.len() + 1);
    if h.takes_policy {
        sig_params.push("p: &VaPolicyF64".to_string());
    }
    for &(pname, pty) in &h.params {
        sig_params.push(format!("{pname}: {}", emit_rust_type_mode(pty, mode)));
        scope.insert(
            pname,
            VarInfo {
                ty: pty,
                mutable: false,
            },
        );
    }
    let generics = if mode == ArithMode::Dual && helper_uses_float(h) {
        "<const N: usize>"
    } else {
        ""
    };
    writeln!(out, "#[inline]").unwrap();
    writeln!(
        out,
        "fn {}{}({}) -> {} {{",
        h.name,
        generics,
        sig_params.join(", "),
        emit_rust_type_mode(h.ret, mode)
    )
    .unwrap();
    emit_rust_stmts_mode(out, &h.body, 4, mode, scope);
    writeln!(out, "}}\n").unwrap();
}

/// Emit the complete Rust `f64` source for `actuarial-math/src/gpu/generated_va_kernel.rs`.
pub fn emit_va_rust(spec: &VaKernelSpec) -> String {
    emit_va_rust_mode(spec, ArithMode::Primal)
}

/// Emit the complete forward-mode AD Rust `Dual<f64, N>` source for
/// `actuarial-math/src/gpu/generated_va_greeks_kernel.rs`
/// (`spec/pathwise-ad-greeks` REQ-201).
pub fn emit_va_rust_dual(spec: &VaKernelSpec) -> String {
    emit_va_rust_mode(spec, ArithMode::Dual)
}

fn emit_va_rust_mode(spec: &VaKernelSpec, mode: ArithMode) -> String {
    let mut out = String::with_capacity(24 * 1024);
    out.push_str(
        r#"// AUTO-GENERATED from `actuarial-math/src/gpu/va_kernel_ir.rs` — DO NOT EDIT BY HAND.
// Regenerate via:
//   cargo test -p actuarial-math --lib gpu::va_kernel_ir::tests::regenerate_va_kernel_files -- --ignored

#![allow(clippy::all, unused_parens, unused_mut, unused_assignments)]

"#,
    );
    match mode {
        ArithMode::Primal => {
            out.push_str("use super::va_nested::{VaMonthOutcome, VaPathStateF64, VaPolicyF64};\n\n")
        }
        ArithMode::Dual => out.push_str(
            "use crate::ad::Dual;\n\
             use super::va_greeks::{\n\
                 VA_BALANCED_EQUITY_WEIGHT, VA_BALANCED_FI_WEIGHT, VA_LANE_ASSET_CLASS_DELTA,\n\
                 VA_LANE_DELTA, VA_LANE_FEE, VA_LANE_MORTALITY, VA_LANE_RHO, VaDualMonthOutcome,\n\
                 VaDualPathState, VaDualPolicySeeds,\n\
             };\n\
             use super::va_nested::VaPolicyF64;\n\n",
        ),
    }
    out.push_str(
        r#"use super::va_nested::{
    FLAG_ANNUITIZATION_MONTH_SHIFT, FLAG_ANNUITIZED, FLAG_DEPLETED, FLAG_HAS_WITHDRAWN,
    FLAG_RETIRED, VA_AV_DEPLETION_THRESHOLD as AV_DEPLETION_THRESHOLD,
};

const INFORCE_FLOOR: f64 = crate::policy_month::conventions::INFORCE_FLOOR;

"#,
    );
    match mode {
        ArithMode::Primal => {
            for h in &va_common_scalar_helpers() {
                emit_rust::emit_rust_helper_fn(&mut out, h, FloatWidth::F64, &VaRustHooks);
            }
            out.push_str(
                "#[inline]\n\
                 pub(crate) fn lookup_va_table_f64(\n\
                     table: &[f64],\n\
                     offset: u32,\n\
                     cell: u32,\n\
                     stride: u32,\n\
                     policy_month: u32,\n\
                 ) -> f64 {\n",
            );
            emit_rust::emit_rust_stmts(
                &mut out,
                &va_table_lookup_body(),
                4,
                FloatWidth::F64,
                &VaRustHooks,
            );
            out.push_str("}\n\n");
        }
        ArithMode::Dual => {
            out.push_str(
                r#"use super::generated_va_kernel::va_state_is_live_f64;

#[inline(always)]
fn sum_sa_dual<const N: usize>(sa: &[Dual<f64, N>; 8]) -> Dual<f64, N> {
    let mut acc = Dual::<f64, N>::zero();
    for c in 0..7 {
        acc += sa[c];
    }
    acc
}

"#,
            );
            for h in &va_greeks_seeding_helpers() {
                emit_rust::emit_rust_helper_fn(&mut out, h, FloatWidth::F64, &VaRustHooks);
            }
        }
    }

    for h in &spec.helpers {
        emit_rust_helper_fn_mode(&mut out, h, mode);
    }

    match mode {
        ArithMode::Primal => out.push_str(
            r#"/// Generated `f64` mirror of `va_inner_loop.wgsl::step_va_month`.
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
"#,
        ),
        ArithMode::Dual => out.push_str(
            r#"/// Generated forward-mode AD (`Dual<f64, N>`) mirror of `step_va_month`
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
"#,
        ),
    }

    out.push_str(
        r#"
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
"#,
    );

    let outcome_ty = match mode {
        ArithMode::Primal => "VaMonthOutcome",
        ArithMode::Dual => "VaDualMonthOutcome",
    };
    emit_rust_stmts_mode(
        &mut out,
        &spec.annuitized_body,
        8,
        mode,
        predeclared_va_vars(),
    );

    writeln!(
        out,
        "        state.inforce = next_inforce;\n\
         \x20       state.flags = flags;\n\
         \x20       state.policy_month = month + 1;\n\
         \x20       state.attained_age_months += 1;\n\
         \x20       return {outcome_ty} {{\n\
         \x20           guarantee_claims,\n\
         \x20           rider_fees,\n\
         \x20           total_fees,\n\
         \x20           expenses,\n\
         \x20       }};\n\
         \x20   }}\n\n\
         \x20   let was_depleted = (flags & FLAG_DEPLETED) != 0;\n\
         \x20   let has_wd = (flags & FLAG_HAS_WITHDRAWN) != 0;"
    )
    .unwrap();
    match mode {
        ArithMode::Primal => out.push_str(
            "    let mut initial_gmdb = p.initial_gmdb_base;\n\
             \x20   let mut initial_lb = p.initial_lb_base;\n\n",
        ),
        ArithMode::Dual => out.push_str(
            "    let mut initial_gmdb = Dual::<f64, N>::constant(p.initial_gmdb_base);\n\
             \x20   let mut initial_lb = Dual::<f64, N>::constant(p.initial_lb_base);\n\n",
        ),
    }

    emit_rust_stmts_mode(&mut out, &spec.month_body, 4, mode, predeclared_va_vars());

    writeln!(
        out,
        "\n    state.sa = sa;\n\
         \x20   state.account_value = av;\n\
         \x20   state.gmdb_base = gmdb_base;\n\
         \x20   state.lb_base = lb_base;\n\
         \x20   state.gmwb_balance_or_gawa = gmwb_bal_or_gawa;\n\
         \x20   state.free_wd_base = free_wd_base;\n\
         \x20   state.free_wd_remaining = free_wd_rem;\n\
         \x20   state.gawa_rem_or_annuity_pay = gawa_rem_or_pay;\n\
         \x20   state.maturity_month = maturity_month;\n\
         \x20   state.inforce = next_inforce;\n\
         \x20   state.flags = flags;\n\
         \x20   state.policy_month = month + 1;\n\
         \x20   state.attained_age_months += 1;\n\n\
         \x20   {outcome_ty} {{\n\
         \x20       guarantee_claims,\n\
         \x20       rider_fees,\n\
         \x20       total_fees,\n\
         \x20       expenses,\n\
         \x20   }}\n\
         }}"
    )
    .unwrap();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn va_mechanics_cover_all_registered_ids_without_duplicates() {
        let mechs = va_mechanics();
        let ids: HashSet<MechanicId> = mechs.iter().map(|m| m.id).collect();
        assert_eq!(
            ids.len(),
            mechs.len(),
            "duplicate MechanicId in va_mechanics"
        );
        for &expected in MechanicId::ALL_VA {
            assert!(
                ids.contains(&expected),
                "MechanicId::{expected:?} missing from va_mechanics()"
            );
        }
        assert_eq!(ids.len(), MechanicId::ALL_VA.len());
    }

    #[test]
    fn va_ir_validator_rejects_unbacked_none_and_undefined_vars() {
        let bad_none = VaKernelMechanic {
            id: MechanicId::VaGmdb,
            phases: vec![(
                VaPhase::RiderFees,
                vec![Stmt::Assign {
                    name: "gmdb_fee",
                    expr: lit_f(10.0),
                }],
            )],
            finiteness: VaFinitenessContract::None {
                rationale: "claimed none",
            },
        };
        let err = validate_va_mechanic_finiteness(&bad_none).unwrap_err();
        assert!(err.to_string().contains("gmdb_fee"), "{err}");

        let empty_env = VaKernelMechanic {
            id: MechanicId::VaGmab,
            phases: vec![],
            finiteness: VaFinitenessContract::BoundedCashFlow {
                envelope_description: "   ",
                preserves_f32_finite: true,
            },
        };
        assert!(validate_va_mechanic_finiteness(&empty_env).is_err());

        let undef_var = VaKernelMechanic {
            id: MechanicId::VaGmmb,
            phases: vec![(
                VaPhase::Benefits,
                vec![Stmt::Let {
                    name: "x",
                    expr: var("does_not_exist"),
                }],
            )],
            finiteness: VaFinitenessContract::None {
                rationale: "no cash flow",
            },
        };
        let err = assemble_va_kernel(&[undef_var]).unwrap_err();
        assert!(err.to_string().contains("does_not_exist"), "{err}");
    }

    #[test]
    fn va_ir_validator_rejects_unknown_policy_field_and_undeclared_intrinsic() {
        let bad_policy = VaKernelMechanic {
            id: MechanicId::VaGmmb,
            phases: vec![(
                VaPhase::Benefits,
                vec![Stmt::Let {
                    name: "x",
                    expr: Expr::Policy("nonexistent_va_field"),
                }],
            )],
            finiteness: VaFinitenessContract::None {
                rationale: "no cash flow",
            },
        };
        let err = validate_va_mechanic_finiteness(&bad_policy).unwrap_err();
        assert!(err.to_string().contains("nonexistent_va_field"), "{err}");

        let bad_intrinsic = VaKernelMechanic {
            id: MechanicId::VaGmmb,
            phases: vec![(
                VaPhase::Benefits,
                vec![intrinsic("undeclared_va_intrinsic", vec![])],
            )],
            finiteness: VaFinitenessContract::None {
                rationale: "no cash flow",
            },
        };
        let err = validate_va_mechanic_finiteness(&bad_intrinsic).unwrap_err();
        assert!(err.to_string().contains("undeclared_va_intrinsic"), "{err}");
    }

    /// CI drift gate: checked-in `va_inner_loop.wgsl` must be byte-identical to
    /// `emit_va_wgsl(&va_kernel_spec())`.
    #[test]
    fn assembled_va_wgsl_is_byte_identical_to_checked_in_file() {
        let expected = emit_va_wgsl(&va_kernel_spec());
        assert_eq!(
            expected,
            include_str!("va_inner_loop.wgsl"),
            "va_inner_loop.wgsl drifted from va_kernel_ir.rs! Run:\n  cargo test -p actuarial-math --lib gpu::va_kernel_ir::tests::regenerate_va_kernel_files -- --ignored"
        );
    }

    /// CI drift gate: checked-in `generated_va_kernel.rs` must be byte-identical
    /// to `emit_va_rust(&va_kernel_spec())`.
    #[test]
    fn assembled_va_rust_is_byte_identical_to_checked_in_file() {
        let expected = emit_va_rust(&va_kernel_spec());
        assert_eq!(
            expected,
            include_str!("generated_va_kernel.rs"),
            "generated_va_kernel.rs drifted from va_kernel_ir.rs! Run:\n  cargo test -p actuarial-math --lib gpu::va_kernel_ir::tests::regenerate_va_kernel_files -- --ignored"
        );
    }

    /// CI drift gate: checked-in `generated_va_greeks_kernel.rs` must be
    /// byte-identical to `emit_va_rust_dual(&va_kernel_spec())`.
    #[test]
    fn assembled_va_rust_dual_is_byte_identical_to_checked_in_file() {
        let expected = emit_va_rust_dual(&va_kernel_spec());
        assert_eq!(
            expected,
            include_str!("generated_va_greeks_kernel.rs"),
            "generated_va_greeks_kernel.rs drifted from va_kernel_ir.rs! Run:\n  cargo test -p actuarial-math --lib gpu::va_kernel_ir::tests::regenerate_va_kernel_files -- --ignored"
        );
    }

    /// CI drift gate: checked-in `va_greeks_inner_loop.wgsl` must be
    /// byte-identical to `emit_va_wgsl_dual(&va_kernel_spec())`.
    #[test]
    fn assembled_va_wgsl_dual_is_byte_identical_to_checked_in_file() {
        let expected = emit_va_wgsl_dual(&va_kernel_spec());
        assert_eq!(
            expected,
            include_str!("va_greeks_inner_loop.wgsl"),
            "va_greeks_inner_loop.wgsl drifted from va_kernel_ir.rs! Run:\n  cargo test -p actuarial-math --lib gpu::va_kernel_ir::tests::regenerate_va_kernel_files -- --ignored"
        );
    }

    #[test]
    fn va_inforce_floor_matches_conventions_across_wgsl_and_rust() {
        use crate::gpu::generated_va_kernel::step_va_month_f64;
        use crate::gpu::va_nested::{VaPathStateF64, VaPolicyF64};

        let primal_wgsl = emit_va_wgsl(&va_kernel_spec());
        let dual_wgsl = emit_va_wgsl_dual(&va_kernel_spec());
        assert!(
            primal_wgsl.contains("const INFORCE_FLOOR: f32 = 1e-12;"),
            "VA primal WGSL must align INFORCE_FLOOR to 1e-12"
        );
        assert!(
            dual_wgsl.contains("const INFORCE_FLOOR: f32 = 1e-12;"),
            "VA dual WGSL must align INFORCE_FLOOR to 1e-12"
        );
        assert!(
            !primal_wgsl.contains("INFORCE_FLOOR: f32 = 1e-6")
                && !dual_wgsl.contains("INFORCE_FLOOR: f32 = 1e-6"),
            "stale 1e-6 INFORCE_FLOOR must not remain in VA WGSL"
        );

        let mut policy = VaPolicyF64::default();
        policy.alloc[0] = 1.0;
        policy.exp_factor[0] = 1.0;
        policy.me_plus_admin_monthly = 0.001;
        policy.single_premium = 100_000.0;

        let make_state = |inforce: f64| {
            let mut st = VaPathStateF64 {
                account_value: 100_000.0,
                inforce,
                policy_month: 2,
                attained_age_months: 60 * 12,
                maturity_month: 360,
                ..VaPathStateF64::default()
            };
            st.sa[0] = 100_000.0;
            st
        };

        // 5e-7 is strictly between 1e-12 and 1e-6: must remain active, not retire early.
        let mut live = make_state(5e-7);
        let live_out = step_va_month_f64(&mut live, &policy, &[0.0; 8], 0.01, 0.0);
        assert_eq!(
            live.flags & 8,
            0,
            "policy with inforce=5e-7 must stay active under 1e-12 floor"
        );
        assert!(live.inforce > 0.0);
        assert!(live_out.total_fees > 0.0);

        // 5e-13 is below 1e-12: must retire immediately.
        let mut dead = make_state(5e-13);
        let dead_out = step_va_month_f64(&mut dead, &policy, &[0.0; 8], 0.01, 0.0);
        assert_ne!(dead.flags & 8, 0, "policy below 1e-12 floor must retire");
        assert_eq!(dead.inforce, 0.0);
        assert_eq!(dead_out.total_fees, 0.0);
    }

    #[test]
    fn single_sourced_va_seeding_lookup_and_liveness_helpers_match_reference_and_edge_cases() {
        use crate::gpu::generated_va_greeks_kernel::{
            gbm_rho_drift_tangent_f64, lane_delta_weight_f64, lane_fee_me_d_f64,
            lane_fee_rider_d_f64, lane_gbm_mask_f64, lane_gmib_pv_d_f64, lane_mort_seed_d_f64,
            monthly_decrement_mult_deriv_f64,
        };
        use crate::gpu::generated_va_kernel::{
            lookup_va_table_f64, va_state_is_live_f64, va_table_index_u32,
        };
        use crate::gpu::va_greeks::{
            DeltaSeedMode, FeeSensitivityTarget, RateRhoMode, VA_BALANCED_EQUITY_WEIGHT,
            VA_BALANCED_FI_WEIGHT, VA_LANE_NONE, VaSensitivity, VegaVolTarget,
        };
        use crate::gpu::va_nested::{FLAG_DEPLETED, FLAG_RETIRED};
        use crate::policy_month::conventions::INFORCE_FLOOR;
        use crate::scenario::AssetClass;

        // 1. WGSL emits shared constants, NaN-safe guard, and arrayLength table guard.
        let dual_wgsl = emit_va_wgsl_dual(&va_kernel_spec());
        assert!(dual_wgsl.contains("const VA_BALANCED_EQUITY_WEIGHT: f32 = 0.6;"));
        assert!(dual_wgsl.contains("const VA_BALANCED_FI_WEIGHT: f32 = 0.4;"));
        assert!(dual_wgsl.contains("const VA_RF_CLAMP_MIN: f32 = -0.5;"));
        assert!(dual_wgsl.contains("const VA_RF_CLAMP_MAX: f32 = 1.0;"));
        assert!(dual_wgsl.contains("if (((r_m > 0.0) && (r_m < 1.0))) {"));
        assert!(dual_wgsl.contains("arrayLength(&tables_buf) == 0u"));
        assert!(dual_wgsl.contains("va_state_is_live("));
        assert!(!dual_wgsl.contains("r_rf > -0.5 && r_rf < 1.0"));

        // 2. va_state_is_live_f64 matches reference bit-identically including NaN / boundary floor.
        for flags in [
            0u32,
            FLAG_RETIRED,
            FLAG_DEPLETED,
            FLAG_RETIRED | FLAG_DEPLETED,
        ] {
            for inforce in [
                -1.0,
                0.0,
                INFORCE_FLOOR * 0.999,
                INFORCE_FLOOR,
                INFORCE_FLOOR * 1.001,
                1.0,
                f64::NAN,
                f64::NEG_INFINITY,
            ] {
                let expected = (flags & FLAG_RETIRED) == 0 && inforce > INFORCE_FLOOR;
                assert_eq!(
                    va_state_is_live_f64(flags, inforce),
                    expected,
                    "va_state_is_live mismatch for flags={flags:#x} inforce={inforce}"
                );
            }
        }

        // 3. lookup_va_table_f64 & va_table_index_u32 match reference across empty, stride=0, pm=0, clamping.
        let tbl: Vec<f64> = (0..30).map(|i| 0.001 * (i as f64 + 1.0)).collect();
        assert_eq!(
            lookup_va_table_f64(&[], 0, 0, 10, 1).to_bits(),
            0.0_f64.to_bits()
        );
        assert_eq!(
            lookup_va_table_f64(&tbl, 0, 0, 0, 1).to_bits(),
            0.0_f64.to_bits()
        );
        for offset in [0u32, 6] {
            for cell in 0u32..2 {
                let stride = 10u32;
                for pm in [0u32, 1, 12, 13, 60, 120, 500] {
                    let yr = (pm.saturating_sub(1) / 12).min(stride - 1);
                    let expected_idx = offset + cell * stride + yr;
                    assert_eq!(va_table_index_u32(offset, cell, stride, pm), expected_idx);
                    assert_eq!(
                        lookup_va_table_f64(&tbl, offset, cell, stride, pm).to_bits(),
                        tbl[expected_idx as usize].to_bits()
                    );
                }
            }
        }

        // 4. All lane_* helpers match reference VaSensitivity semantics bit-for-bit.
        let all_sens = [
            None,
            Some(VaSensitivity::Delta(DeltaSeedMode::TotalAccountValue)),
            Some(VaSensitivity::Delta(DeltaSeedMode::EquityOnly)),
            Some(VaSensitivity::AssetClassDelta(AssetClass::Equity)),
            Some(VaSensitivity::AssetClassDelta(AssetClass::FixedIncome)),
            Some(VaSensitivity::AssetClassDelta(AssetClass::Balanced)),
            Some(VaSensitivity::AssetClassDelta(AssetClass::Alternatives)),
            Some(VaSensitivity::Rho(RateRhoMode::DiscountOnly)),
            Some(VaSensitivity::Rho(RateRhoMode::RiskNeutralGbmDrift)),
            Some(VaSensitivity::Fee(FeeSensitivityTarget::AllFees)),
            Some(VaSensitivity::Fee(FeeSensitivityTarget::ContractMeAdmin)),
            Some(VaSensitivity::Fee(FeeSensitivityTarget::RiderFees)),
            Some(VaSensitivity::Mortality),
            Some(VaSensitivity::Lapse),
            Some(VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm)),
        ];
        for opt in all_sens {
            let (kind, param) = opt
                .map(VaSensitivity::lane_encoding)
                .unwrap_or((VA_LANE_NONE, 0));
            let exp_me: f64 = match opt {
                Some(VaSensitivity::Fee(
                    FeeSensitivityTarget::AllFees | FeeSensitivityTarget::ContractMeAdmin,
                )) => 1.0 / 12.0,
                _ => 0.0,
            };
            assert_eq!(lane_fee_me_d_f64(kind, param).to_bits(), exp_me.to_bits());
            for elected in [false, true] {
                let exp_rider: f64 = match opt {
                    Some(VaSensitivity::Fee(
                        FeeSensitivityTarget::AllFees | FeeSensitivityTarget::RiderFees,
                    )) if elected => 1.0,
                    _ => 0.0,
                };
                assert_eq!(
                    lane_fee_rider_d_f64(kind, param, elected).to_bits(),
                    exp_rider.to_bits()
                );
            }
            let exp_gmib: f64 = match opt {
                Some(VaSensitivity::Rho(_)) => -1.25,
                Some(VaSensitivity::Mortality) => 0.75,
                _ => 0.0,
            };
            assert_eq!(
                lane_gmib_pv_d_f64(kind, -1.25, 0.75).to_bits(),
                exp_gmib.to_bits()
            );
            let exp_mort: f64 = match opt {
                Some(VaSensitivity::Mortality) => 0.35,
                _ => 0.0,
            };
            assert_eq!(
                lane_mort_seed_d_f64(kind, 0.35).to_bits(),
                exp_mort.to_bits()
            );
            let exp_gbm: f64 = match opt {
                Some(VaSensitivity::Rho(RateRhoMode::RiskNeutralGbmDrift)) => 1.0,
                _ => 0.0,
            };
            assert_eq!(lane_gbm_mask_f64(kind, param).to_bits(), exp_gbm.to_bits());
            for c in 0u32..7 {
                let exp_w = match opt {
                    Some(VaSensitivity::Delta(mode)) => mode.class_weight(c as usize),
                    Some(VaSensitivity::AssetClassDelta(cls)) if cls.index() as u32 == c => 1.0,
                    _ => 0.0,
                };
                assert_eq!(
                    lane_delta_weight_f64(kind, param, c).to_bits(),
                    exp_w.to_bits()
                );
            }
        }

        // 5. gbm_rho_drift_tangent_f64 matches reference across all 7 classes + invalid rf guards.
        let raw = [0.02, 0.004, 0.013, -0.015, 0.01, 0.002, 0.025];
        for r_rf in [-0.25, 0.0, 0.04, 0.20] {
            let denom = 12.0 * (1.0 + r_rf);
            let d_eq = (1.0 + raw[0]) / 12.0;
            let d_fi = (1.0 + raw[1]) / denom;
            let expected = [
                d_eq,
                d_fi,
                VA_BALANCED_EQUITY_WEIGHT * d_eq + VA_BALANCED_FI_WEIGHT * d_fi,
                (1.0 + raw[3]) / 12.0,
                (1.0 + raw[4]) / 12.0,
                (1.0 + raw[5]) / denom,
                (1.0 + raw[6]) / 12.0,
            ];
            for (c, &exp) in expected.iter().enumerate() {
                let got = gbm_rho_drift_tangent_f64(c as u32, raw[c], raw[0], raw[1], r_rf);
                assert_eq!(
                    got.to_bits(),
                    exp.to_bits(),
                    "gbm_rho_drift_tangent mismatch c={c} r_rf={r_rf}: got={got} exp={exp}"
                );
            }
        }
        assert_eq!(
            gbm_rho_drift_tangent_f64(1, 0.01, 0.02, 0.01, -1.0).to_bits(),
            0.0_f64.to_bits()
        );
        assert_eq!(
            gbm_rho_drift_tangent_f64(2, 0.01, 0.02, 0.01, f64::NAN).to_bits(),
            0.0_f64.to_bits()
        );

        // 6. monthly_decrement_mult_deriv_f64 matches ln_1p/exp_m1 reference within 1e-14
        //    and returns 0.0 for NaN, ±Inf, <= 0.0, and >= 1.0.
        for bad in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -0.1,
            0.0,
            1.0,
            1.5,
        ] {
            assert_eq!(
                monthly_decrement_mult_deriv_f64(bad).to_bits(),
                0.0_f64.to_bits(),
                "monthly_decrement_mult_deriv must return 0.0 for {bad}"
            );
        }
        for q_m in [
            1e-9_f64, 1e-6, 1e-4, 0.001, 0.01, 0.05, 0.25, 0.5, 0.9, 0.99,
        ] {
            let s_11 = (1.0 - q_m).powi(11);
            let ref_val = -((12.0 * (-q_m).ln_1p()).exp_m1()) / (12.0 * s_11);
            let got = monthly_decrement_mult_deriv_f64(q_m);
            let rel_err = (got - ref_val).abs() / ref_val.abs().max(1e-30);
            assert!(
                rel_err < 1e-14,
                "monthly_decrement_mult_deriv rel_err={rel_err} for q_m={q_m}: got={got} ref={ref_val}"
            );
        }
    }

    /// Developer regeneration helper: writes `va_inner_loop.wgsl`,
    /// `va_greeks_inner_loop.wgsl`, `generated_va_kernel.rs`, and
    /// `generated_va_greeks_kernel.rs` from `va_kernel_spec()`.
    #[test]
    #[ignore = "writes checked-in VA generated kernel files"]
    fn regenerate_va_kernel_files() {
        let spec = va_kernel_spec();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/gpu");
        std::fs::write(dir.join("va_inner_loop.wgsl"), emit_va_wgsl(&spec))
            .expect("write va_inner_loop.wgsl");
        std::fs::write(
            dir.join("va_greeks_inner_loop.wgsl"),
            emit_va_wgsl_dual(&spec),
        )
        .expect("write va_greeks_inner_loop.wgsl");
        std::fs::write(dir.join("generated_va_kernel.rs"), emit_va_rust(&spec))
            .expect("write generated_va_kernel.rs");
        std::fs::write(
            dir.join("generated_va_greeks_kernel.rs"),
            emit_va_rust_dual(&spec),
        )
        .expect("write generated_va_greeks_kernel.rs");
    }
}
