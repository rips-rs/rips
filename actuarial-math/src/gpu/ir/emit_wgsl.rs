//! Shared WGSL emitter for `gpu::ir`.

use std::fmt::Write as _;

use super::{
    ArithMode, BinOp, CmpOp, DualStmtHooks, DualTypeEnv, Expr, HelperFn, IrType, LogicOp, Stmt,
    UnaryOp, fmt_f,
};

/// Product-specific WGSL emission hooks for calls, table/param lookups, NCF accumulation, and early termination.
pub trait WgslEmitHooks {
    fn emit_call(&self, name: &str, args: &[String]) -> String;
    fn emit_call_mode(&self, name: &str, args: &[String], _mode: ArithMode) -> String {
        self.emit_call(name, args)
    }
    fn emit_ncf(&self, out: &mut String, pad: &str, ncf_expr: &str);
    fn emit_terminate(&self, out: &mut String, pad: &str);
    fn emit_policy(&self, field: &str, mode: ArithMode, is_float: bool) -> String {
        match (mode, is_float) {
            (ArithMode::Dual, true) => format!("d_const(policy.{field})"),
            _ => format!("policy.{field}"),
        }
    }
    fn emit_param(&self, name: &str) -> String {
        format!("params.{name}")
    }
    fn emit_scenario_rate(&self) -> String {
        panic!("WGSL ScenarioRate hook not implemented")
    }
    fn emit_table(&self, name: &str, index: &str) -> String {
        format!("{name}[{index}]")
    }
    fn emit_table_len(&self, _table_name: &str, wgsl_param: &str) -> String {
        format!("params.{wgsl_param}")
    }
    fn emit_intrinsic(
        &self,
        _out: &mut String,
        _pad: &str,
        name: &str,
        _raw_args: &[Expr],
        _rendered: &[String],
        _mode: ArithMode,
    ) {
        panic!("unhandled WGSL intrinsic '{name}'")
    }
}

pub fn wgsl_type_for_mode(ty: IrType, mode: ArithMode) -> &'static str {
    match (ty, mode) {
        (IrType::Float, ArithMode::Primal) => "f32",
        (IrType::Float, ArithMode::Dual) => "vec4<f32>",
        (IrType::U32, _) => "u32",
        (IrType::Bool, _) => "bool",
        (IrType::Vec2, ArithMode::Primal) => "vec2<f32>",
        (IrType::Vec2, ArithMode::Dual) => panic!("Vec2 is not supported in WGSL Dual mode"),
    }
}

fn wgsl_type(ty: IrType) -> &'static str {
    wgsl_type_for_mode(ty, ArithMode::Primal)
}

fn cmp_sym(op: CmpOp) -> &'static str {
    match op {
        CmpOp::Lt => "<",
        CmpOp::Le => "<=",
        CmpOp::Gt => ">",
        CmpOp::Ge => ">=",
        CmpOp::Eq => "==",
        CmpOp::Ne => "!=",
    }
}

fn logic_sym(op: LogicOp) -> &'static str {
    match op {
        LogicOp::And => "&&",
        LogicOp::Or => "||",
    }
}

/// Emit a single-source [`HelperFn`] in WGSL (`f32`).
pub fn emit_wgsl_helper_fn(out: &mut String, h: &HelperFn, hooks: &dyn WgslEmitHooks) {
    let params: Vec<String> = h
        .params
        .iter()
        .map(|(n, ty)| format!("{n}: {}", wgsl_type(*ty)))
        .collect();
    writeln!(
        out,
        "fn {}({}) -> {} {{",
        h.name_wgsl,
        params.join(", "),
        wgsl_type(h.ret_ty)
    )
    .unwrap();
    emit_wgsl_stmts(out, &h.body, 4, hooks);
    out.push_str("}\n\n");
}

/// Emit a single WGSL expression.
pub fn emit_wgsl_expr(e: &Expr, hooks: &dyn WgslEmitHooks) -> String {
    match e {
        Expr::LitF(v) => fmt_f(*v),
        Expr::LitU(v) => format!("{v}u"),
        Expr::LitBool(b) => b.to_string(),
        Expr::ConstF(name) | Expr::ConstU(name) => (*name).to_string(),
        Expr::Var(n) => (*n).to_string(),
        Expr::Policy(f) => hooks.emit_policy(f, ArithMode::Primal, true),
        Expr::Param(f) => hooks.emit_param(f),
        Expr::ScenarioRate => hooks.emit_scenario_rate(),
        Expr::Table { name, index } => {
            let idx = emit_wgsl_expr(index, hooks);
            hooks.emit_table(name, &idx)
        }
        Expr::TableLen {
            table_name,
            wgsl_param,
        } => hooks.emit_table_len(table_name, wgsl_param),
        Expr::Bin(op, a, b) => {
            let l = emit_wgsl_expr(a, hooks);
            let r = emit_wgsl_expr(b, hooks);
            match op {
                BinOp::Add => format!("({l} + {r})"),
                BinOp::Sub => format!("({l} - {r})"),
                BinOp::Mul => format!("({l} * {r})"),
                BinOp::Div => format!("({l} / {r})"),
                BinOp::Mod => format!("({l} % {r})"),
                BinOp::Max => format!("max({l}, {r})"),
                BinOp::Min => format!("min({l}, {r})"),
                BinOp::Pow => format!("pow({l}, {r})"),
                BinOp::BitAnd => format!("({l} & {r})"),
                BinOp::BitOr => format!("({l} | {r})"),
                BinOp::Shl => format!("({l} << {r})"),
                BinOp::Shr => format!("({l} >> {r})"),
            }
        }
        Expr::Cmp(op, a, b) => format!(
            "({} {} {})",
            emit_wgsl_expr(a, hooks),
            cmp_sym(*op),
            emit_wgsl_expr(b, hooks)
        ),
        Expr::Logic(op, a, b) => format!(
            "({} {} {})",
            emit_wgsl_expr(a, hooks),
            logic_sym(*op),
            emit_wgsl_expr(b, hooks)
        ),
        Expr::Unary(UnaryOp::Not, a) => format!("!({})", emit_wgsl_expr(a, hooks)),
        Expr::Unary(UnaryOp::Neg, a) => format!("(-({}))", emit_wgsl_expr(a, hooks)),
        Expr::Unary(UnaryOp::Abs, a) => format!("abs({})", emit_wgsl_expr(a, hooks)),
        Expr::Unary(UnaryOp::Exp, a) => format!("exp({})", emit_wgsl_expr(a, hooks)),
        Expr::Unary(UnaryOp::Ln, a) => format!("log({})", emit_wgsl_expr(a, hooks)),
        Expr::Unary(UnaryOp::Sqrt, a) => format!("sqrt({})", emit_wgsl_expr(a, hooks)),
        Expr::Unary(UnaryOp::Field0, a) => format!("({}).x", emit_wgsl_expr(a, hooks)),
        Expr::Unary(UnaryOp::Field1, a) => format!("({}).y", emit_wgsl_expr(a, hooks)),
        Expr::Unary(UnaryOp::U32ToFloat, x) => format!("f32({})", emit_wgsl_expr(x, hooks)),
        Expr::Vec2(a, b) => format!(
            "vec2<f32>({}, {})",
            emit_wgsl_expr(a, hooks),
            emit_wgsl_expr(b, hooks)
        ),
        Expr::Select {
            cond,
            if_true,
            if_false,
        } => format!(
            "select({}, {}, {})",
            emit_wgsl_expr(if_false, hooks),
            emit_wgsl_expr(if_true, hooks),
            emit_wgsl_expr(cond, hooks)
        ),
        Expr::Clamp { val, lo, hi } => format!(
            "clamp({}, {}, {})",
            emit_wgsl_expr(val, hooks),
            emit_wgsl_expr(lo, hooks),
            emit_wgsl_expr(hi, hooks)
        ),
        Expr::ArrayGet { array, idx } => format!("{array}[{}]", emit_wgsl_expr(idx, hooks)),
        Expr::Call { name, args } => {
            let rendered: Vec<String> = args.iter().map(|a| emit_wgsl_expr(a, hooks)).collect();
            hooks.emit_call_mode(name, &rendered, ArithMode::Primal)
        }
    }
}

/// Emit a sequence of WGSL statements with the given space indentation.
pub fn emit_wgsl_stmts(out: &mut String, stmts: &[Stmt], indent: usize, hooks: &dyn WgslEmitHooks) {
    let pad = " ".repeat(indent);
    for stmt in stmts {
        match stmt {
            Stmt::Comment(c) => writeln!(out, "{pad}// {c}").unwrap(),
            Stmt::Let { name, expr } => {
                writeln!(out, "{pad}let {name} = {};", emit_wgsl_expr(expr, hooks)).unwrap();
            }
            Stmt::Var { name, ty, expr } => {
                writeln!(
                    out,
                    "{pad}var {name}: {} = {};",
                    wgsl_type(*ty),
                    emit_wgsl_expr(expr, hooks)
                )
                .unwrap();
            }
            Stmt::Assign { name, expr } => {
                writeln!(out, "{pad}{name} = {};", emit_wgsl_expr(expr, hooks)).unwrap();
            }
            Stmt::ArrayAssign { array, idx, expr } => {
                writeln!(
                    out,
                    "{pad}{array}[{}] = {};",
                    emit_wgsl_expr(idx, hooks),
                    emit_wgsl_expr(expr, hooks)
                )
                .unwrap();
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                writeln!(out, "{pad}if ({}) {{", emit_wgsl_expr(cond, hooks)).unwrap();
                emit_wgsl_stmts(out, then_body, indent + 4, hooks);
                if else_body.is_empty() {
                    writeln!(out, "{pad}}}").unwrap();
                } else {
                    writeln!(out, "{pad}}} else {{").unwrap();
                    emit_wgsl_stmts(out, else_body, indent + 4, hooks);
                    writeln!(out, "{pad}}}").unwrap();
                }
            }
            Stmt::For { var, end, body } => {
                writeln!(
                    out,
                    "{pad}for (var {var}: u32 = 0u; {var} < {}; {var} = {var} + 1u) {{",
                    emit_wgsl_expr(end, hooks)
                )
                .unwrap();
                emit_wgsl_stmts(out, body, indent + 4, hooks);
                writeln!(out, "{pad}}}").unwrap();
            }
            Stmt::Break => writeln!(out, "{pad}break;").unwrap(),
            Stmt::Block(body) => {
                writeln!(out, "{pad}{{").unwrap();
                emit_wgsl_stmts(out, body, indent + 4, hooks);
                writeln!(out, "{pad}}}").unwrap();
            }
            Stmt::Return(expr) => {
                writeln!(out, "{pad}return {};", emit_wgsl_expr(expr, hooks)).unwrap();
            }
            Stmt::Intrinsic { name, args } => {
                let rendered: Vec<String> = args.iter().map(|a| emit_wgsl_expr(a, hooks)).collect();
                hooks.emit_intrinsic(out, &pad, name, args, &rendered, ArithMode::Primal);
            }
            Stmt::EmitNcf { ncf } => {
                let rendered = emit_wgsl_expr(ncf, hooks);
                hooks.emit_ncf(out, &pad, &rendered);
            }
            Stmt::Terminate => hooks.emit_terminate(out, &pad),
        }
    }
}

/// Emit a single WGSL expression in forward-mode AD [`ArithMode::Dual`] (`vec4<f32>`).
pub fn emit_wgsl_dual_expr(e: &Expr, env: &dyn DualTypeEnv, hooks: &dyn WgslEmitHooks) -> String {
    match e {
        Expr::LitF(v) => format!("d_const({})", fmt_f(*v)),
        Expr::LitU(v) => format!("{v}u"),
        Expr::LitBool(b) => b.to_string(),
        Expr::ConstF(name) => format!("d_const({name})"),
        Expr::ConstU(name) => (*name).to_string(),
        Expr::Var(n) => (*n).to_string(),
        Expr::Policy(f) => hooks.emit_policy(f, ArithMode::Dual, env.expr_type(e) == IrType::Float),
        Expr::Param(f) => {
            let raw = hooks.emit_param(f);
            if env.expr_type(e) == IrType::Float {
                format!("d_const({raw})")
            } else {
                raw
            }
        }
        Expr::ScenarioRate => hooks.emit_scenario_rate(),
        Expr::Table { name, index } => {
            let idx = emit_wgsl_dual_expr(index, env, hooks);
            format!("d_const({})", hooks.emit_table(name, &idx))
        }
        Expr::TableLen {
            table_name,
            wgsl_param,
        } => hooks.emit_table_len(table_name, wgsl_param),
        Expr::Bin(op, a, b) => {
            let l = emit_wgsl_dual_expr(a, env, hooks);
            let r = emit_wgsl_dual_expr(b, env, hooks);
            if env.expr_type(a) == IrType::Float {
                match op {
                    BinOp::Add => format!("({l} + {r})"),
                    BinOp::Sub => format!("({l} - {r})"),
                    BinOp::Mul => format!("d_mul({l}, {r})"),
                    BinOp::Div => format!("d_div({l}, {r})"),
                    BinOp::Max => format!("d_max({l}, {r})"),
                    BinOp::Min => format!("d_min({l}, {r})"),
                    BinOp::Mod
                    | BinOp::BitAnd
                    | BinOp::BitOr
                    | BinOp::Shl
                    | BinOp::Shr
                    | BinOp::Pow => {
                        panic!("unsupported Dual Float WGSL binop {op:?}")
                    }
                }
            } else {
                match op {
                    BinOp::Add => format!("({l} + {r})"),
                    BinOp::Sub => format!("({l} - {r})"),
                    BinOp::Mul => format!("({l} * {r})"),
                    BinOp::Div => format!("({l} / {r})"),
                    BinOp::Mod => format!("({l} % {r})"),
                    BinOp::Max => format!("max({l}, {r})"),
                    BinOp::Min => format!("min({l}, {r})"),
                    BinOp::BitAnd => format!("({l} & {r})"),
                    BinOp::BitOr => format!("({l} | {r})"),
                    BinOp::Shl => format!("({l} << {r})"),
                    BinOp::Shr => format!("({l} >> {r})"),
                    BinOp::Pow => format!("pow({l}, {r})"),
                }
            }
        }
        Expr::Cmp(op, a, b) => {
            let sym = cmp_sym(*op);
            let l = emit_wgsl_dual_expr(a, env, hooks);
            let r = emit_wgsl_dual_expr(b, env, hooks);
            if env.expr_type(a) == IrType::Float {
                format!("(({l}).x {sym} ({r}).x)")
            } else {
                format!("({l} {sym} {r})")
            }
        }
        Expr::Logic(op, a, b) => format!(
            "({} {} {})",
            emit_wgsl_dual_expr(a, env, hooks),
            logic_sym(*op),
            emit_wgsl_dual_expr(b, env, hooks)
        ),
        Expr::Unary(UnaryOp::Not, a) => format!("!({})", emit_wgsl_dual_expr(a, env, hooks)),
        Expr::Unary(UnaryOp::Neg, a) => format!("(-({}))", emit_wgsl_dual_expr(a, env, hooks)),
        Expr::Unary(UnaryOp::U32ToFloat, x) => {
            format!("d_const(f32({}))", emit_wgsl_dual_expr(x, env, hooks))
        }
        Expr::Unary(op, _) => panic!("unsupported WGSL Dual unary op {op:?}"),
        Expr::Select {
            cond,
            if_true,
            if_false,
        } => format!(
            "select({}, {}, {})",
            emit_wgsl_dual_expr(if_false, env, hooks),
            emit_wgsl_dual_expr(if_true, env, hooks),
            emit_wgsl_dual_expr(cond, env, hooks)
        ),
        Expr::Clamp { val, lo, hi } => format!(
            "d_min(d_max({}, {}), {})",
            emit_wgsl_dual_expr(val, env, hooks),
            emit_wgsl_dual_expr(lo, env, hooks),
            emit_wgsl_dual_expr(hi, env, hooks)
        ),
        Expr::ArrayGet { array, idx } => {
            format!("{array}[{}]", emit_wgsl_dual_expr(idx, env, hooks))
        }
        Expr::Vec2(_, _) => panic!("Vec2 is not supported in WGSL Dual mode"),
        Expr::Call { name, args } => {
            let rendered: Vec<String> = args
                .iter()
                .map(|a| emit_wgsl_dual_expr(a, env, hooks))
                .collect();
            hooks.emit_call_mode(name, &rendered, ArithMode::Dual)
        }
    }
}

/// Emit a sequence of WGSL statements in forward-mode AD [`ArithMode::Dual`].
pub fn emit_wgsl_dual_stmts(
    out: &mut String,
    stmts: &[Stmt],
    indent: usize,
    env: &mut dyn DualTypeEnv,
    hooks: &dyn WgslEmitHooks,
    dual_hooks: &mut dyn DualStmtHooks,
) {
    let pad = " ".repeat(indent);
    for stmt in stmts {
        match stmt {
            Stmt::Comment(c) => writeln!(out, "{pad}// {c}").unwrap(),
            Stmt::Let { name, expr } => {
                dual_hooks.before_let(out, &pad, name);
                let inferred = env.expr_type(expr);
                let rhs = dual_hooks.wrap_let_rhs(name, emit_wgsl_dual_expr(expr, env, hooks));
                writeln!(out, "{pad}let {name} = {rhs};").unwrap();
                env.define(name, inferred, false);
                dual_hooks.after_let(out, &pad, name);
            }
            Stmt::Var { name, ty, expr } => {
                let rhs = emit_wgsl_dual_expr(expr, env, hooks);
                writeln!(
                    out,
                    "{pad}var {name}: {} = {rhs};",
                    wgsl_type_for_mode(*ty, ArithMode::Dual)
                )
                .unwrap();
                env.define(name, *ty, true);
            }
            Stmt::Assign { name, expr } => {
                dual_hooks.before_assign(out, &pad, name, expr);
                writeln!(
                    out,
                    "{pad}{name} = {};",
                    emit_wgsl_dual_expr(expr, env, hooks)
                )
                .unwrap();
                dual_hooks.after_assign(out, &pad, name);
            }
            Stmt::ArrayAssign { array, idx, expr } => {
                writeln!(
                    out,
                    "{pad}{array}[{}] = {};",
                    emit_wgsl_dual_expr(idx, env, hooks),
                    emit_wgsl_dual_expr(expr, env, hooks)
                )
                .unwrap();
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                writeln!(
                    out,
                    "{pad}if ({}) {{",
                    emit_wgsl_dual_expr(cond, env, hooks)
                )
                .unwrap();
                env.push_scope();
                emit_wgsl_dual_stmts(out, then_body, indent + 4, env, hooks, dual_hooks);
                env.pop_scope();
                if else_body.is_empty() {
                    writeln!(out, "{pad}}}").unwrap();
                } else {
                    writeln!(out, "{pad}}} else {{").unwrap();
                    env.push_scope();
                    emit_wgsl_dual_stmts(out, else_body, indent + 4, env, hooks, dual_hooks);
                    env.pop_scope();
                    writeln!(out, "{pad}}}").unwrap();
                }
            }
            Stmt::For { var, end, body } => {
                writeln!(
                    out,
                    "{pad}for (var {var}: u32 = 0u; {var} < {}; {var} = {var} + 1u) {{",
                    emit_wgsl_dual_expr(end, env, hooks)
                )
                .unwrap();
                env.push_scope();
                env.define(var, IrType::U32, false);
                emit_wgsl_dual_stmts(out, body, indent + 4, env, hooks, dual_hooks);
                env.pop_scope();
                writeln!(out, "{pad}}}").unwrap();
            }
            Stmt::Break => writeln!(out, "{pad}break;").unwrap(),
            Stmt::Block(body) => {
                writeln!(out, "{pad}{{").unwrap();
                env.push_scope();
                emit_wgsl_dual_stmts(out, body, indent + 4, env, hooks, dual_hooks);
                env.pop_scope();
                writeln!(out, "{pad}}}").unwrap();
            }
            Stmt::Return(expr) => {
                writeln!(
                    out,
                    "{pad}return {};",
                    emit_wgsl_dual_expr(expr, env, hooks)
                )
                .unwrap();
            }
            Stmt::Intrinsic { name, args } => {
                let rendered: Vec<String> = args
                    .iter()
                    .map(|a| emit_wgsl_dual_expr(a, env, hooks))
                    .collect();
                hooks.emit_intrinsic(out, &pad, name, args, &rendered, ArithMode::Dual);
            }
            Stmt::EmitNcf { ncf } => {
                let rendered = emit_wgsl_dual_expr(ncf, env, hooks);
                hooks.emit_ncf(out, &pad, &rendered);
            }
            Stmt::Terminate => hooks.emit_terminate(out, &pad),
        }
    }
}
