//! End-of-period mortality decrement (net of policy loan), benefit aggregation,
//! lapse/overloan termination check, and maturity endowment (`MortalityAndMaturity`).

use crate::gpu::kernel_ir::{
    Stmt, Type, add, and, eq, field_expr, gt, le, lit_f, lit_u, max, mul, not, or, sub, var,
};

use super::core_loop::FIELD_REMAINING_MONTHS;
use super::policy_loans::FIELD_LOAN_MODE;
use super::{CyclePhase, KernelMechanic, MechanicId, UlFinitenessContract};

/// EOP mortality claims (net of loan balance + accrued interest), total month
/// benefits, termination evaluation, and maturity endowment on final month.
pub fn mortality_and_maturity_mechanic() -> KernelMechanic {
    KernelMechanic {
        id: MechanicId::MortalityAndMaturity,
        policy_fields: &[],
        aux_tables: &[],
        init_lets: vec![],
        state_vars: vec![],
        phases: vec![
            (
                CyclePhase::Mortality,
                vec![
                    Stmt::Comment("6. EOP Mortality decrement (net of policy loan)"),
                    Stmt::Let {
                        name: "loan_owed_eop",
                        expr: add(var("loan_balance"), var("loan_accrued")),
                    },
                    Stmt::Let {
                        name: "net_death_benefit",
                        expr: max(sub(var("death_benefit"), var("loan_owed_eop")), lit_f(0.0)),
                    },
                    Stmt::Let {
                        name: "death_claims",
                        expr: mul(mul(var("qx"), var("net_death_benefit")), var("inforce")),
                    },
                    Stmt::Assign {
                        name: "inforce",
                        expr: mul(var("inforce"), sub(lit_f(1.0), var("qx"))),
                    },
                ],
            ),
            (
                CyclePhase::TerminationAndMaturity,
                vec![
                    Stmt::Var {
                        name: "benefits",
                        ty: Type::Float,
                        expr: add(
                            add(var("death_claims"), var("lapse_payout")),
                            add(var("overloan_payout"), var("loan_advance_outflow")),
                        ),
                    },
                    Stmt::Let {
                        name: "csv_eop",
                        expr: max(
                            sub(var("av"), mul(max(var("av"), lit_f(0.0)), var("sc_rate"))),
                            lit_f(0.0),
                        ),
                    },
                    Stmt::Let {
                        name: "legacy_overloan",
                        expr: and(
                            eq(field_expr(&FIELD_LOAN_MODE), lit_u(0)),
                            and(
                                gt(var("loan_balance"), lit_f(0.0)),
                                gt(var("loan_balance"), var("csv_eop")),
                            ),
                        ),
                    },
                    Stmt::Let {
                        name: "lapse_protected",
                        expr: or(var("nlg_active"), var("basic_nlg_protects")),
                    },
                    Stmt::Let {
                        name: "terminated",
                        expr: or(
                            var("overloan_terminated"),
                            and(
                                or(le(var("av"), lit_f(0.0)), var("legacy_overloan")),
                                not(var("lapse_protected")),
                            ),
                        ),
                    },
                    Stmt::If {
                        cond: and(
                            and(
                                not(var("terminated")),
                                eq(add(var("m"), lit_u(1)), var("max_months")),
                            ),
                            eq(var("max_months"), field_expr(&FIELD_REMAINING_MONTHS)),
                        ),
                        then_body: vec![Stmt::Assign {
                            name: "benefits",
                            expr: add(
                                var("benefits"),
                                mul(
                                    max(sub(var("av"), var("loan_owed_eop")), lit_f(0.0)),
                                    var("inforce"),
                                ),
                            ),
                        }],
                        else_body: vec![],
                    },
                ],
            ),
        ],
        finiteness: UlFinitenessContract::BoundedCashFlow {
            envelope_description: "EOP mortality claims <= qx * max(DB - loan_owed, 0) * inforce plus final-month maturity endowment <= max(AV - loan_owed, 0) * inforce.",
            preserves_f32_finite: true,
        },
    }
}
