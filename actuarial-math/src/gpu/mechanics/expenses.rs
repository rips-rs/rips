//! Structured duration-indexed expense charges (`StructuredExpenses`):
//! percent-of-AV, flat per-policy, per-$1,000 face, and percent-of-premium load
//! with anniversary-preserving wrap-around.

use crate::gpu::kernel_ir::{
    Stmt, Type, add, div, field_expr, ge, gt, lit_f, lit_u, lt, max, mul, param_f, select, sub,
    table_expr, table_len_expr, var,
};
use crate::gpu::schema::{AuxTableDef, DefaultValue, PolicyFieldDef, ScalarType};

use super::core_loop::FIELD_FACE_AMOUNT;
use super::{CyclePhase, KernelMechanic, MechanicId, UlFinitenessContract};

pub const FIELD_EXPENSE_PER_POLICY_MONTHLY: PolicyFieldDef = PolicyFieldDef {
    name: "expense_per_policy_monthly",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Per-policy flat monthly expense charge in dollars (`spec/gpu-kernel-parity` A2.6).",
};

pub const FIELD_EXPENSE_PER_UNIT_MONTHLY: PolicyFieldDef = PolicyFieldDef {
    name: "expense_per_unit_monthly",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Per-unit monthly expense charge (dollars per $1,000 of face amount; A2.6).",
};

pub const FIELD_PREMIUM_LOAD_PCT: PolicyFieldDef = PolicyFieldDef {
    name: "premium_load_pct",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Premium load percentage deducted from AV on each gross premium (`0.0..=1.0`).",
};

pub const TABLE_CHARGE_PER_POLICY: AuxTableDef = AuxTableDef {
    name: "charge_per_policy_table",
    wgsl_offset: "charge_per_policy_offset",
    wgsl_len: "charge_per_policy_size",
    doc: "Duration-indexed flat per-policy charge schedule (12 entries/year, last 12 repeat).",
};

pub const TABLE_CHARGE_PER_UNIT: AuxTableDef = AuxTableDef {
    name: "charge_per_unit_table",
    wgsl_offset: "charge_per_unit_offset",
    wgsl_len: "charge_per_unit_size",
    doc: "Duration-indexed per-$1,000 face-amount charge schedule (12 entries/year, last 12 repeat).",
};

pub const TABLE_PREMIUM_LOAD: AuxTableDef = AuxTableDef {
    name: "premium_load_table",
    wgsl_offset: "premium_load_offset",
    wgsl_len: "premium_load_size",
    doc: "Duration-indexed percent-of-premium load schedule (`0.0..=1.0`, 12 entries/year).",
};

pub const TABLE_EXPENSE_RATE_AV: AuxTableDef = AuxTableDef {
    name: "expense_rate_av_table",
    wgsl_offset: "expense_av_offset",
    wgsl_len: "expense_av_size",
    doc: "Duration-indexed percent-of-AV expense rate schedule (12 entries/year).",
};

static EXPENSE_FIELDS: &[PolicyFieldDef] = &[
    FIELD_EXPENSE_PER_POLICY_MONTHLY,
    FIELD_EXPENSE_PER_UNIT_MONTHLY,
    FIELD_PREMIUM_LOAD_PCT,
];

static EXPENSE_TABLES: &[AuxTableDef] = &[
    TABLE_CHARGE_PER_POLICY,
    TABLE_CHARGE_PER_UNIT,
    TABLE_PREMIUM_LOAD,
    TABLE_EXPENSE_RATE_AV,
];

/// Emit a duration-indexed charge table lookup with anniversary-preserving wrap.
///
/// When the table is non-empty, `dur_month < len` indexes directly; past the end
/// of the schedule (`dur_month >= len`), if `len >= 12` it wraps into the final
/// 12 entries (`(len - 12) + (dur_month % 12)`) so annual-frequency anniversary
/// charges continue firing on every policy anniversary forever.
fn charge_table_lookup(
    target_var: &'static str,
    table: &AuxTableDef,
    idx_var: &'static str,
) -> Stmt {
    let len_expr = table_len_expr(table);
    Stmt::If {
        cond: gt(len_expr.clone(), lit_u(0)),
        then_body: vec![
            Stmt::Let {
                name: idx_var,
                expr: select(
                    lt(var("dur_month"), len_expr.clone()),
                    var("dur_month"),
                    select(
                        ge(len_expr.clone(), lit_u(12)),
                        add(
                            sub(max(len_expr.clone(), lit_u(12)), lit_u(12)),
                            var("dur_mod_12"),
                        ),
                        sub(len_expr, lit_u(1)),
                    ),
                ),
            },
            Stmt::Assign {
                name: target_var,
                expr: table_expr(table, var(idx_var)),
            },
        ],
        else_body: vec![],
    }
}

/// Applies net premium (`+premium_per_unit`) and deducts structured monthly /
/// annual-anniversary expense charges from `av`.
pub fn structured_expenses_mechanic() -> KernelMechanic {
    KernelMechanic {
        id: MechanicId::StructuredExpenses,
        policy_fields: EXPENSE_FIELDS,
        aux_tables: EXPENSE_TABLES,
        init_lets: vec![Stmt::Let {
            name: "face_per_thousand",
            expr: div(field_expr(&FIELD_FACE_AMOUNT), lit_f(1000.0)),
        }],
        state_vars: vec![],
        phases: vec![(
            CyclePhase::Expenses,
            vec![
                Stmt::Comment(
                    "3. Structured expense charges: duration-indexed schedules + annual anniversary timing (fallback to scalars)",
                ),
                Stmt::Var {
                    name: "av_charge_rate",
                    ty: Type::Float,
                    expr: param_f("expense_rate_monthly"),
                },
                charge_table_lookup("av_charge_rate", &TABLE_EXPENSE_RATE_AV, "exp_av_idx"),
                Stmt::Var {
                    name: "per_policy_charge",
                    ty: Type::Float,
                    expr: field_expr(&FIELD_EXPENSE_PER_POLICY_MONTHLY),
                },
                charge_table_lookup("per_policy_charge", &TABLE_CHARGE_PER_POLICY, "exp_pol_idx"),
                Stmt::Var {
                    name: "per_unit_charge",
                    ty: Type::Float,
                    expr: field_expr(&FIELD_EXPENSE_PER_UNIT_MONTHLY),
                },
                charge_table_lookup("per_unit_charge", &TABLE_CHARGE_PER_UNIT, "exp_unit_idx"),
                Stmt::Var {
                    name: "prem_load_rate",
                    ty: Type::Float,
                    expr: field_expr(&FIELD_PREMIUM_LOAD_PCT),
                },
                charge_table_lookup("prem_load_rate", &TABLE_PREMIUM_LOAD, "exp_prem_idx"),
                Stmt::Let {
                    name: "expense_per_unit",
                    expr: add(
                        add(
                            add(
                                mul(max(var("av_bop"), lit_f(0.0)), var("av_charge_rate")),
                                var("per_policy_charge"),
                            ),
                            mul(var("per_unit_charge"), var("face_per_thousand")),
                        ),
                        mul(var("premium_per_unit"), var("prem_load_rate")),
                    ),
                },
                Stmt::Assign {
                    name: "av",
                    expr: sub(
                        add(var("av"), var("premium_per_unit")),
                        var("expense_per_unit"),
                    ),
                },
            ],
        )],
        finiteness: UlFinitenessContract::BoundedCashFlow {
            envelope_description: "Applies net premium (+premium_per_unit) minus finite non-negative monthly/anniversary charges to AV.",
            preserves_f32_finite: true,
        },
    }
}
