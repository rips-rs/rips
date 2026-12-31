//! Death benefit (Option A/B + IRC §7702 corridor), NAAR calculation, distinct
//! COI rate lookup, and `MultiplyBaseRate` NAAR-banded COI multiplier schedule.

use crate::gpu::kernel_ir::{
    Stmt, Type, add, div, eq, field_expr, ge, gt, lit_f, lit_u, lt, max, min, mul, ne, param_f,
    select, sub, table_expr, table_len_expr, var,
};
use crate::gpu::schema::{AuxTableDef, DefaultValue, PolicyFieldDef, ScalarType};

use super::core_loop::FIELD_FACE_AMOUNT;
use super::{CyclePhase, KernelMechanic, MechanicId, UlFinitenessContract};

pub const FIELD_DB_OPTION: PolicyFieldDef = PolicyFieldDef {
    name: "db_option",
    ty: ScalarType::U32,
    default: DefaultValue::U32(0),
    serde_alias: None,
    doc: "Death benefit option: `0` = Level (Option A), `1` = Increasing (Option B).",
};

pub const TABLE_CORRIDOR: AuxTableDef = AuxTableDef {
    name: "corridor_table",
    wgsl_offset: "corridor_offset",
    wgsl_len: "corridor_table_size",
    doc: "Attained-age (in years) IRC §7702 corridor factor schedule.",
};

pub const TABLE_COI: AuxTableDef = AuxTableDef {
    name: "coi_table",
    wgsl_offset: "coi_offset",
    wgsl_len: "coi_table_size",
    doc: "Distinct monthly COI rate by attained age month (empty = fall back to mortality `qx`).",
};

pub const TABLE_BANDED_COI: AuxTableDef = AuxTableDef {
    name: "banded_coi_table",
    wgsl_offset: "banded_coi_offset",
    wgsl_len: "banded_coi_size",
    doc: "Flat `[upper_naar_0, mult_0, ..., 0.0, mult_{k-1}]` `MultiplyBaseRate` NAAR-banded COI schedule.",
};

static DB_CORRIDOR_FIELDS: &[PolicyFieldDef] = &[FIELD_DB_OPTION];
static DB_CORRIDOR_TABLES: &[AuxTableDef] = &[TABLE_CORRIDOR, TABLE_COI];
static BANDED_COI_TABLES: &[AuxTableDef] = &[TABLE_BANDED_COI];

/// Level/Increasing death benefit, attained-age IRC §7702 corridor, discounted
/// NAAR, distinct `coi_table` lookup (fallback `qx`), and COI AV deduction.
pub fn death_benefit_corridor_mechanic() -> KernelMechanic {
    KernelMechanic {
        id: MechanicId::DeathBenefitCorridor,
        policy_fields: DB_CORRIDOR_FIELDS,
        aux_tables: DB_CORRIDOR_TABLES,
        init_lets: vec![Stmt::Let {
            name: "one_plus_coi_disc",
            expr: max(
                add(lit_f(1.0), param_f("coi_discount_rate_monthly")),
                lit_f(1e-6),
            ),
        }],
        state_vars: vec![],
        phases: vec![
            (
                CyclePhase::DeathBenefitAndNaar,
                vec![
                    Stmt::Comment(
                        "4. Death benefit (Level vs Increasing + attained-age IRC 7702 corridor) & COI (A2.4, A2.5, A4)",
                    ),
                    Stmt::Var {
                        name: "corridor",
                        ty: Type::Float,
                        expr: param_f("corridor_factor"),
                    },
                    Stmt::If {
                        cond: gt(table_len_expr(&TABLE_CORRIDOR), lit_u(0)),
                        then_body: vec![
                            Stmt::Let {
                                name: "corridor_idx",
                                expr: min(
                                    var("age_year"),
                                    sub(table_len_expr(&TABLE_CORRIDOR), lit_u(1)),
                                ),
                            },
                            Stmt::Assign {
                                name: "corridor",
                                expr: table_expr(&TABLE_CORRIDOR, var("corridor_idx")),
                            },
                        ],
                        else_body: vec![],
                    },
                    Stmt::Let {
                        name: "av_pos",
                        expr: max(var("av"), lit_f(0.0)),
                    },
                    Stmt::Let {
                        name: "death_benefit",
                        expr: select(
                            eq(field_expr(&FIELD_DB_OPTION), lit_u(1)),
                            add(field_expr(&FIELD_FACE_AMOUNT), var("av_pos")),
                            max(
                                mul(var("av_pos"), var("corridor")),
                                field_expr(&FIELD_FACE_AMOUNT),
                            ),
                        ),
                    },
                    Stmt::Var {
                        name: "discounted_db",
                        ty: Type::Float,
                        expr: var("death_benefit"),
                    },
                    Stmt::If {
                        cond: ne(param_f("coi_discount_rate_monthly"), lit_f(0.0)),
                        then_body: vec![Stmt::Assign {
                            name: "discounted_db",
                            expr: div(var("death_benefit"), var("one_plus_coi_disc")),
                        }],
                        else_body: vec![],
                    },
                    Stmt::Let {
                        name: "nar",
                        expr: max(sub(var("discounted_db"), var("av_pos")), lit_f(0.0)),
                    },
                ],
            ),
            (
                CyclePhase::CoiLookup,
                vec![
                    Stmt::Comment(
                        "COI rate: uses distinct coi_table when supplied; falls back to mortality qx when empty (A4)",
                    ),
                    Stmt::Var {
                        name: "coi_rate",
                        ty: Type::Float,
                        expr: var("qx"),
                    },
                    Stmt::If {
                        cond: gt(table_len_expr(&TABLE_COI), lit_u(0)),
                        then_body: vec![
                            Stmt::Let {
                                name: "coi_idx",
                                expr: min(
                                    var("age_idx"),
                                    sub(table_len_expr(&TABLE_COI), lit_u(1)),
                                ),
                            },
                            Stmt::Assign {
                                name: "coi_rate",
                                expr: table_expr(&TABLE_COI, var("coi_idx")),
                            },
                        ],
                        else_body: vec![],
                    },
                ],
            ),
            (
                CyclePhase::CoiDeduct,
                vec![
                    Stmt::Let {
                        name: "coi_per_unit",
                        expr: mul(var("coi_rate"), var("nar")),
                    },
                    Stmt::Assign {
                        name: "av",
                        expr: sub(var("av"), var("coi_per_unit")),
                    },
                ],
            ),
        ],
        finiteness: UlFinitenessContract::None {
            rationale: "Option A/B death benefit and corridor factor are bounded inside MortalityAndMaturity; COI only deducts from AV.",
        },
    }
}

/// `MultiplyBaseRate` NAAR-banded COI multiplier schedule (`[upper_naar, mult]` pairs).
pub fn banded_coi_mechanic() -> KernelMechanic {
    KernelMechanic {
        id: MechanicId::BandedCoi,
        policy_fields: &[],
        aux_tables: BANDED_COI_TABLES,
        init_lets: vec![],
        state_vars: vec![],
        phases: vec![(
            CyclePhase::CoiAdjust,
            vec![
                Stmt::Comment(
                    "MultiplyBaseRate NAAR-banded COI multiplier schedule (`[upper_naar, mult]` pairs)",
                ),
                Stmt::If {
                    cond: ge(table_len_expr(&TABLE_BANDED_COI), lit_u(2)),
                    then_body: vec![
                        Stmt::Let {
                            name: "num_bands",
                            expr: div(table_len_expr(&TABLE_BANDED_COI), lit_u(2)),
                        },
                        Stmt::Var {
                            name: "band_mult",
                            ty: Type::Float,
                            expr: table_expr(
                                &TABLE_BANDED_COI,
                                add(mul(sub(var("num_bands"), lit_u(1)), lit_u(2)), lit_u(1)),
                            ),
                        },
                        Stmt::For {
                            var: "bi",
                            end: sub(var("num_bands"), lit_u(1)),
                            body: vec![Stmt::If {
                                cond: lt(
                                    var("nar"),
                                    table_expr(&TABLE_BANDED_COI, mul(var("bi"), lit_u(2))),
                                ),
                                then_body: vec![
                                    Stmt::Assign {
                                        name: "band_mult",
                                        expr: table_expr(
                                            &TABLE_BANDED_COI,
                                            add(mul(var("bi"), lit_u(2)), lit_u(1)),
                                        ),
                                    },
                                    Stmt::Break,
                                ],
                                else_body: vec![],
                            }],
                        },
                        Stmt::Assign {
                            name: "coi_rate",
                            expr: mul(var("coi_rate"), var("band_mult")),
                        },
                    ],
                    else_body: vec![],
                },
            ],
        )],
        finiteness: UlFinitenessContract::None {
            rationale: "NAAR-banded COI multipliers only scale non-negative COI deductions that reduce AV.",
        },
    }
}
