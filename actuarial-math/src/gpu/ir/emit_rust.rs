//! Shared Rust host-mirror emitter for `gpu::ir`.

use std::fmt::Write as _;

use super::{
    ArithMode, BinOp, CmpOp, DualStmtHooks, DualTypeEnv, Expr, FloatWidth, HelperFn, IrType,
    LogicOp, Stmt, UnaryOp, fmt_f,
};

/// Product-specific Rust emission hooks for calls, table/param lookups, NCF accumulation, and early termination.
pub trait RustEmitHooks {
    fn emit_call(&self, name: &str, args: &[String]) -> String;
    fn emit_call_mode(&self, name: &str, args: &[String], _mode: ArithMode) -> String {
        self.emit_call(name, args)
    }
    fn emit_ncf(&self, out: &mut String, pad: &str, ncf_expr: &str);
    fn emit_terminate(&self, out: &mut String, pad: &str);
    fn emit_policy(&self, field: &str, mode: ArithMode, is_float: bool) -> String {
        match (mode, is_float) {
            (ArithMode::Dual, true) => self.dual_const(&format!("policy.{field}")),
            _ => format!("policy.{field}"),
        }
    }
    fn emit_float_lit(&self, v: f64, width: FloatWidth) -> String {
        format!("{}_{}", fmt_f(v), width.rust_type())
    }
    fn dual_float_type(&self) -> &'static str {
        "Dual<f64, 3>"
    }
    fn dual_const(&self, expr: &str) -> String {
        format!("D3::constant({expr})")
    }
    fn emit_dual_float_lit(&self, v: f64) -> String {
        self.dual_const(&fmt_f(v))
    }
    fn emit_const_f(&self, name: &str, _width: FloatWidth) -> String {
        name.to_string()
    }
    fn emit_select(&self, cond: &str, if_true: &str, if_false: &str) -> String {
        format!("if {cond} {{ {if_true} }} else {{ {if_false} }}")
    }
    fn emit_u32_to_float(&self, expr: &str, width: FloatWidth) -> String {
        format!("({expr}) as {}", width.rust_type())
    }
    fn emit_param(&self, name: &str, _width: FloatWidth) -> String {
        format!("params.{name}")
    }
    fn emit_scenario_rate(&self, _width: FloatWidth) -> String {
        panic!("Rust ScenarioRate hook not implemented")
    }
    fn emit_scenario_rate_dual(&self) -> String {
        panic!("Rust Dual ScenarioRate hook not implemented")
    }
    fn emit_table(&self, name: &str, index: &str, _width: FloatWidth) -> String {
        format!("{name}[({index}) as usize]")
    }
    fn emit_table_len(&self, table_name: &str, _wgsl_param: &str) -> String {
        format!("{table_name}.len() as u32")
    }
    fn emit_for_header(&self, var: &str, bound: &str) -> String {
        format!("for {var} in 0..({bound}) {{")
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
        panic!("unhandled Rust intrinsic '{name}'")
    }
}

pub fn rust_type_for_mode(ty: IrType, width: FloatWidth, mode: ArithMode) -> &'static str {
    match (ty, width, mode) {
        (IrType::Float, FloatWidth::F32, ArithMode::Primal) => "f32",
        (IrType::Float, FloatWidth::F64, ArithMode::Primal) => "f64",
        (IrType::Float, _, ArithMode::Dual) => "Dual<f64, 3>",
        (IrType::U32, _, _) => "u32",
        (IrType::Bool, _, _) => "bool",
        (IrType::Vec2, FloatWidth::F32, ArithMode::Primal) => "(f32, f32)",
        (IrType::Vec2, FloatWidth::F64, ArithMode::Primal) => "(f64, f64)",
        (IrType::Vec2, _, ArithMode::Dual) => panic!("Vec2 is not supported in Rust Dual mode"),
    }
}

fn rust_type(ty: IrType, width: FloatWidth) -> &'static str {
    rust_type_for_mode(ty, width, ArithMode::Primal)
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

fn emit_rust_binop(op: BinOp, l: &str, r: &str) -> String {
    match op {
        BinOp::Add => format!("({l} + {r})"),
        BinOp::Sub => format!("({l} - {r})"),
        BinOp::Mul => format!("({l} * {r})"),
        BinOp::Div => format!("({l} / {r})"),
        BinOp::Mod => format!("({l} % {r})"),
        BinOp::Max => format!("({l}).max({r})"),
        BinOp::Min => format!("({l}).min({r})"),
        BinOp::Pow => format!("({l}).powf({r})"),
        BinOp::BitAnd => format!("({l} & {r})"),
        BinOp::BitOr => format!("({l} | {r})"),
        BinOp::Shl => format!("({l} << {r})"),
        BinOp::Shr => format!("({l} >> {r})"),
    }
}

/// Emit a single-source [`HelperFn`] in Rust at the requested [`FloatWidth`].
pub fn emit_rust_helper_fn(
    out: &mut String,
    h: &HelperFn,
    width: FloatWidth,
    hooks: &dyn RustEmitHooks,
) {
    let params: Vec<String> = h
        .params
        .iter()
        .map(|(n, ty)| format!("{n}: {}", rust_type(*ty, width)))
        .collect();
    writeln!(
        out,
        "#[inline]\n#[allow(clippy::too_many_arguments)]\npub(crate) fn {}({}) -> {} {{",
        h.name_rust,
        params.join(", "),
        rust_type(h.ret_ty, width)
    )
    .unwrap();
    emit_rust_stmts(out, &h.body, 4, width, hooks);
    out.push_str("}\n\n");
}

/// Emit a single Rust expression at the requested [`FloatWidth`].
pub fn emit_rust_expr(e: &Expr, width: FloatWidth, hooks: &dyn RustEmitHooks) -> String {
    match e {
        Expr::LitF(v) => hooks.emit_float_lit(*v, width),
        Expr::LitU(v) => format!("{v}_u32"),
        Expr::LitBool(b) => b.to_string(),
        Expr::ConstF(name) => hooks.emit_const_f(name, width),
        Expr::ConstU(name) => (*name).to_string(),
        Expr::Var(n) => (*n).to_string(),
        Expr::Policy(f) => hooks.emit_policy(f, ArithMode::Primal, true),
        Expr::Param(f) => hooks.emit_param(f, width),
        Expr::ScenarioRate => hooks.emit_scenario_rate(width),
        Expr::Table { name, index } => {
            let idx = emit_rust_expr(index, width, hooks);
            hooks.emit_table(name, &idx, width)
        }
        Expr::TableLen {
            table_name,
            wgsl_param,
        } => hooks.emit_table_len(table_name, wgsl_param),
        Expr::Bin(op, a, b) => {
            let l = emit_rust_expr(a, width, hooks);
            let r = emit_rust_expr(b, width, hooks);
            if *op == BinOp::Pow && width == FloatWidth::F64 {
                format!("crate::common::det_math::pow({l}, {r})")
            } else {
                emit_rust_binop(*op, &l, &r)
            }
        }
        Expr::Cmp(op, a, b) => format!(
            "({} {} {})",
            emit_rust_expr(a, width, hooks),
            cmp_sym(*op),
            emit_rust_expr(b, width, hooks)
        ),
        Expr::Logic(op, a, b) => format!(
            "({} {} {})",
            emit_rust_expr(a, width, hooks),
            logic_sym(*op),
            emit_rust_expr(b, width, hooks)
        ),
        Expr::Unary(UnaryOp::Not, a) => format!("!({})", emit_rust_expr(a, width, hooks)),
        Expr::Unary(UnaryOp::Neg, a) => format!("(-({}))", emit_rust_expr(a, width, hooks)),
        Expr::Unary(UnaryOp::Abs, a) => format!("({}).abs()", emit_rust_expr(a, width, hooks)),
        Expr::Unary(UnaryOp::Exp, a) => {
            let rendered = emit_rust_expr(a, width, hooks);
            if width == FloatWidth::F64 {
                format!("crate::common::det_math::exp({rendered})")
            } else {
                format!("({rendered}).exp()")
            }
        }
        Expr::Unary(UnaryOp::Ln, a) => {
            let rendered = emit_rust_expr(a, width, hooks);
            if width == FloatWidth::F64 {
                format!("crate::common::det_math::ln({rendered})")
            } else {
                format!("({rendered}).ln()")
            }
        }
        Expr::Unary(UnaryOp::Sqrt, a) => format!("({}).sqrt()", emit_rust_expr(a, width, hooks)),
        Expr::Unary(UnaryOp::Field0, a) => format!("({}).0", emit_rust_expr(a, width, hooks)),
        Expr::Unary(UnaryOp::Field1, a) => format!("({}).1", emit_rust_expr(a, width, hooks)),
        Expr::Unary(UnaryOp::U32ToFloat, x) => {
            let rendered = emit_rust_expr(x, width, hooks);
            hooks.emit_u32_to_float(&rendered, width)
        }
        Expr::Vec2(a, b) => format!(
            "({}, {})",
            emit_rust_expr(a, width, hooks),
            emit_rust_expr(b, width, hooks)
        ),
        Expr::Select {
            cond,
            if_true,
            if_false,
        } => hooks.emit_select(
            &emit_rust_expr(cond, width, hooks),
            &emit_rust_expr(if_true, width, hooks),
            &emit_rust_expr(if_false, width, hooks),
        ),
        Expr::Clamp { val, lo, hi } => format!(
            "({}).clamp({}, {})",
            emit_rust_expr(val, width, hooks),
            emit_rust_expr(lo, width, hooks),
            emit_rust_expr(hi, width, hooks)
        ),
        Expr::ArrayGet { array, idx } => {
            format!("{array}[({}) as usize]", emit_rust_expr(idx, width, hooks))
        }
        Expr::Call { name, args } => {
            let rendered: Vec<String> = args
                .iter()
                .map(|a| emit_rust_expr(a, width, hooks))
                .collect();
            hooks.emit_call_mode(name, &rendered, ArithMode::Primal)
        }
    }
}

/// Emit a sequence of Rust statements with the given space indentation and [`FloatWidth`].
pub fn emit_rust_stmts(
    out: &mut String,
    stmts: &[Stmt],
    indent: usize,
    width: FloatWidth,
    hooks: &dyn RustEmitHooks,
) {
    let pad = " ".repeat(indent);
    for stmt in stmts {
        match stmt {
            Stmt::Comment(c) => writeln!(out, "{pad}// {c}").unwrap(),
            Stmt::Let { name, expr } => {
                writeln!(
                    out,
                    "{pad}let {name} = {};",
                    emit_rust_expr(expr, width, hooks)
                )
                .unwrap();
            }
            Stmt::Var { name, ty, expr } => {
                writeln!(
                    out,
                    "{pad}let mut {name}: {} = {};",
                    rust_type(*ty, width),
                    emit_rust_expr(expr, width, hooks)
                )
                .unwrap();
            }
            Stmt::Assign { name, expr } => {
                writeln!(out, "{pad}{name} = {};", emit_rust_expr(expr, width, hooks)).unwrap();
            }
            Stmt::ArrayAssign { array, idx, expr } => {
                writeln!(
                    out,
                    "{pad}{array}[({}) as usize] = {};",
                    emit_rust_expr(idx, width, hooks),
                    emit_rust_expr(expr, width, hooks)
                )
                .unwrap();
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                writeln!(out, "{pad}if {} {{", emit_rust_expr(cond, width, hooks)).unwrap();
                emit_rust_stmts(out, then_body, indent + 4, width, hooks);
                if else_body.is_empty() {
                    writeln!(out, "{pad}}}").unwrap();
                } else {
                    writeln!(out, "{pad}}} else {{").unwrap();
                    emit_rust_stmts(out, else_body, indent + 4, width, hooks);
                    writeln!(out, "{pad}}}").unwrap();
                }
            }
            Stmt::For { var, end, body } => {
                let bound = emit_rust_expr(end, width, hooks);
                writeln!(out, "{pad}{}", hooks.emit_for_header(var, &bound)).unwrap();
                emit_rust_stmts(out, body, indent + 4, width, hooks);
                writeln!(out, "{pad}}}").unwrap();
            }
            Stmt::Break => writeln!(out, "{pad}break;").unwrap(),
            Stmt::Block(body) => {
                writeln!(out, "{pad}{{").unwrap();
                emit_rust_stmts(out, body, indent + 4, width, hooks);
                writeln!(out, "{pad}}}").unwrap();
            }
            Stmt::Return(expr) => {
                writeln!(out, "{pad}return {};", emit_rust_expr(expr, width, hooks)).unwrap();
            }
            Stmt::Intrinsic { name, args } => {
                let rendered: Vec<String> = args
                    .iter()
                    .map(|a| emit_rust_expr(a, width, hooks))
                    .collect();
                hooks.emit_intrinsic(out, &pad, name, args, &rendered, ArithMode::Primal);
            }
            Stmt::EmitNcf { ncf } => {
                let rendered = emit_rust_expr(ncf, width, hooks);
                hooks.emit_ncf(out, &pad, &rendered);
            }
            Stmt::Terminate => hooks.emit_terminate(out, &pad),
        }
    }
}

/// Emit a single Rust expression in forward-mode AD [`ArithMode::Dual`].
pub fn emit_rust_dual_expr(e: &Expr, env: &dyn DualTypeEnv, hooks: &dyn RustEmitHooks) -> String {
    match e {
        Expr::LitF(v) => hooks.emit_dual_float_lit(*v),
        Expr::LitU(v) => format!("{v}_u32"),
        Expr::LitBool(b) => b.to_string(),
        Expr::ConstF(name) => hooks.dual_const(&hooks.emit_const_f(name, FloatWidth::F64)),
        Expr::ConstU(name) => (*name).to_string(),
        Expr::Var(n) => (*n).to_string(),
        Expr::Policy(f) => hooks.emit_policy(f, ArithMode::Dual, env.expr_type(e) == IrType::Float),
        Expr::Param(f) => {
            let raw = hooks.emit_param(f, FloatWidth::F64);
            if env.expr_type(e) == IrType::Float {
                hooks.dual_const(&raw)
            } else {
                raw
            }
        }
        Expr::ScenarioRate => hooks.emit_scenario_rate_dual(),
        Expr::Table { name, index } => {
            let idx = emit_rust_dual_expr(index, env, hooks);
            hooks.dual_const(&hooks.emit_table(name, &idx, FloatWidth::F64))
        }
        Expr::TableLen {
            table_name,
            wgsl_param,
        } => hooks.emit_table_len(table_name, wgsl_param),
        Expr::Bin(op, a, b) => {
            let l = emit_rust_dual_expr(a, env, hooks);
            let r = emit_rust_dual_expr(b, env, hooks);
            emit_rust_binop(*op, &l, &r)
        }
        Expr::Cmp(op, a, b) => {
            let sym = cmp_sym(*op);
            let l = emit_rust_dual_expr(a, env, hooks);
            let r = emit_rust_dual_expr(b, env, hooks);
            if env.expr_type(a) == IrType::Float {
                format!("(({l}).val {sym} ({r}).val)")
            } else {
                format!("({l} {sym} {r})")
            }
        }
        Expr::Logic(op, a, b) => format!(
            "({} {} {})",
            emit_rust_dual_expr(a, env, hooks),
            logic_sym(*op),
            emit_rust_dual_expr(b, env, hooks)
        ),
        Expr::Unary(UnaryOp::Not, a) => format!("!({})", emit_rust_dual_expr(a, env, hooks)),
        Expr::Unary(UnaryOp::Neg, a) => format!("(-({}))", emit_rust_dual_expr(a, env, hooks)),
        Expr::Unary(UnaryOp::U32ToFloat, x) => hooks.dual_const(
            &hooks.emit_u32_to_float(&emit_rust_dual_expr(x, env, hooks), FloatWidth::F64),
        ),
        Expr::Unary(op, _) => panic!("unsupported Rust Dual unary op {op:?}"),
        Expr::Select {
            cond,
            if_true,
            if_false,
        } => hooks.emit_select(
            &emit_rust_dual_expr(cond, env, hooks),
            &emit_rust_dual_expr(if_true, env, hooks),
            &emit_rust_dual_expr(if_false, env, hooks),
        ),
        Expr::Clamp { val, lo, hi } => format!(
            "({}).max({}).min({})",
            emit_rust_dual_expr(val, env, hooks),
            emit_rust_dual_expr(lo, env, hooks),
            emit_rust_dual_expr(hi, env, hooks)
        ),
        Expr::ArrayGet { array, idx } => {
            format!(
                "{array}[({}) as usize]",
                emit_rust_dual_expr(idx, env, hooks)
            )
        }
        Expr::Vec2(_, _) => panic!("Vec2 is not supported in Rust Dual mode"),
        Expr::Call { name, args } => {
            let rendered: Vec<String> = args
                .iter()
                .map(|a| emit_rust_dual_expr(a, env, hooks))
                .collect();
            hooks.emit_call_mode(name, &rendered, ArithMode::Dual)
        }
    }
}

/// Emit a sequence of Rust statements in forward-mode AD [`ArithMode::Dual`].
pub fn emit_rust_dual_stmts(
    out: &mut String,
    stmts: &[Stmt],
    indent: usize,
    env: &mut dyn DualTypeEnv,
    hooks: &dyn RustEmitHooks,
    dual_hooks: &mut dyn DualStmtHooks,
) {
    let pad = " ".repeat(indent);
    for stmt in stmts {
        match stmt {
            Stmt::Comment(c) => writeln!(out, "{pad}// {c}").unwrap(),
            Stmt::Let { name, expr } => {
                dual_hooks.before_let(out, &pad, name);
                let inferred = env.expr_type(expr);
                let rhs = dual_hooks.wrap_let_rhs(name, emit_rust_dual_expr(expr, env, hooks));
                writeln!(out, "{pad}let {name} = {rhs};").unwrap();
                env.define(name, inferred, false);
                dual_hooks.after_let(out, &pad, name);
            }
            Stmt::Var { name, ty, expr } => {
                let rhs = emit_rust_dual_expr(expr, env, hooks);
                let ty_str = match ty {
                    IrType::Float => hooks.dual_float_type(),
                    other => rust_type_for_mode(*other, FloatWidth::F64, ArithMode::Dual),
                };
                writeln!(out, "{pad}let mut {name}: {ty_str} = {rhs};").unwrap();
                env.define(name, *ty, true);
            }
            Stmt::Assign { name, expr } => {
                dual_hooks.before_assign(out, &pad, name, expr);
                writeln!(
                    out,
                    "{pad}{name} = {};",
                    emit_rust_dual_expr(expr, env, hooks)
                )
                .unwrap();
                dual_hooks.after_assign(out, &pad, name);
            }
            Stmt::ArrayAssign { array, idx, expr } => {
                writeln!(
                    out,
                    "{pad}{array}[({}) as usize] = {};",
                    emit_rust_dual_expr(idx, env, hooks),
                    emit_rust_dual_expr(expr, env, hooks)
                )
                .unwrap();
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                writeln!(out, "{pad}if {} {{", emit_rust_dual_expr(cond, env, hooks)).unwrap();
                env.push_scope();
                emit_rust_dual_stmts(out, then_body, indent + 4, env, hooks, dual_hooks);
                env.pop_scope();
                if else_body.is_empty() {
                    writeln!(out, "{pad}}}").unwrap();
                } else {
                    writeln!(out, "{pad}}} else {{").unwrap();
                    env.push_scope();
                    emit_rust_dual_stmts(out, else_body, indent + 4, env, hooks, dual_hooks);
                    env.pop_scope();
                    writeln!(out, "{pad}}}").unwrap();
                }
            }
            Stmt::For { var, end, body } => {
                let bound = emit_rust_dual_expr(end, env, hooks);
                writeln!(out, "{pad}{}", hooks.emit_for_header(var, &bound)).unwrap();
                env.push_scope();
                env.define(var, IrType::U32, false);
                emit_rust_dual_stmts(out, body, indent + 4, env, hooks, dual_hooks);
                env.pop_scope();
                writeln!(out, "{pad}}}").unwrap();
            }
            Stmt::Break => writeln!(out, "{pad}break;").unwrap(),
            Stmt::Block(body) => {
                writeln!(out, "{pad}{{").unwrap();
                env.push_scope();
                emit_rust_dual_stmts(out, body, indent + 4, env, hooks, dual_hooks);
                env.pop_scope();
                writeln!(out, "{pad}}}").unwrap();
            }
            Stmt::Return(expr) => {
                writeln!(
                    out,
                    "{pad}return {};",
                    emit_rust_dual_expr(expr, env, hooks)
                )
                .unwrap();
            }
            Stmt::Intrinsic { name, args } => {
                let rendered: Vec<String> = args
                    .iter()
                    .map(|a| emit_rust_dual_expr(a, env, hooks))
                    .collect();
                hooks.emit_intrinsic(out, &pad, name, args, &rendered, ArithMode::Dual);
            }
            Stmt::EmitNcf { ncf } => {
                let rendered = emit_rust_dual_expr(ncf, env, hooks);
                hooks.emit_ncf(out, &pad, &rendered);
            }
            Stmt::Terminate => hooks.emit_terminate(out, &pad),
        }
    }
}
