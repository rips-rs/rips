//! Core account-value loop (`CoreAccountValue`) and modal premium schedule
//! (`ModalPremium`) mechanics for the UL inner-loop kernel.

use crate::gpu::kernel_ir::{
    Expr, StateVar, Stmt, Type, add, eq, field_expr, lit_f, lit_u, lt, max, min, mul, rem, select,
    sub, var,
};
use crate::gpu::schema::{DefaultValue, PolicyFieldDef, ScalarType};

use super::{CyclePhase, KernelMechanic, MechanicId, UlFinitenessContract};

pub const FIELD_ACCOUNT_VALUE: PolicyFieldDef = PolicyFieldDef {
    name: "account_value",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Current account value at the valuation date.",
};

pub const FIELD_FACE_AMOUNT: PolicyFieldDef = PolicyFieldDef {
    name: "face_amount",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Specified face amount / base death benefit.",
};

pub const FIELD_PREMIUM_MONTHLY: PolicyFieldDef = PolicyFieldDef {
    name: "premium_monthly",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Modal premium paid when `(dur_month % premium_interval_months) == 0`.",
};

pub const FIELD_ATTAINED_AGE_MONTHS: PolicyFieldDef = PolicyFieldDef {
    name: "attained_age_months",
    ty: ScalarType::U32,
    default: DefaultValue::U32(0),
    serde_alias: None,
    doc: "Attained age in months at the valuation date.",
};

pub const FIELD_REMAINING_MONTHS: PolicyFieldDef = PolicyFieldDef {
    name: "remaining_months",
    ty: ScalarType::U32,
    default: DefaultValue::U32(0),
    serde_alias: None,
    doc: "Remaining months to maturity.",
};

pub const FIELD_POLICY_MONTH: PolicyFieldDef = PolicyFieldDef {
    name: "policy_month",
    ty: ScalarType::U32,
    default: DefaultValue::U32(0),
    serde_alias: None,
    doc: "Current policy month (0-based completed months since issue).",
};

pub const FIELD_WEIGHT: PolicyFieldDef = PolicyFieldDef {
    name: "weight",
    ty: ScalarType::Float,
    default: DefaultValue::F64(1.0),
    serde_alias: Some("inforce"),
    doc: "Inforce weight scaling the policy's cash flows (`1.0` for a whole policy).",
};

pub const FIELD_TABLE_CELL_INDEX: PolicyFieldDef = PolicyFieldDef {
    name: "table_cell_index",
    ty: ScalarType::U32,
    default: DefaultValue::U32(0),
    serde_alias: None,
    doc: "Dense index into the GPU `cell_tables` directory (`0` for single-cell batches).",
};

pub const FIELD_PREMIUM_INTERVAL_MONTHS: PolicyFieldDef = PolicyFieldDef {
    name: "premium_interval_months",
    ty: ScalarType::U32,
    default: DefaultValue::U32(1),
    serde_alias: None,
    doc: "Months between modal premium payments (`1`, `3`, `6`, `12`; `0` treated as `1`).",
};

static CORE_FIELDS: &[PolicyFieldDef] = &[
    FIELD_ACCOUNT_VALUE,
    FIELD_FACE_AMOUNT,
    FIELD_PREMIUM_MONTHLY,
    FIELD_ATTAINED_AGE_MONTHS,
    FIELD_REMAINING_MONTHS,
    FIELD_POLICY_MONTH,
    FIELD_WEIGHT,
    FIELD_TABLE_CELL_INDEX,
];

static MODAL_PREMIUM_FIELDS: &[PolicyFieldDef] = &[FIELD_PREMIUM_INTERVAL_MONTHS];

/// Core UL state loop: `av`, `inforce`, duration/age counters, mortality lookup,
/// `EmitNcf` posting, termination break, and incremental counter advance.
pub fn core_account_value_mechanic() -> KernelMechanic {
    KernelMechanic {
        id: MechanicId::CoreAccountValue,
        policy_fields: CORE_FIELDS,
        aux_tables: &[],
        init_lets: vec![Stmt::Let {
            name: "init_age_idx",
            expr: min(field_expr(&FIELD_ATTAINED_AGE_MONTHS), lit_u(1439)),
        }],
        state_vars: vec![
            StateVar {
                name: "av",
                ty: Type::Float,
                init: field_expr(&FIELD_ACCOUNT_VALUE),
            },
            StateVar {
                name: "inforce",
                ty: Type::Float,
                init: lit_f(1.0),
            },
            StateVar {
                name: "dur_month",
                ty: Type::U32,
                init: field_expr(&FIELD_POLICY_MONTH),
            },
            StateVar {
                name: "dur_mod_12",
                ty: Type::U32,
                init: rem(field_expr(&FIELD_POLICY_MONTH), lit_u(12)),
            },
            StateVar {
                name: "dur_year",
                ty: Type::U32,
                init: crate::gpu::kernel_ir::div(field_expr(&FIELD_POLICY_MONTH), lit_u(12)),
            },
            StateVar {
                name: "age_idx",
                ty: Type::U32,
                init: var("init_age_idx"),
            },
            StateVar {
                name: "age_year",
                ty: Type::U32,
                init: crate::gpu::kernel_ir::div(var("init_age_idx"), lit_u(12)),
            },
            StateVar {
                name: "age_mod_12",
                ty: Type::U32,
                init: rem(var("init_age_idx"), lit_u(12)),
            },
        ],
        phases: vec![
            (
                CyclePhase::LoopGuard,
                vec![Stmt::If {
                    cond: lt(var("inforce"), Expr::ConstF("INFORCE_FLOOR")),
                    then_body: vec![Stmt::Terminate],
                    else_body: vec![],
                }],
            ),
            (
                CyclePhase::DecrementLookup,
                vec![Stmt::Let {
                    name: "qx",
                    expr: Expr::Table {
                        name: "mortality_table",
                        index: Box::new(var("age_idx")),
                    },
                }],
            ),
            (
                CyclePhase::EmitCashFlow,
                vec![
                    Stmt::EmitNcf {
                        ncf: sub(
                            add(var("premium"), var("loan_repay_inflow")),
                            var("benefits"),
                        ),
                    },
                    Stmt::If {
                        cond: var("terminated"),
                        then_body: vec![Stmt::Terminate],
                        else_body: vec![],
                    },
                ],
            ),
            (
                CyclePhase::AdvanceCounters,
                vec![
                    Stmt::Comment(
                        "Advance incremental integer counters (eliminates per-month / and %)",
                    ),
                    Stmt::Assign {
                        name: "dur_month",
                        expr: add(var("dur_month"), lit_u(1)),
                    },
                    Stmt::Assign {
                        name: "dur_mod_12",
                        expr: add(var("dur_mod_12"), lit_u(1)),
                    },
                    Stmt::If {
                        cond: eq(var("dur_mod_12"), lit_u(12)),
                        then_body: vec![
                            Stmt::Assign {
                                name: "dur_mod_12",
                                expr: lit_u(0),
                            },
                            Stmt::Assign {
                                name: "dur_year",
                                expr: add(var("dur_year"), lit_u(1)),
                            },
                        ],
                        else_body: vec![],
                    },
                    Stmt::If {
                        cond: lt(var("age_idx"), lit_u(1439)),
                        then_body: vec![
                            Stmt::Assign {
                                name: "age_idx",
                                expr: add(var("age_idx"), lit_u(1)),
                            },
                            Stmt::Assign {
                                name: "age_mod_12",
                                expr: add(var("age_mod_12"), lit_u(1)),
                            },
                            Stmt::If {
                                cond: eq(var("age_mod_12"), lit_u(12)),
                                then_body: vec![
                                    Stmt::Assign {
                                        name: "age_mod_12",
                                        expr: lit_u(0),
                                    },
                                    Stmt::Assign {
                                        name: "age_year",
                                        expr: add(var("age_year"), lit_u(1)),
                                    },
                                ],
                                else_body: vec![],
                            },
                        ],
                        else_body: vec![],
                    },
                ],
            ),
        ],
        finiteness: UlFinitenessContract::BoundedCashFlow {
            envelope_description: "Core loop emits weighted net cash flow (premium - benefits) with finite AV, inforce in [0, 1], and clamped mortality lookup.",
            preserves_f32_finite: true,
        },
    }
}

/// Modal premium cadence (`premium_interval_months` in `{1, 3, 6, 12}`): fires
/// modal premium when `prem_rem == 0` and advances `prem_rem` incrementally.
pub fn modal_premium_mechanic() -> KernelMechanic {
    KernelMechanic {
        id: MechanicId::ModalPremium,
        policy_fields: MODAL_PREMIUM_FIELDS,
        aux_tables: &[],
        init_lets: vec![Stmt::Let {
            name: "prem_interval",
            expr: max(field_expr(&FIELD_PREMIUM_INTERVAL_MONTHS), lit_u(1)),
        }],
        state_vars: vec![StateVar {
            name: "prem_rem",
            ty: Type::U32,
            init: rem(field_expr(&FIELD_POLICY_MONTH), var("prem_interval")),
        }],
        phases: vec![
            (
                CyclePhase::Premium,
                vec![
                    Stmt::Comment(
                        "2. Premium (modal payment honoring premium_interval_months, paid by post-lapse survivors)",
                    ),
                    Stmt::Let {
                        name: "prem_fires",
                        expr: eq(var("prem_rem"), lit_u(0)),
                    },
                    Stmt::Let {
                        name: "premium_per_unit",
                        expr: select(
                            var("prem_fires"),
                            field_expr(&FIELD_PREMIUM_MONTHLY),
                            lit_f(0.0),
                        ),
                    },
                    Stmt::Let {
                        name: "premium",
                        expr: mul(var("premium_per_unit"), var("inforce")),
                    },
                ],
            ),
            (
                CyclePhase::AdvanceCounters,
                vec![
                    Stmt::Assign {
                        name: "prem_rem",
                        expr: add(var("prem_rem"), lit_u(1)),
                    },
                    Stmt::If {
                        cond: eq(var("prem_rem"), var("prem_interval")),
                        then_body: vec![Stmt::Assign {
                            name: "prem_rem",
                            expr: lit_u(0),
                        }],
                        else_body: vec![],
                    },
                ],
            ),
        ],
        finiteness: UlFinitenessContract::BoundedCashFlow {
            envelope_description: "Modal premium inflow <= premium_monthly * inforce in [0, premium_monthly].",
            preserves_f32_finite: true,
        },
    }
}
