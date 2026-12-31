//! Shared static IR validator for `gpu::ir`.
//!
//! Enforces:
//! 1. Non-empty [`FinitenessContract`] with `preserves_f32_finite = true`.
//! 2. Finite float literals (`!NaN`, `!inf`).
//! 3. Nonzero-divisor analysis for `Div` and `Mod` (propagating `If` and
//!    `Select` branch guards and [`CallContract::always_nonzero`]).
//! 4. Schema-backed [`Expr::Policy`] field name checks against
//!    [`PolicyFieldCatalog`].
//! 5. [`CallContract`] registration, arity, and finiteness checks on every
//!    [`Expr::Call`].

use std::collections::HashSet;

use super::{
    BinOp, CallContract, CmpOp, Expr, FinitenessContract, IntrinsicContract, IrValidationError,
    LogicOp, PolicyFieldCatalog, Stmt, UnaryOp,
};

/// Context supplied by a product kernel when validating its IR statements.
pub struct ValidationContext<'a> {
    pub policy_fields: Option<&'a PolicyFieldCatalog>,
    pub initial_nonzero: &'a [&'static str],
    pub call_contracts: &'a [CallContract],
    pub intrinsic_contracts: &'a [IntrinsicContract],
}

/// Validate that a mechanic declares a non-empty finiteness envelope with
/// `preserves_f32_finite = true`.
pub fn validate_finiteness_contract(
    owner: &str,
    contract: FinitenessContract,
) -> Result<(), IrValidationError> {
    let FinitenessContract::BoundedCashFlow {
        envelope_description,
        preserves_f32_finite,
    } = contract;
    if envelope_description.trim().is_empty() || !preserves_f32_finite {
        return Err(IrValidationError::new(format!(
            "{owner} must declare a non-empty finiteness contract with preserves_f32_finite = true"
        )));
    }
    Ok(())
}

fn find_call_contract<'a>(name: &str, contracts: &'a [CallContract]) -> Option<&'a CallContract> {
    contracts.iter().find(|c| c.name == name)
}

fn expr_is_nonzero(
    e: &Expr,
    known_nonzero: &HashSet<&str>,
    call_contracts: &[CallContract],
) -> bool {
    match e {
        Expr::LitF(v) => v.is_finite() && *v != 0.0,
        Expr::LitU(v) => *v > 0,
        Expr::Var(name) => known_nonzero.contains(name),
        Expr::Unary(UnaryOp::U32ToFloat, inner) => {
            expr_is_nonzero(inner, known_nonzero, call_contracts)
        }
        Expr::Bin(BinOp::Max, a, b) => {
            matches!(a.as_ref(), Expr::LitF(v) if v.is_finite() && *v > 0.0)
                || matches!(b.as_ref(), Expr::LitF(v) if v.is_finite() && *v > 0.0)
                || matches!(a.as_ref(), Expr::LitU(v) if *v > 0)
                || matches!(b.as_ref(), Expr::LitU(v) if *v > 0)
        }
        Expr::Call { name, .. } => find_call_contract(name, call_contracts)
            .is_some_and(|c| c.preserves_finite && c.always_nonzero),
        _ => false,
    }
}

fn collect_guarded_nonzero(cond: &Expr, out: &mut HashSet<&'static str>) {
    match cond {
        Expr::Logic(LogicOp::And, a, b) => {
            collect_guarded_nonzero(a, out);
            collect_guarded_nonzero(b, out);
        }
        Expr::Cmp(CmpOp::Gt | CmpOp::Ne, lhs, rhs) => {
            if let Expr::Var(name) = lhs.as_ref()
                && (matches!(rhs.as_ref(), Expr::LitF(v) if *v >= 0.0)
                    || matches!(rhs.as_ref(), Expr::LitU(_)))
            {
                out.insert(name);
            }
        }
        _ => {}
    }
}

fn scan_expr(
    e: &Expr,
    known_nonzero: &HashSet<&'static str>,
    ctx: &ValidationContext<'_>,
    violations: &mut Vec<String>,
) {
    match e {
        Expr::LitF(v) => {
            if !v.is_finite() {
                violations.push(format!("contains non-finite float literal {v}"));
            }
        }
        Expr::Policy(field) => {
            if let Some(catalog) = ctx.policy_fields
                && catalog.field_type(field).is_none()
            {
                violations.push(format!("references unknown policy field '{field}'"));
            }
        }
        Expr::Table { index, .. } => scan_expr(index, known_nonzero, ctx, violations),
        Expr::Bin(op, a, b) => {
            scan_expr(a, known_nonzero, ctx, violations);
            scan_expr(b, known_nonzero, ctx, violations);
            if matches!(op, BinOp::Div | BinOp::Mod)
                && !expr_is_nonzero(b, known_nonzero, ctx.call_contracts)
            {
                violations.push(format!(
                    "performs {op:?} with unguarded potentially-zero denominator"
                ));
            }
        }
        Expr::Cmp(_, a, b) | Expr::Logic(_, a, b) => {
            scan_expr(a, known_nonzero, ctx, violations);
            scan_expr(b, known_nonzero, ctx, violations);
        }
        Expr::Unary(_, a) => scan_expr(a, known_nonzero, ctx, violations),
        Expr::Vec2(a, b) => {
            scan_expr(a, known_nonzero, ctx, violations);
            scan_expr(b, known_nonzero, ctx, violations);
        }
        Expr::ArrayGet { idx, .. } => scan_expr(idx, known_nonzero, ctx, violations),
        Expr::Clamp { val, lo, hi } => {
            scan_expr(val, known_nonzero, ctx, violations);
            scan_expr(lo, known_nonzero, ctx, violations);
            scan_expr(hi, known_nonzero, ctx, violations);
        }
        Expr::Select {
            cond,
            if_true,
            if_false,
        } => {
            scan_expr(cond, known_nonzero, ctx, violations);
            let mut true_nz = known_nonzero.clone();
            collect_guarded_nonzero(cond, &mut true_nz);
            scan_expr(if_true, &true_nz, ctx, violations);
            scan_expr(if_false, known_nonzero, ctx, violations);
        }
        Expr::Call { name, args } => {
            for arg in args {
                scan_expr(arg, known_nonzero, ctx, violations);
            }
            match find_call_contract(name, ctx.call_contracts) {
                None => violations.push(format!("invokes undeclared call '{name}'")),
                Some(contract) => {
                    if args.len() != contract.arg_count {
                        violations.push(format!(
                            "call '{name}' expects {} args, got {}",
                            contract.arg_count,
                            args.len()
                        ));
                    }
                    if !contract.preserves_finite {
                        violations.push(format!(
                            "call '{name}' does not satisfy preserves_finite = true"
                        ));
                    }
                }
            }
        }
        Expr::LitU(_)
        | Expr::LitBool(_)
        | Expr::Var(_)
        | Expr::ConstF(_)
        | Expr::ConstU(_)
        | Expr::Param(_)
        | Expr::ScenarioRate
        | Expr::TableLen { .. } => {}
    }
}

fn scan_stmts(
    stmts: &[Stmt],
    known_nonzero: &mut HashSet<&'static str>,
    ctx: &ValidationContext<'_>,
    violations: &mut Vec<String>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Let { name, expr }
            | Stmt::Var { name, expr, .. }
            | Stmt::Assign { name, expr } => {
                scan_expr(expr, known_nonzero, ctx, violations);
                if expr_is_nonzero(expr, known_nonzero, ctx.call_contracts) {
                    known_nonzero.insert(name);
                } else {
                    known_nonzero.remove(name);
                }
            }
            Stmt::ArrayAssign { idx, expr, .. } => {
                scan_expr(idx, known_nonzero, ctx, violations);
                scan_expr(expr, known_nonzero, ctx, violations);
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                scan_expr(cond, known_nonzero, ctx, violations);
                let mut then_nz = known_nonzero.clone();
                collect_guarded_nonzero(cond, &mut then_nz);
                scan_stmts(then_body, &mut then_nz, ctx, violations);
                let mut else_nz = known_nonzero.clone();
                scan_stmts(else_body, &mut else_nz, ctx, violations);
                known_nonzero.retain(|k| then_nz.contains(k) && else_nz.contains(k));
            }
            Stmt::For { end, body, .. } => {
                scan_expr(end, known_nonzero, ctx, violations);
                let mut body_nz = known_nonzero.clone();
                scan_stmts(body, &mut body_nz, ctx, violations);
                known_nonzero.retain(|k| body_nz.contains(k));
            }
            Stmt::Block(body) => {
                let mut block_nz = known_nonzero.clone();
                scan_stmts(body, &mut block_nz, ctx, violations);
                known_nonzero.retain(|k| block_nz.contains(k));
            }
            Stmt::Intrinsic { name, args } => {
                for arg in args {
                    scan_expr(arg, known_nonzero, ctx, violations);
                }
                match ctx.intrinsic_contracts.iter().find(|c| c.name == *name) {
                    None => violations.push(format!("invokes undeclared intrinsic '{name}'")),
                    Some(contract) => {
                        if args.len() != contract.arg_count {
                            violations.push(format!(
                                "intrinsic '{name}' expects {} args, got {}",
                                contract.arg_count,
                                args.len()
                            ));
                        }
                        if !contract.preserves_finite {
                            violations.push(format!(
                                "intrinsic '{name}' does not satisfy preserves_finite = true"
                            ));
                        }
                    }
                }
            }
            Stmt::EmitNcf { ncf } | Stmt::Return(ncf) => {
                scan_expr(ncf, known_nonzero, ctx, violations);
            }
            Stmt::Comment(_) | Stmt::Break | Stmt::Terminate => {}
        }
    }
}

/// Statically validate a sequence of IR statements against finiteness,
/// nonzero-divisor, schema policy-field, and call-contract invariants.
pub fn validate_stmts(
    owner: &str,
    stmts: &[Stmt],
    ctx: &ValidationContext<'_>,
) -> Result<(), IrValidationError> {
    validate_finiteness_groups(owner, &[], &[], &[stmts], ctx)
}

/// Statically validate `init_lets`, state-variable initializers, and ordered
/// phase statement slices while threading statically-known-nonzero variables
/// across them.
pub fn validate_finiteness_groups(
    owner: &str,
    init_lets: &[Stmt],
    state_inits: &[(&'static str, &Expr)],
    phase_groups: &[&[Stmt]],
    ctx: &ValidationContext<'_>,
) -> Result<(), IrValidationError> {
    let mut known_nonzero: HashSet<&'static str> = ctx.initial_nonzero.iter().copied().collect();
    let mut violations = Vec::new();
    scan_stmts(init_lets, &mut known_nonzero, ctx, &mut violations);
    for &(name, init) in state_inits {
        scan_expr(init, &known_nonzero, ctx, &mut violations);
        if expr_is_nonzero(init, &known_nonzero, ctx.call_contracts) {
            known_nonzero.insert(name);
        } else {
            known_nonzero.remove(name);
        }
    }
    for stmts in phase_groups {
        scan_stmts(stmts, &mut known_nonzero, ctx, &mut violations);
    }
    if !violations.is_empty() {
        return Err(IrValidationError::new(format!(
            "{owner} violates static finiteness invariants: {}",
            violations.join("; ")
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::ir::builders::*;
    use crate::gpu::schema::IUL_GPU_POLICY_LAYOUT;

    fn iul_catalog() -> PolicyFieldCatalog {
        PolicyFieldCatalog::from_gpu_struct(&IUL_GPU_POLICY_LAYOUT)
    }

    #[test]
    fn rejects_unknown_policy_field_against_schema() {
        let catalog = iul_catalog();
        let ctx = ValidationContext {
            policy_fields: Some(&catalog),
            initial_nonzero: &[],
            call_contracts: &[],
            intrinsic_contracts: &[],
        };
        let stmts = vec![Stmt::Let {
            name: "x",
            expr: pol("does_not_exist"),
        }];
        let err = validate_stmts("test", &stmts, &ctx).expect_err("must reject unknown field");
        assert!(
            err.message
                .contains("unknown policy field 'does_not_exist'")
        );
    }

    #[test]
    fn rejects_non_finite_literal_and_unguarded_div() {
        let catalog = iul_catalog();
        let ctx = ValidationContext {
            policy_fields: Some(&catalog),
            initial_nonzero: &[],
            call_contracts: &[],
            intrinsic_contracts: &[],
        };
        let nan_stmts = vec![Stmt::Let {
            name: "x",
            expr: lit_f(f64::NAN),
        }];
        assert!(validate_stmts("test", &nan_stmts, &ctx).is_err());

        let unguarded = vec![Stmt::Let {
            name: "q",
            expr: div(lit_f(1.0), var("denom")),
        }];
        assert!(validate_stmts("test", &unguarded, &ctx).is_err());

        let guarded = vec![Stmt::Let {
            name: "q",
            expr: select_e(
                gt(var("denom"), lit_f(0.0)),
                div(lit_f(1.0), var("denom")),
                lit_f(0.0),
            ),
        }];
        assert!(validate_stmts("test", &guarded, &ctx).is_ok());
    }

    #[test]
    fn enforces_call_contract_registration_arity_and_finiteness() {
        let catalog = iul_catalog();
        let contracts = [
            CallContract {
                name: "sc_rate",
                arg_count: 1,
                preserves_finite: true,
                always_nonzero: false,
            },
            CallContract {
                name: "pos_scale",
                arg_count: 1,
                preserves_finite: true,
                always_nonzero: true,
            },
            CallContract {
                name: "unsafe_op",
                arg_count: 1,
                preserves_finite: false,
                always_nonzero: false,
            },
        ];
        let ctx = ValidationContext {
            policy_fields: Some(&catalog),
            initial_nonzero: &[],
            call_contracts: &contracts,
            intrinsic_contracts: &[],
        };

        // Undeclared call rejected.
        let undeclared = vec![Stmt::Let {
            name: "a",
            expr: call("mystery", vec![lit_f(1.0)]),
        }];
        assert!(validate_stmts("test", &undeclared, &ctx).is_err());

        // Wrong arity rejected.
        let wrong_arity = vec![Stmt::Let {
            name: "b",
            expr: call("sc_rate", vec![lit_u(1), lit_u(2)]),
        }];
        assert!(validate_stmts("test", &wrong_arity, &ctx).is_err());

        // Non-finite call contract rejected.
        let unsafe_call = vec![Stmt::Let {
            name: "c",
            expr: call("unsafe_op", vec![lit_f(1.0)]),
        }];
        assert!(validate_stmts("test", &unsafe_call, &ctx).is_err());

        // always_nonzero call contract satisfies divisor check.
        let nonzero_div = vec![Stmt::Let {
            name: "d",
            expr: div(lit_f(1.0), call("pos_scale", vec![pol("face_amount")])),
        }];
        assert!(validate_stmts("test", &nonzero_div, &ctx).is_ok());
    }

    #[test]
    fn enforces_intrinsic_contract_registration_arity_and_finiteness() {
        let catalog = iul_catalog();
        let intrinsics = [
            IntrinsicContract::finite("safe_step", 1),
            IntrinsicContract {
                name: "unsafe_step",
                arg_count: 1,
                preserves_finite: false,
            },
        ];
        let ctx = ValidationContext {
            policy_fields: Some(&catalog),
            initial_nonzero: &[],
            call_contracts: &[],
            intrinsic_contracts: &intrinsics,
        };

        assert!(validate_stmts("test", &[intrinsic("unknown", vec![])], &ctx).is_err());
        assert!(validate_stmts("test", &[intrinsic("safe_step", vec![])], &ctx).is_err());
        assert!(
            validate_stmts("test", &[intrinsic("unsafe_step", vec![lit_f(1.0)])], &ctx).is_err()
        );
        assert!(validate_stmts("test", &[intrinsic("safe_step", vec![lit_f(1.0)])], &ctx).is_ok());
    }
}
