//! Policy loan maintenance (`PolicyLoans`): `Advance` and `Arrears` interest
//! accrual, two-pool collateral crediting differential, overloan termination,
//! utilization reset, and mandatory numeric finiteness contract.

use crate::gpu::kernel_ir::{
    Expr, StateVar, Stmt, Type, add, and, eq, field_expr, ge, gt, lit_f, lit_u, max, min, mul,
    select, sub, var,
};
use crate::gpu::schema::{DefaultValue, PolicyFieldDef, ScalarType};

use super::{CyclePhase, KernelMechanic, MechanicId, UlFinitenessContract};

pub const FIELD_LOAN_BALANCE: PolicyFieldDef = PolicyFieldDef {
    name: "loan_balance",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Outstanding policy loan balance (`spec/gpu-kernel-parity` A2.3).",
};

pub const FIELD_LOAN_RATE_MONTHLY: PolicyFieldDef = PolicyFieldDef {
    name: "loan_rate_monthly",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Monthly policy loan interest rate.",
};

pub const FIELD_LOAN_ACCRUED_INTEREST: PolicyFieldDef = PolicyFieldDef {
    name: "loan_accrued_interest",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Policy loan accrued interest since last anniversary (`Arrears` convention).",
};

pub const FIELD_LOANED_AV: PolicyFieldDef = PolicyFieldDef {
    name: "loaned_av",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Portion of AV designated as loan collateral (earns `loan_credited_rate_monthly`).",
};

pub const FIELD_LOAN_CREDITED_RATE_MONTHLY: PolicyFieldDef = PolicyFieldDef {
    name: "loan_credited_rate_monthly",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Monthly credited rate on `loaned_av`.",
};

pub const FIELD_LOAN_MODE: PolicyFieldDef = PolicyFieldDef {
    name: "loan_mode",
    ty: ScalarType::U32,
    default: DefaultValue::U32(0),
    serde_alias: None,
    doc: "Policy loan maintenance convention: `0` = legacy/simple, `1` = `Advance`, `2` = `Arrears`.",
};

pub const FIELD_LOAN_UTILIZATION_RATE: PolicyFieldDef = PolicyFieldDef {
    name: "loan_utilization_rate",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Policy loan target utilization rate (`0.0` = no automatic reset).",
};

pub const FIELD_PREFERRED_LOAN_AFTER_YEAR: PolicyFieldDef = PolicyFieldDef {
    name: "preferred_loan_after_year",
    ty: ScalarType::U32,
    default: DefaultValue::U32(0),
    serde_alias: None,
    doc: "Policy year after which preferred loan rates apply (`0` = never; active when `policy_year > preferred_loan_after_year`).",
};

pub const FIELD_PREFERRED_LOAN_RATE_MONTHLY: PolicyFieldDef = PolicyFieldDef {
    name: "preferred_loan_rate_monthly",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Monthly interest rate charged on preferred policy loans.",
};

pub const FIELD_PREFERRED_LOAN_CREDITED_RATE_MONTHLY: PolicyFieldDef = PolicyFieldDef {
    name: "preferred_loan_credited_rate_monthly",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Monthly credited rate earned on `loaned_av` when preferred loan tier is active.",
};

static POLICY_LOAN_FIELDS: &[PolicyFieldDef] = &[
    FIELD_LOAN_BALANCE,
    FIELD_LOAN_RATE_MONTHLY,
    FIELD_LOAN_ACCRUED_INTEREST,
    FIELD_LOANED_AV,
    FIELD_LOAN_CREDITED_RATE_MONTHLY,
    FIELD_LOAN_MODE,
    FIELD_LOAN_UTILIZATION_RATE,
];

static PREFERRED_LOAN_FIELDS: &[PolicyFieldDef] = &[
    FIELD_PREFERRED_LOAN_AFTER_YEAR,
    FIELD_PREFERRED_LOAN_RATE_MONTHLY,
    FIELD_PREFERRED_LOAN_CREDITED_RATE_MONTHLY,
];

/// Preferred policy loan tier (`PreferredLoans`, Issue #423 Phase 4 pilot):
/// switches effective loan interest and collateral crediting rates once
/// `policy_year > preferred_loan_after_year` (0-based `dur_year >= preferred_loan_after_year`).
pub fn preferred_loans_mechanic() -> KernelMechanic {
    KernelMechanic {
        id: MechanicId::PreferredLoans,
        policy_fields: PREFERRED_LOAN_FIELDS,
        aux_tables: &[],
        init_lets: vec![],
        state_vars: vec![],
        phases: vec![(
            CyclePhase::PolicyLoanRateResolve,
            vec![
                Stmt::Let {
                    name: "is_preferred_loan",
                    expr: and(
                        gt(field_expr(&FIELD_PREFERRED_LOAN_AFTER_YEAR), lit_u(0)),
                        ge(
                            var("dur_year"),
                            field_expr(&FIELD_PREFERRED_LOAN_AFTER_YEAR),
                        ),
                    ),
                },
                Stmt::Let {
                    name: "eff_loan_rate",
                    expr: select(
                        var("is_preferred_loan"),
                        field_expr(&FIELD_PREFERRED_LOAN_RATE_MONTHLY),
                        field_expr(&FIELD_LOAN_RATE_MONTHLY),
                    ),
                },
                Stmt::Let {
                    name: "eff_loan_cred_rate",
                    expr: select(
                        var("is_preferred_loan"),
                        field_expr(&FIELD_PREFERRED_LOAN_CREDITED_RATE_MONTHLY),
                        field_expr(&FIELD_LOAN_CREDITED_RATE_MONTHLY),
                    ),
                },
            ],
        )],
        finiteness: UlFinitenessContract::BoundedCashFlow {
            envelope_description: "Selects finite preferred vs standard loan interest and collateral crediting rates after preferred_loan_after_year.",
            preserves_f32_finite: true,
        },
    }
}

/// Policy loan maintenance (`Advance` / `Arrears` / legacy), two-pool
/// collateral crediting differential, overloan notice, and utilization reset.
pub fn policy_loans_mechanic() -> KernelMechanic {
    KernelMechanic {
        id: MechanicId::PolicyLoans,
        policy_fields: POLICY_LOAN_FIELDS,
        aux_tables: &[],
        init_lets: vec![],
        state_vars: vec![
            StateVar {
                name: "loan_balance",
                ty: Type::Float,
                init: field_expr(&FIELD_LOAN_BALANCE),
            },
            StateVar {
                name: "loan_accrued",
                ty: Type::Float,
                init: field_expr(&FIELD_LOAN_ACCRUED_INTEREST),
            },
            StateVar {
                name: "loaned_av",
                ty: Type::Float,
                init: field_expr(&FIELD_LOANED_AV),
            },
        ],
        phases: vec![(
            CyclePhase::PolicyLoan,
            vec![
                Stmt::Comment(
                    "5c. Policy loan interest accrual, two-pool differential & overloan notice (A2.3)",
                ),
                Stmt::Var {
                    name: "overloan_terminated",
                    ty: Type::Bool,
                    expr: Expr::LitBool(false),
                },
                Stmt::Var {
                    name: "overloan_payout",
                    ty: Type::Float,
                    expr: lit_f(0.0),
                },
                Stmt::Var {
                    name: "loan_advance_outflow",
                    ty: Type::Float,
                    expr: lit_f(0.0),
                },
                Stmt::Var {
                    name: "loan_repay_inflow",
                    ty: Type::Float,
                    expr: lit_f(0.0),
                },
                Stmt::If {
                    cond: eq(field_expr(&FIELD_LOAN_MODE), lit_u(0)),
                    then_body: vec![Stmt::If {
                        cond: gt(var("loan_balance"), lit_f(0.0)),
                        then_body: vec![Stmt::Assign {
                            name: "loan_balance",
                            expr: mul(
                                var("loan_balance"),
                                add(lit_f(1.0), field_expr(&FIELD_LOAN_RATE_MONTHLY)),
                            ),
                        }],
                        else_body: vec![],
                    }],
                    else_body: vec![
                        Stmt::Let {
                            name: "monthly_loan_int",
                            expr: mul(var("loan_balance"), var("eff_loan_rate")),
                        },
                        Stmt::If {
                            cond: eq(field_expr(&FIELD_LOAN_MODE), lit_u(1)),
                            then_body: vec![Stmt::Assign {
                                name: "loan_balance",
                                expr: add(var("loan_balance"), var("monthly_loan_int")),
                            }],
                            else_body: vec![
                                Stmt::Assign {
                                    name: "loan_accrued",
                                    expr: add(var("loan_accrued"), var("monthly_loan_int")),
                                },
                                Stmt::If {
                                    cond: and(
                                        gt(var("dur_month"), lit_u(0)),
                                        eq(var("dur_mod_12"), lit_u(0)),
                                    ),
                                    then_body: vec![
                                        Stmt::Assign {
                                            name: "loan_balance",
                                            expr: add(var("loan_balance"), var("loan_accrued")),
                                        },
                                        Stmt::Assign {
                                            name: "loan_accrued",
                                            expr: lit_f(0.0),
                                        },
                                    ],
                                    else_body: vec![],
                                },
                            ],
                        },
                        Stmt::Assign {
                            name: "av",
                            expr: add(
                                var("av"),
                                mul(
                                    var("loaned_av"),
                                    sub(var("eff_loan_cred_rate"), var("credited_rate")),
                                ),
                            ),
                        },
                        Stmt::Let {
                            name: "csv_loan",
                            expr: max(sub(var("av"), var("surrender_charge_bop")), lit_f(0.0)),
                        },
                        Stmt::Let {
                            name: "loan_owed_now",
                            expr: add(var("loan_balance"), var("loan_accrued")),
                        },
                        Stmt::If {
                            cond: gt(
                                add(
                                    var("loan_owed_now"),
                                    mul(var("loan_balance"), var("eff_loan_rate")),
                                ),
                                var("csv_loan"),
                            ),
                            then_body: vec![
                                Stmt::Assign {
                                    name: "overloan_payout",
                                    expr: mul(
                                        var("inforce"),
                                        max(sub(var("csv_loan"), var("loan_owed_now")), lit_f(0.0)),
                                    ),
                                },
                                Stmt::Assign {
                                    name: "loan_balance",
                                    expr: lit_f(0.0),
                                },
                                Stmt::Assign {
                                    name: "loan_accrued",
                                    expr: lit_f(0.0),
                                },
                                Stmt::Assign {
                                    name: "loaned_av",
                                    expr: lit_f(0.0),
                                },
                                Stmt::Assign {
                                    name: "inforce",
                                    expr: lit_f(0.0),
                                },
                                Stmt::Assign {
                                    name: "overloan_terminated",
                                    expr: Expr::LitBool(true),
                                },
                            ],
                            else_body: vec![Stmt::If {
                                cond: gt(field_expr(&FIELD_LOAN_UTILIZATION_RATE), lit_f(0.0)),
                                then_body: vec![
                                    Stmt::Let {
                                        name: "av_pos_loan",
                                        expr: max(var("av"), lit_f(0.0)),
                                    },
                                    Stmt::Let {
                                        name: "target_loan",
                                        expr: mul(
                                            var("av_pos_loan"),
                                            field_expr(&FIELD_LOAN_UTILIZATION_RATE),
                                        ),
                                    },
                                    Stmt::Assign {
                                        name: "loaned_av",
                                        expr: min(var("target_loan"), var("av_pos_loan")),
                                    },
                                    Stmt::Let {
                                        name: "loan_delta",
                                        expr: sub(var("target_loan"), var("loan_balance")),
                                    },
                                    Stmt::If {
                                        cond: gt(var("loan_delta"), lit_f(0.0)),
                                        then_body: vec![Stmt::Assign {
                                            name: "loan_advance_outflow",
                                            expr: mul(var("loan_delta"), var("inforce")),
                                        }],
                                        else_body: vec![Stmt::Assign {
                                            name: "loan_repay_inflow",
                                            expr: mul(
                                                sub(lit_f(0.0), var("loan_delta")),
                                                var("inforce"),
                                            ),
                                        }],
                                    },
                                    Stmt::Assign {
                                        name: "loan_balance",
                                        expr: var("target_loan"),
                                    },
                                ],
                                else_body: vec![],
                            }],
                        },
                    ],
                },
            ],
        )],
        finiteness: UlFinitenessContract::BoundedCashFlow {
            envelope_description: "Policy loan accrual, overloan payout <= max(AV - loan, 0), and utilization advance/repayment bounded by AV and loan balance under finite rates.",
            preserves_f32_finite: true,
        },
    }
}
