//! Beginning-of-period voluntary lapse decrement and percentage surrender
//! charge schedule (`SurrenderCharge`).

use crate::gpu::kernel_ir::{
    Stmt, Type, add, and, eq, field_expr, gt, lit_f, lit_u, max, min, mul, or, select, sub,
    table_expr, table_len_expr, var,
};
use crate::gpu::schema::AuxTableDef;

use super::nlg::FIELD_HAS_NLG;
use super::{CyclePhase, KernelMechanic, MechanicId, UlFinitenessContract};

pub const TABLE_LAPSE: AuxTableDef = AuxTableDef {
    name: "lapse_table",
    wgsl_offset: "lapse_offset",
    wgsl_len: "lapse_table_size",
    doc: "Monthly lapse rate by policy duration month (empty = no lapses).",
};

pub const TABLE_SURRENDER_CHARGE: AuxTableDef = AuxTableDef {
    name: "surrender_charge_table",
    wgsl_offset: "surrender_charge_offset",
    wgsl_len: "surrender_charge_table_size",
    doc: "Duration-indexed monthly surrender charge rate as a fraction of AV.",
};

static SURRENDER_TABLES: &[AuxTableDef] = &[TABLE_LAPSE, TABLE_SURRENDER_CHARGE];

/// Duration-indexed voluntary lapse + percentage surrender charge lookup and
/// BOP lapse decrement (net of policy loan, suppressed while NLG is active).
pub fn surrender_charge_mechanic() -> KernelMechanic {
    KernelMechanic {
        id: MechanicId::SurrenderCharge,
        policy_fields: &[],
        aux_tables: SURRENDER_TABLES,
        init_lets: vec![],
        state_vars: vec![],
        phases: vec![
            (
                CyclePhase::DecrementLookup,
                vec![
                    Stmt::Var {
                        name: "lapse_rate",
                        ty: Type::Float,
                        expr: lit_f(0.0),
                    },
                    Stmt::If {
                        cond: gt(table_len_expr(&TABLE_LAPSE), lit_u(0)),
                        then_body: vec![
                            Stmt::Let {
                                name: "duration_idx",
                                expr: min(
                                    var("dur_month"),
                                    sub(table_len_expr(&TABLE_LAPSE), lit_u(1)),
                                ),
                            },
                            Stmt::Assign {
                                name: "lapse_rate",
                                expr: table_expr(&TABLE_LAPSE, var("duration_idx")),
                            },
                        ],
                        else_body: vec![],
                    },
                    Stmt::Var {
                        name: "sc_rate",
                        ty: Type::Float,
                        expr: lit_f(0.0),
                    },
                    Stmt::If {
                        cond: gt(table_len_expr(&TABLE_SURRENDER_CHARGE), lit_u(0)),
                        then_body: vec![
                            Stmt::Let {
                                name: "sc_idx",
                                expr: min(
                                    var("dur_month"),
                                    sub(table_len_expr(&TABLE_SURRENDER_CHARGE), lit_u(1)),
                                ),
                            },
                            Stmt::Assign {
                                name: "sc_rate",
                                expr: table_expr(&TABLE_SURRENDER_CHARGE, var("sc_idx")),
                            },
                        ],
                        else_body: vec![],
                    },
                ],
            ),
            (
                CyclePhase::BopLapse,
                vec![
                    Stmt::Comment(
                        "1. BOP Lapse decrement (standard_ul_cycle; suppressed when NLG active)",
                    ),
                    Stmt::Let {
                        name: "av_bop",
                        expr: var("av"),
                    },
                    Stmt::Let {
                        name: "nlg_active_bop",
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
                    Stmt::Let {
                        name: "effective_lapse_rate",
                        expr: select(var("nlg_active_bop"), lit_f(0.0), var("lapse_rate")),
                    },
                    Stmt::Let {
                        name: "surrender_charge_bop",
                        expr: mul(max(var("av_bop"), lit_f(0.0)), var("sc_rate")),
                    },
                    Stmt::Let {
                        name: "csv_bop",
                        expr: max(sub(var("av_bop"), var("surrender_charge_bop")), lit_f(0.0)),
                    },
                    Stmt::Let {
                        name: "loan_owed_bop",
                        expr: add(var("loan_balance"), var("loan_accrued")),
                    },
                    Stmt::Let {
                        name: "net_csv_bop",
                        expr: max(sub(var("csv_bop"), var("loan_owed_bop")), lit_f(0.0)),
                    },
                    Stmt::Let {
                        name: "lapse_payout",
                        expr: mul(
                            mul(var("effective_lapse_rate"), var("net_csv_bop")),
                            var("inforce"),
                        ),
                    },
                    Stmt::Assign {
                        name: "inforce",
                        expr: mul(var("inforce"), sub(lit_f(1.0), var("effective_lapse_rate"))),
                    },
                ],
            ),
        ],
        finiteness: UlFinitenessContract::BoundedCashFlow {
            envelope_description: "BOP lapse payout <= effective_lapse_rate * max(CSV - loan_owed, 0) * inforce.",
            preserves_f32_finite: true,
        },
    }
}
