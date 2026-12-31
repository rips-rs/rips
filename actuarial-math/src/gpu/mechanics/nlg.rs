//! No-Lapse Guarantee mechanics:
//! - [`basic_nlg_mmp_mechanic`] (`BasicNlgMmp`: Minimum Monthly Premium deficit carry)
//! - [`shadow_account_nlg_mechanic`] (`ShadowAccountNlg`: shadow AV roll-forward)
//! - [`premium_funding_nlg_mechanic`] (`PremiumFundingNlg`: accumulated premium schedule)

use crate::gpu::kernel_ir::{
    Expr, StateVar, Stmt, Type, add, and, bit_and, eq, field_expr, ge, gt, le, lit_f, lit_u, lt,
    mul, ne, not, or, sub, table_expr, table_len_expr, var,
};
use crate::gpu::schema::{AuxTableDef, DefaultValue, PolicyFieldDef, ScalarType};

use super::{CyclePhase, KernelMechanic, MechanicId, UlFinitenessContract};

pub const FIELD_SHADOW_AV: PolicyFieldDef = PolicyFieldDef {
    name: "shadow_av",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "No-lapse guarantee shadow account value (`spec/gpu-kernel-parity` A2.2).",
};

pub const FIELD_SHADOW_RATE_MONTHLY: PolicyFieldDef = PolicyFieldDef {
    name: "shadow_rate_monthly",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Monthly NLG shadow crediting rate.",
};

pub const FIELD_HAS_NLG: PolicyFieldDef = PolicyFieldDef {
    name: "has_nlg",
    ty: ScalarType::U32,
    default: DefaultValue::U32(0),
    serde_alias: None,
    doc: "Enhanced NLG mode: `0` = none, `1` = `ShadowAccount`, `2` = `PremiumFunding`.",
};

pub const FIELD_BASIC_NLG_PERIOD_MONTHS: PolicyFieldDef = PolicyFieldDef {
    name: "basic_nlg_period_months",
    ty: ScalarType::U32,
    default: DefaultValue::U32(0),
    serde_alias: None,
    doc: "Basic NLG (Minimum Monthly Premium) protection period in policy months (`0` = none).",
};

pub const FIELD_BASIC_NLG_MMP: PolicyFieldDef = PolicyFieldDef {
    name: "basic_nlg_mmp",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Basic NLG required Minimum Monthly Premium (dollars/month).",
};

pub const FIELD_BASIC_NLG_CREDITED: PolicyFieldDef = PolicyFieldDef {
    name: "basic_nlg_credited",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Basic NLG cumulative credited premiums at valuation date.",
};

pub const FIELD_BASIC_NLG_REQUIRED: PolicyFieldDef = PolicyFieldDef {
    name: "basic_nlg_required",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Basic NLG cumulative required premiums at valuation date.",
};

pub const FIELD_NLG_ACCUM_VALUE: PolicyFieldDef = PolicyFieldDef {
    name: "nlg_accum_value",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Initial `PremiumFunding` NLG accumulated value at valuation date.",
};

pub const FIELD_NLG_ACCUM_RATE_MONTHLY: PolicyFieldDef = PolicyFieldDef {
    name: "nlg_accum_rate_monthly",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Monthly accumulation interest rate for `PremiumFunding` NLG.",
};

pub const FIELD_NLG_GUARANTEE_MONTHS: PolicyFieldDef = PolicyFieldDef {
    name: "nlg_guarantee_months",
    ty: ScalarType::U32,
    default: DefaultValue::U32(0),
    serde_alias: None,
    doc: "`PremiumFunding` NLG guarantee period in 1-based policy months (`0` = unlimited).",
};

pub const FIELD_NLG_FLAGS: PolicyFieldDef = PolicyFieldDef {
    name: "nlg_flags",
    ty: ScalarType::U32,
    default: DefaultValue::U32(0),
    serde_alias: None,
    doc: "`PremiumFunding` NLG flags bitmask (`active=1 | ever_failed=2 | catch_up=4 | test_on_prem_date=8`).",
};

pub const TABLE_NLG_SCHEDULE: AuxTableDef = AuxTableDef {
    name: "nlg_schedule_table",
    wgsl_offset: "nlg_schedule_offset",
    wgsl_len: "nlg_schedule_size",
    doc: "Policy-year-indexed `PremiumFunding` NLG required accumulated value threshold (`index = policy_year - 1`).",
};

static SHADOW_NLG_FIELDS: &[PolicyFieldDef] =
    &[FIELD_SHADOW_AV, FIELD_SHADOW_RATE_MONTHLY, FIELD_HAS_NLG];

static BASIC_NLG_FIELDS: &[PolicyFieldDef] = &[
    FIELD_BASIC_NLG_PERIOD_MONTHS,
    FIELD_BASIC_NLG_MMP,
    FIELD_BASIC_NLG_CREDITED,
    FIELD_BASIC_NLG_REQUIRED,
];

static PF_NLG_FIELDS: &[PolicyFieldDef] = &[
    FIELD_NLG_ACCUM_VALUE,
    FIELD_NLG_ACCUM_RATE_MONTHLY,
    FIELD_NLG_GUARANTEE_MONTHS,
    FIELD_NLG_FLAGS,
];

static PF_NLG_TABLES: &[AuxTableDef] = &[TABLE_NLG_SCHEDULE];

/// Enhanced `PremiumFunding` NLG test executed immediately after `ApplyPremium`.
pub fn premium_funding_nlg_mechanic() -> KernelMechanic {
    KernelMechanic {
        id: MechanicId::PremiumFundingNlg,
        policy_fields: PF_NLG_FIELDS,
        aux_tables: PF_NLG_TABLES,
        init_lets: vec![],
        state_vars: vec![
            StateVar {
                name: "nlg_accum",
                ty: Type::Float,
                init: field_expr(&FIELD_NLG_ACCUM_VALUE),
            },
            StateVar {
                name: "pf_nlg_active",
                ty: Type::Bool,
                init: and(
                    eq(field_expr(&FIELD_HAS_NLG), lit_u(2)),
                    ne(bit_and(field_expr(&FIELD_NLG_FLAGS), lit_u(1)), lit_u(0)),
                ),
            },
            StateVar {
                name: "pf_nlg_ever_failed",
                ty: Type::Bool,
                init: ne(bit_and(field_expr(&FIELD_NLG_FLAGS), lit_u(2)), lit_u(0)),
            },
        ],
        phases: vec![(
            CyclePhase::NlgPreCharge,
            vec![
                Stmt::Comment(
                    "2a. Enhanced NLG (PremiumFunding test immediately after ApplyPremium)",
                ),
                Stmt::If {
                    cond: eq(field_expr(&FIELD_HAS_NLG), lit_u(2)),
                    then_body: vec![Stmt::If {
                        cond: and(
                            gt(field_expr(&FIELD_NLG_GUARANTEE_MONTHS), lit_u(0)),
                            gt(
                                add(var("dur_month"), lit_u(1)),
                                field_expr(&FIELD_NLG_GUARANTEE_MONTHS),
                            ),
                        ),
                        then_body: vec![Stmt::Assign {
                            name: "pf_nlg_active",
                            expr: Expr::LitBool(false),
                        }],
                        else_body: vec![
                            Stmt::Assign {
                                name: "nlg_accum",
                                expr: add(
                                    mul(
                                        var("nlg_accum"),
                                        add(lit_f(1.0), field_expr(&FIELD_NLG_ACCUM_RATE_MONTHLY)),
                                    ),
                                    var("premium_per_unit"),
                                ),
                            },
                            Stmt::Let {
                                name: "test_on_prem_date",
                                expr: ne(bit_and(field_expr(&FIELD_NLG_FLAGS), lit_u(8)), lit_u(0)),
                            },
                            Stmt::Let {
                                name: "should_test",
                                expr: or(
                                    not(var("test_on_prem_date")),
                                    gt(var("premium_per_unit"), lit_f(0.0)),
                                ),
                            },
                            Stmt::If {
                                cond: var("should_test"),
                                then_body: vec![
                                    Stmt::Var {
                                        name: "nlg_threshold",
                                        ty: Type::Float,
                                        expr: lit_f(0.0),
                                    },
                                    Stmt::Let {
                                        name: "nlg_yr_idx",
                                        expr: var("dur_year"),
                                    },
                                    Stmt::If {
                                        cond: lt(
                                            var("nlg_yr_idx"),
                                            table_len_expr(&TABLE_NLG_SCHEDULE),
                                        ),
                                        then_body: vec![Stmt::Assign {
                                            name: "nlg_threshold",
                                            expr: table_expr(
                                                &TABLE_NLG_SCHEDULE,
                                                var("nlg_yr_idx"),
                                            ),
                                        }],
                                        else_body: vec![],
                                    },
                                    Stmt::If {
                                        cond: ge(var("nlg_accum"), var("nlg_threshold")),
                                        then_body: vec![
                                            Stmt::Let {
                                                name: "catch_up_allowed",
                                                expr: ne(
                                                    bit_and(field_expr(&FIELD_NLG_FLAGS), lit_u(4)),
                                                    lit_u(0),
                                                ),
                                            },
                                            Stmt::Assign {
                                                name: "pf_nlg_active",
                                                expr: or(
                                                    var("catch_up_allowed"),
                                                    not(var("pf_nlg_ever_failed")),
                                                ),
                                            },
                                        ],
                                        else_body: vec![
                                            Stmt::Assign {
                                                name: "pf_nlg_active",
                                                expr: Expr::LitBool(false),
                                            },
                                            Stmt::Assign {
                                                name: "pf_nlg_ever_failed",
                                                expr: Expr::LitBool(true),
                                            },
                                        ],
                                    },
                                ],
                                else_body: vec![],
                            },
                        ],
                    }],
                    else_body: vec![],
                },
            ],
        )],
        finiteness: UlFinitenessContract::None {
            rationale: "PremiumFunding NLG only suppresses voluntary lapses and prevents termination; it emits no cash flows.",
        },
    }
}

/// Basic Minimum Monthly Premium (MMP) NLG accumulation within guarantee period.
pub fn basic_nlg_mmp_mechanic() -> KernelMechanic {
    KernelMechanic {
        id: MechanicId::BasicNlgMmp,
        policy_fields: BASIC_NLG_FIELDS,
        aux_tables: &[],
        init_lets: vec![],
        state_vars: vec![
            StateVar {
                name: "basic_nlg_credited",
                ty: Type::Float,
                init: field_expr(&FIELD_BASIC_NLG_CREDITED),
            },
            StateVar {
                name: "basic_nlg_required",
                ty: Type::Float,
                init: field_expr(&FIELD_BASIC_NLG_REQUIRED),
            },
        ],
        phases: vec![(
            CyclePhase::NlgPreCharge,
            vec![
                Stmt::Comment(
                    "2b. Basic NLG (Minimum Monthly Premium) accumulation within guarantee period",
                ),
                Stmt::Var {
                    name: "basic_nlg_protects",
                    ty: Type::Bool,
                    expr: Expr::LitBool(false),
                },
                Stmt::If {
                    cond: and(
                        gt(field_expr(&FIELD_BASIC_NLG_PERIOD_MONTHS), lit_u(0)),
                        le(
                            add(var("dur_month"), lit_u(1)),
                            field_expr(&FIELD_BASIC_NLG_PERIOD_MONTHS),
                        ),
                    ),
                    then_body: vec![
                        Stmt::Assign {
                            name: "basic_nlg_required",
                            expr: add(var("basic_nlg_required"), field_expr(&FIELD_BASIC_NLG_MMP)),
                        },
                        Stmt::Assign {
                            name: "basic_nlg_credited",
                            expr: add(var("basic_nlg_credited"), var("premium_per_unit")),
                        },
                        Stmt::Assign {
                            name: "basic_nlg_protects",
                            expr: ge(
                                sub(
                                    var("basic_nlg_credited"),
                                    add(var("loan_balance"), var("loan_accrued")),
                                ),
                                var("basic_nlg_required"),
                            ),
                        },
                    ],
                    else_body: vec![],
                },
            ],
        )],
        finiteness: UlFinitenessContract::None {
            rationale: "Basic NLG tracks MMP compliance and prevents negative-AV termination; it emits no cash flows.",
        },
    }
}

/// Shadow-account NLG roll-forward and combined post-credit `nlg_active` status.
pub fn shadow_account_nlg_mechanic() -> KernelMechanic {
    KernelMechanic {
        id: MechanicId::ShadowAccountNlg,
        policy_fields: SHADOW_NLG_FIELDS,
        aux_tables: &[],
        init_lets: vec![],
        state_vars: vec![StateVar {
            name: "shadow_av",
            ty: Type::Float,
            init: field_expr(&FIELD_SHADOW_AV),
        }],
        phases: vec![(
            CyclePhase::NlgPostCredit,
            vec![
                Stmt::Comment(
                    "5b. NLG shadow account roll-forward (A2.2) and effective NLG status",
                ),
                Stmt::If {
                    cond: eq(field_expr(&FIELD_HAS_NLG), lit_u(1)),
                    then_body: vec![
                        Stmt::Assign {
                            name: "shadow_av",
                            expr: sub(
                                add(var("shadow_av"), var("premium_per_unit")),
                                var("coi_per_unit"),
                            ),
                        },
                        Stmt::Assign {
                            name: "shadow_av",
                            expr: mul(
                                var("shadow_av"),
                                add(lit_f(1.0), field_expr(&FIELD_SHADOW_RATE_MONTHLY)),
                            ),
                        },
                    ],
                    else_body: vec![],
                },
                Stmt::Let {
                    name: "nlg_active",
                    expr: or(
                        and(
                            eq(field_expr(&FIELD_HAS_NLG), lit_u(1)),
                            gt(var("shadow_av"), lit_f(0.0)),
                        ),
                        and(
                            eq(field_expr(&FIELD_HAS_NLG), lit_u(2)),
                            var("pf_nlg_active"),
                        ),
                    ),
                },
            ],
        )],
        finiteness: UlFinitenessContract::None {
            rationale: "Shadow account NLG only suppresses voluntary lapses and prevents termination; it emits no cash flows.",
        },
    }
}
