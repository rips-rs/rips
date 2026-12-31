//! Crediting spread, guaranteed minimum floor, and monthly AV interest
//! crediting (`CreditingFloorSpread`).

use crate::gpu::kernel_ir::{Expr, Stmt, add, field_expr, gt, lit_f, max, mul, select, sub, var};
use crate::gpu::schema::{DefaultValue, PolicyFieldDef, ScalarType};

use super::{CyclePhase, KernelMechanic, MechanicId, UlFinitenessContract};

pub const FIELD_GUARANTEED_RATE_MONTHLY: PolicyFieldDef = PolicyFieldDef {
    name: "guaranteed_rate_monthly",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Monthly guaranteed minimum crediting rate floor (`0.0` = no floor applied).",
};

pub const FIELD_CREDITING_SPREAD_MONTHLY: PolicyFieldDef = PolicyFieldDef {
    name: "crediting_spread_monthly",
    ty: ScalarType::Float,
    default: DefaultValue::F64(0.0),
    serde_alias: None,
    doc: "Monthly crediting spread subtracted from scenario rate before floor.",
};

static CREDITING_FIELDS: &[PolicyFieldDef] = &[
    FIELD_GUARANTEED_RATE_MONTHLY,
    FIELD_CREDITING_SPREAD_MONTHLY,
];

/// Resolves the month's net credited rate (`scenario - spread`, floored at
/// `guaranteed_rate_monthly` when positive) and credits non-negative interest
/// to `av` (`PolicyState::credit_interest`).
pub fn crediting_floor_spread_mechanic() -> KernelMechanic {
    KernelMechanic {
        id: MechanicId::CreditingFloorSpread,
        policy_fields: CREDITING_FIELDS,
        aux_tables: &[],
        init_lets: vec![],
        state_vars: vec![],
        phases: vec![
            (
                CyclePhase::CreditingRateResolve,
                vec![
                    Stmt::Let {
                        name: "raw_credited_rate",
                        expr: Expr::ScenarioRate,
                    },
                    Stmt::Let {
                        name: "net_credited_rate",
                        expr: sub(
                            var("raw_credited_rate"),
                            field_expr(&FIELD_CREDITING_SPREAD_MONTHLY),
                        ),
                    },
                    Stmt::Let {
                        name: "credited_rate",
                        expr: select(
                            gt(field_expr(&FIELD_GUARANTEED_RATE_MONTHLY), lit_f(0.0)),
                            max(
                                var("net_credited_rate"),
                                field_expr(&FIELD_GUARANTEED_RATE_MONTHLY),
                            ),
                            var("net_credited_rate"),
                        ),
                    },
                ],
            ),
            (
                CyclePhase::CreditInterest,
                vec![
                    Stmt::Comment(
                        "5. Interest credit (matches PolicyState::credit_interest: max(av * r, 0))",
                    ),
                    Stmt::Assign {
                        name: "av",
                        expr: add(
                            var("av"),
                            max(mul(var("av"), var("credited_rate")), lit_f(0.0)),
                        ),
                    },
                ],
            ),
        ],
        finiteness: UlFinitenessContract::BoundedCashFlow {
            envelope_description: "Monthly AV interest credit is max(av * credited_rate, 0) with finite scenario rate, spread, and guaranteed floor.",
            preserves_f32_finite: true,
        },
    }
}
