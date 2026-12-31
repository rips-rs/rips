//! Declarative month-step IR, static IR validator, and dual WGSL / Rust
//! backends for the stochastic inner-loop reserve kernel
//! (`spec/gpu-kernel-parity`, Wave 3 / A1; Issue #423 Phase 2).
//!
//! This module is the **single source of truth** for:
//! - `actuarial-math/src/gpu/inner_loop.wgsl` (wgpu compute shader, Naga-validated), and
//! - `actuarial-math/src/gpu/generated_kernel.rs` (`project_pair_ncf_f64` reference and
//!   `project_pair_ncf_f32_shader_mirror` host mirror).
//!
//! The UL kernel specification is assembled from composable mechanics in
//! [`super::mechanics`] and statically validated by [`validate_kernel_ir`]
//! before code generation. Both checked-in files are verified against
//! [`emit_wgsl`] and [`emit_rust`] on every `cargo test` run. To regenerate all
//! checked-in kernel files after editing any mechanic:
//!
//! ```bash
//! cargo test -p actuarial-math --lib gpu::kernel_ir::tests::regenerate_gpu_kernel_files -- --ignored
//! ```

use std::collections::HashMap;
use std::fmt::Write;

pub use super::ir::{
    ArithMode, BinOp, CmpOp, Expr, IrType as Type, IrValidationError, LogicOp, Stmt,
};
use super::ir::{
    DualStmtHooks, DualTypeEnv, FloatWidth, UnaryOp,
    emit_rust::{
        RustEmitHooks, emit_rust_dual_expr, emit_rust_dual_stmts, emit_rust_expr, emit_rust_stmts,
        rust_type_for_mode,
    },
    emit_wgsl::{
        WgslEmitHooks, emit_wgsl_dual_expr, emit_wgsl_dual_stmts, emit_wgsl_expr, emit_wgsl_stmts,
        wgsl_type_for_mode,
    },
    fmt_f,
};
use super::schema::{
    AuxTableDef, CELL_HEAD_FIELDS, KernelSchema, PARAMS_FIELDS, PolicyFieldDef, ScalarType,
};

/// Uniform lane-kind code: inactive/padded tangent lane (`0`).
pub const UL_LANE_NONE: u32 = 0;
/// Uniform lane-kind code: multiplicative mortality rate (`qx`) sensitivity (`1`).
pub const UL_LANE_MORTALITY: u32 = 1;
/// Uniform lane-kind code: multiplicative voluntary lapse rate (`lapse_rate`) sensitivity (`2`).
pub const UL_LANE_LAPSE: u32 = 2;
/// Uniform lane-kind code: multiplicative unit expense (`expense_per_unit`) sensitivity (`3`).
pub const UL_LANE_EXPENSE_SCALE: u32 = 3;
/// Uniform lane-kind code: multiplicative COI rate (`coi_rate`) sensitivity (`4`).
pub const UL_LANE_COI_SCALE: u32 = 4;
/// Uniform lane-kind code: scenario credited-rate tangent carried in
/// `scenario_rates[m * num_scenarios + scenario_idx].yzw` (`FullAlRho`,
/// `KeyRateTenor(t)`, `CreditingSpread`) (`5`).
pub const UL_LANE_RATE_PATH: u32 = 5;

/// Per-pair mutable state variable initialized before the month loop.
#[derive(Debug, Clone)]
pub struct StateVar {
    pub name: &'static str,
    pub ty: Type,
    pub init: Expr,
}

/// Complete declarative specification of the inner-loop month-step kernel.
#[derive(Debug, Clone)]
pub struct KernelSpec {
    /// Loop-invariant per-pair bindings hoisted before the month loop.
    pub init_lets: Vec<Stmt>,
    /// Per-pair mutable state variables initialized before the month loop.
    pub state_vars: Vec<StateVar>,
    /// Ordered statements executed once per policy-month `m in 0..max_months`.
    pub month_body: Vec<Stmt>,
}

// ── Static IR Validation ────────────────────────────────────────────────

struct ScopeStack<'a> {
    schema: &'a KernelSchema,
    scopes: Vec<HashMap<&'static str, (Type, bool)>>,
}

impl<'a> ScopeStack<'a> {
    fn new(schema: &'a KernelSchema) -> Self {
        Self {
            schema,
            scopes: vec![HashMap::new()],
        }
    }

    fn push(&mut self) {
        self.scopes.push(HashMap::new());
    }

    fn pop(&mut self) {
        self.scopes.pop();
    }

    fn define(&mut self, name: &'static str, ty: Type, mutable: bool) {
        if let Some(top) = self.scopes.last_mut() {
            top.insert(name, (ty, mutable));
        }
    }

    fn lookup(&self, name: &str) -> Option<(Type, bool)> {
        for scope in self.scopes.iter().rev() {
            if let Some(&entry) = scope.get(name) {
                return Some(entry);
            }
        }
        None
    }

    fn check_expr(&self, expr: &Expr) -> Result<Type, IrValidationError> {
        match expr {
            Expr::LitF(_) => Ok(Type::Float),
            Expr::LitU(_) => Ok(Type::U32),
            Expr::LitBool(_) => Ok(Type::Bool),
            Expr::ConstF("INFORCE_FLOOR") => Ok(Type::Float),
            Expr::ConstF(name) => Err(IrValidationError::new(format!(
                "unknown kernel constant '{name}'"
            ))),
            Expr::ConstU(name) => Err(IrValidationError::new(format!(
                "unknown u32 kernel constant '{name}'"
            ))),
            Expr::Var(name) => self
                .lookup(name)
                .map(|(ty, _)| ty)
                .ok_or_else(|| IrValidationError::new(format!("undefined variable '{name}'"))),
            Expr::Policy(field) => {
                let def = self
                    .schema
                    .policy_fields
                    .iter()
                    .find(|f| f.name == *field)
                    .ok_or_else(|| {
                        IrValidationError::new(format!(
                            "unknown policy field '{field}' in schema '{}'",
                            self.schema.name
                        ))
                    })?;
                Ok(Type::from(def.ty))
            }
            Expr::Param(field) => {
                let scalar = PARAMS_FIELDS
                    .iter()
                    .chain(CELL_HEAD_FIELDS.iter())
                    .find(|(n, _)| *n == *field)
                    .map(|(_, ty)| *ty)
                    .ok_or_else(|| {
                        IrValidationError::new(format!("unknown kernel param '{field}'"))
                    })?;
                Ok(Type::from(scalar))
            }
            Expr::ScenarioRate => Ok(Type::Float),
            Expr::Table { name, index } => {
                let valid_table = *name == "mortality_table"
                    || self.schema.aux_tables.iter().any(|t| t.name == *name);
                if !valid_table {
                    return Err(IrValidationError::new(format!(
                        "unknown lookup table '{name}' in schema '{}'",
                        self.schema.name
                    )));
                }
                let idx_ty = self.check_expr(index)?;
                if idx_ty != Type::U32 {
                    return Err(IrValidationError::new(format!(
                        "table '{name}' index must be U32, got {idx_ty:?}"
                    )));
                }
                Ok(Type::Float)
            }
            Expr::TableLen {
                table_name,
                wgsl_param,
            } => {
                if *table_name != "mortality_table" {
                    let def = self
                        .schema
                        .aux_tables
                        .iter()
                        .find(|t| t.name == *table_name)
                        .ok_or_else(|| {
                            IrValidationError::new(format!(
                                "unknown aux table '{table_name}' in TableLen"
                            ))
                        })?;
                    if def.wgsl_len != *wgsl_param {
                        return Err(IrValidationError::new(format!(
                            "TableLen for '{table_name}' uses wgsl_param '{wgsl_param}', schema declares '{}'",
                            def.wgsl_len
                        )));
                    }
                }
                Ok(Type::U32)
            }
            Expr::Bin(op, a, b) => {
                let ta = self.check_expr(a)?;
                let tb = self.check_expr(b)?;
                if ta != tb {
                    return Err(IrValidationError::new(format!(
                        "binary op {op:?} operand type mismatch: {ta:?} vs {tb:?}"
                    )));
                }
                match op {
                    BinOp::Mod | BinOp::BitAnd | BinOp::BitOr | BinOp::Shl | BinOp::Shr => {
                        if ta != Type::U32 {
                            return Err(IrValidationError::new(format!(
                                "binary op {op:?} requires U32 operands, got {ta:?}"
                            )));
                        }
                        Ok(Type::U32)
                    }
                    BinOp::Add
                    | BinOp::Sub
                    | BinOp::Mul
                    | BinOp::Div
                    | BinOp::Max
                    | BinOp::Min
                    | BinOp::Pow => {
                        if ta == Type::Bool {
                            return Err(IrValidationError::new(format!(
                                "arithmetic op {op:?} does not accept Bool operands"
                            )));
                        }
                        Ok(ta)
                    }
                }
            }
            Expr::Cmp(op, a, b) => {
                let ta = self.check_expr(a)?;
                let tb = self.check_expr(b)?;
                if ta != tb {
                    return Err(IrValidationError::new(format!(
                        "comparison {op:?} operand type mismatch: {ta:?} vs {tb:?}"
                    )));
                }
                if ta == Type::Bool && !matches!(op, CmpOp::Eq | CmpOp::Ne) {
                    return Err(IrValidationError::new(format!(
                        "ordered comparison {op:?} does not accept Bool operands"
                    )));
                }
                Ok(Type::Bool)
            }
            Expr::Logic(op, a, b) => {
                let ta = self.check_expr(a)?;
                let tb = self.check_expr(b)?;
                if ta != Type::Bool || tb != Type::Bool {
                    return Err(IrValidationError::new(format!(
                        "logical op {op:?} requires Bool operands, got {ta:?} and {tb:?}"
                    )));
                }
                Ok(Type::Bool)
            }
            Expr::Unary(UnaryOp::Not, a) => {
                let ta = self.check_expr(a)?;
                if ta != Type::Bool {
                    return Err(IrValidationError::new(format!(
                        "logical Not requires Bool operand, got {ta:?}"
                    )));
                }
                Ok(Type::Bool)
            }
            Expr::Unary(op, a) => {
                let ta = self.check_expr(a)?;
                match op {
                    UnaryOp::U32ToFloat if ta == Type::U32 => Ok(Type::Float),
                    UnaryOp::Neg | UnaryOp::Abs | UnaryOp::Exp | UnaryOp::Ln | UnaryOp::Sqrt
                        if ta == Type::Float =>
                    {
                        Ok(Type::Float)
                    }
                    UnaryOp::Field0 | UnaryOp::Field1 if ta == Type::Vec2 => Ok(Type::Float),
                    _ => Err(IrValidationError::new(format!(
                        "unary op {op:?} invalid for operand type {ta:?}"
                    ))),
                }
            }
            Expr::Select {
                cond,
                if_true,
                if_false,
            } => {
                let tc = self.check_expr(cond)?;
                if tc != Type::Bool {
                    return Err(IrValidationError::new(format!(
                        "select condition must be Bool, got {tc:?}"
                    )));
                }
                let tt = self.check_expr(if_true)?;
                let tf = self.check_expr(if_false)?;
                if tt != tf {
                    return Err(IrValidationError::new(format!(
                        "select branch type mismatch: {tt:?} vs {tf:?}"
                    )));
                }
                Ok(tt)
            }
            Expr::Clamp { val, lo, hi } => {
                let tv = self.check_expr(val)?;
                let tl = self.check_expr(lo)?;
                let th = self.check_expr(hi)?;
                if tv != tl || tv != th {
                    return Err(IrValidationError::new(format!(
                        "clamp operand type mismatch: {tv:?}, {tl:?}, {th:?}"
                    )));
                }
                Ok(tv)
            }
            Expr::Vec2(a, b) => {
                let ta = self.check_expr(a)?;
                let tb = self.check_expr(b)?;
                if ta != Type::Float || tb != Type::Float {
                    return Err(IrValidationError::new(format!(
                        "Vec2 requires Float operands, got {ta:?} and {tb:?}"
                    )));
                }
                Ok(Type::Vec2)
            }
            Expr::ArrayGet { .. } | Expr::Call { .. } => Err(IrValidationError::new(
                "UL kernel IR does not support ArrayGet or Call expressions",
            )),
        }
    }

    fn check_stmts(
        &mut self,
        stmts: &[Stmt],
        allow_break: bool,
        allow_emit_ncf: bool,
    ) -> Result<(), IrValidationError> {
        for stmt in stmts {
            match stmt {
                Stmt::Comment(_) => {}
                Stmt::Let { name, expr } => {
                    let actual = self.check_expr(expr)?;
                    self.define(name, actual, false);
                }
                Stmt::Var { name, ty, expr } => {
                    let actual = self.check_expr(expr)?;
                    if actual != *ty {
                        return Err(IrValidationError::new(format!(
                            "var '{name}' declared {ty:?}, initializer has type {actual:?}"
                        )));
                    }
                    self.define(name, *ty, true);
                }
                Stmt::Assign { name, expr } => {
                    let (target_ty, mutable) = self.lookup(name).ok_or_else(|| {
                        IrValidationError::new(format!("assignment to undefined variable '{name}'"))
                    })?;
                    if !mutable {
                        return Err(IrValidationError::new(format!(
                            "assignment to immutable binding '{name}'"
                        )));
                    }
                    let rhs_ty = self.check_expr(expr)?;
                    if rhs_ty != target_ty {
                        return Err(IrValidationError::new(format!(
                            "assignment to '{name}' ({target_ty:?}) has mismatched RHS type {rhs_ty:?}"
                        )));
                    }
                }
                Stmt::If {
                    cond,
                    then_body,
                    else_body,
                } => {
                    let tc = self.check_expr(cond)?;
                    if tc != Type::Bool {
                        return Err(IrValidationError::new(format!(
                            "if condition must be Bool, got {tc:?}"
                        )));
                    }
                    self.push();
                    self.check_stmts(then_body, allow_break, allow_emit_ncf)?;
                    self.pop();
                    if !else_body.is_empty() {
                        self.push();
                        self.check_stmts(else_body, allow_break, allow_emit_ncf)?;
                        self.pop();
                    }
                }
                Stmt::For { var, end, body } => {
                    let te = self.check_expr(end)?;
                    if te != Type::U32 {
                        return Err(IrValidationError::new(format!(
                            "for loop '{var}' bound must be U32, got {te:?}"
                        )));
                    }
                    self.push();
                    self.define(var, Type::U32, false);
                    self.check_stmts(body, true, allow_emit_ncf)?;
                    self.pop();
                }
                Stmt::Block(body) => {
                    self.push();
                    self.check_stmts(body, allow_break, allow_emit_ncf)?;
                    self.pop();
                }
                Stmt::Break => {
                    if !allow_break {
                        return Err(IrValidationError::new(
                            "break statement is only valid inside a loop",
                        ));
                    }
                }
                Stmt::Terminate => {
                    if !allow_emit_ncf {
                        return Err(IrValidationError::new(
                            "terminate statement is only valid inside the month loop",
                        ));
                    }
                }
                Stmt::EmitNcf { ncf } => {
                    if !allow_emit_ncf {
                        return Err(IrValidationError::new(
                            "EmitNcf is only valid inside the month loop",
                        ));
                    }
                    let tn = self.check_expr(ncf)?;
                    if tn != Type::Float {
                        return Err(IrValidationError::new(format!(
                            "EmitNcf requires Float net cash flow, got {tn:?}"
                        )));
                    }
                }
                Stmt::ArrayAssign { .. } | Stmt::Return(_) | Stmt::Intrinsic { .. } => {
                    return Err(IrValidationError::new(
                        "UL kernel IR does not support ArrayAssign, Return, or Intrinsic statements",
                    ));
                }
            }
        }
        Ok(())
    }
}

impl DualTypeEnv for ScopeStack<'_> {
    fn expr_type(&self, expr: &Expr) -> Type {
        self.check_expr(expr)
            .expect("validated IR expression must typecheck")
    }

    fn push_scope(&mut self) {
        self.push();
    }

    fn pop_scope(&mut self) {
        self.pop();
    }

    fn define(&mut self, name: &'static str, ty: Type, mutable: bool) {
        ScopeStack::define(self, name, ty, mutable);
    }
}

/// Statically validate a [`KernelSpec`] against its [`KernelSchema`].
///
/// Verifies every `Policy` field, `Param`, `Table`, `TableLen`, `Const`,
/// lexical `Var` scope, mutability rule on `Assign`, loop-only `Break` /
/// `EmitNcf`, and scalar `Type` compatibility across all expressions.
pub fn validate_kernel_ir(
    schema: &KernelSchema,
    spec: &KernelSpec,
) -> Result<(), IrValidationError> {
    let mut env = ScopeStack::new(schema);
    env.check_stmts(&spec.init_lets, false, false)?;
    for sv in &spec.state_vars {
        let init_ty = env.check_expr(&sv.init)?;
        if init_ty != sv.ty {
            return Err(IrValidationError::new(format!(
                "state var '{}' declared {:?}, initializer has type {init_ty:?}",
                sv.name, sv.ty
            )));
        }
        env.define(sv.name, sv.ty, true);
    }
    env.push();
    env.define("m", Type::U32, false);
    env.define("max_months", Type::U32, false);
    env.check_stmts(&spec.month_body, true, true)?;
    env.pop();
    Ok(())
}

// ── Expression builder helpers ──────────────────────────────────────────

pub(crate) use super::ir::builders::{
    add, and, bit_and, div, eq, ge, gt, le, lit_f, lit_u, lt, max_e as max, min_e as min,
    mod_e as rem, mul, ne, not, or, select_e as select, sub, var,
};

pub(crate) fn field_expr(field: &PolicyFieldDef) -> Expr {
    Expr::Policy(field.name)
}
pub(crate) fn table_expr(table: &AuxTableDef, index: Expr) -> Expr {
    Expr::Table {
        name: table.name,
        index: Box::new(index),
    }
}
pub(crate) fn table_len_expr(table: &AuxTableDef) -> Expr {
    Expr::TableLen {
        table_name: table.name,
        wgsl_param: table.wgsl_len,
    }
}
pub(crate) fn param_f(field: &'static str) -> Expr {
    Expr::Param(field)
}

/// Authoritative UL inner-loop kernel specification, assembled from the
/// composable mechanic modules in [`super::mechanics`] and statically validated
/// by [`validate_kernel_ir`].
pub fn ul_kernel_spec() -> KernelSpec {
    super::mechanics::ul_kernel_spec()
}

// ── WGSL Backend (via shared `gpu::ir::emit_wgsl`) ──────────────────────

fn wgsl_aux_offset_field(schema: &KernelSchema, table_name: &str) -> Option<&'static str> {
    schema
        .aux_tables
        .iter()
        .find(|t| t.name == table_name)
        .map(|t| t.wgsl_offset)
}

struct UlWgslHooks<'a> {
    schema: &'a KernelSchema,
}

impl WgslEmitHooks for UlWgslHooks<'_> {
    fn emit_call(&self, name: &str, args: &[String]) -> String {
        panic!("UL kernel has no WGSL call '{name}' ({} args)", args.len())
    }

    fn emit_ncf(&self, out: &mut String, pad: &str, ncf_expr: &str) {
        writeln!(out, "{pad}month_ncf = {ncf_expr} * policy.weight;").unwrap();
    }

    fn emit_terminate(&self, out: &mut String, pad: &str) {
        writeln!(out, "{pad}pol_active = false;").unwrap();
        writeln!(out, "{pad}break;").unwrap();
    }

    fn emit_param(&self, name: &str) -> String {
        if CELL_HEAD_FIELDS.iter().any(|(n, _)| *n == name) {
            format!("cell_tbl.{name}")
        } else {
            format!("params.{name}")
        }
    }

    fn emit_scenario_rate(&self) -> String {
        "scenario_rates[m * params.num_scenarios + scenario_idx]".to_string()
    }

    fn emit_table(&self, name: &str, index: &str) -> String {
        if let Some(offset_field) = wgsl_aux_offset_field(self.schema, name) {
            format!("aux_tables[cell_tbl.{offset_field} + ({index})]")
        } else if name == "mortality_table" {
            format!("mortality_table[cell_tbl.mortality_offset + ({index})]")
        } else {
            format!("{name}[{index}]")
        }
    }

    fn emit_table_len(&self, table_name: &str, wgsl_param: &str) -> String {
        if table_name == "mortality_table" {
            "cell_tbl.mortality_len".to_string()
        } else {
            format!("cell_tbl.{wgsl_param}")
        }
    }
}

/// Emit a complete WGSL compute shader for an arbitrary `(schema, spec)` pair.
///
/// Uses a zero-atomic 256-wide `var<workgroup>` shared-memory tree reduction
/// across policies per scenario with VRAM-only Neumaier compensated
/// accumulation across policy tiles (Issue #446, D5).
pub fn emit_wgsl_for_schema(schema: &KernelSchema, spec: &KernelSpec) -> String {
    let mut out = String::new();
    out.push_str(
        "// GENERATED BY actuarial-math/src/gpu/kernel_ir.rs — DO NOT EDIT BY HAND.\n\
         // Regenerate with:\n\
         //   cargo test -p actuarial-math --lib gpu::kernel_ir::tests::regenerate_gpu_kernel_files -- --ignored\n\
         //\n\
         // Inner-loop stochastic reserve compute shader — aggregate contract\n\
         // (zero-atomic 256-wide workgroup tree reduction + Neumaier compensation, #446 D5).\n\
         \n",
    );
    out.push_str(&super::schema::emit_wgsl_structs(schema));
    let inforce_floor =
        super::schema::fmt_wgsl_f32_const(crate::policy_month::conventions::INFORCE_FLOOR);
    let inforce_floor_decl = format!("const INFORCE_FLOOR: f32 = {inforce_floor};");
    out.push_str(
        "\n\
         @group(0) @binding(0) var<storage, read> policies: array<PolicyInput>;\n\
         @group(0) @binding(1) var<storage, read> scenario_rates: array<f32>;\n\
         @group(0) @binding(2) var<storage, read> mortality_table: array<f32>;\n\
         @group(0) @binding(3) var<storage, read_write> agg_ncf: array<f32>;\n\
         @group(0) @binding(4) var<uniform> params: Params;\n\
         @group(0) @binding(5) var<storage, read> aux_tables: array<f32>;\n\
         @group(0) @binding(6) var<storage, read> cell_tables: array<CellTables>;\n\
         @group(0) @binding(7) var<storage, read_write> agg_comp: array<f32>;\n\
         \n\
         var<workgroup> shared_ncf: array<f32, 256>;\n\
         \n",
    );

    let wgsl_hooks = UlWgslHooks { schema };
    let cfg = super::aggregate::WgslTiledMainConfig {
        is_vec4: false,
        shell_indent: "",
        reduce_indent: "",
        reduce_body_indent: "",
        month_loop_close_indent: "",
        post_stride_decls: &[inforce_floor_decl.as_str()],
        post_pol_active_decls: &[],
        fold_comment: Some(
            "// Fold Neumaier compensation into agg_ncf in 256-way parallel before readback.",
        ),
    };
    let mut policy_init = String::from(
        "let cell_tbl = cell_tables[min(policy.table_cell_index, params.num_cells - 1u)];\n\n",
    );
    emit_wgsl_stmts(&mut policy_init, &spec.init_lets, 8, &wgsl_hooks);
    for sv in &spec.state_vars {
        writeln!(
            policy_init,
            "        var {}: {} = {};",
            sv.name,
            wgsl_type_for_mode(sv.ty, ArithMode::Primal),
            emit_wgsl_expr(&sv.init, &wgsl_hooks)
        )
        .unwrap();
    }
    policy_init.push_str("\nlet max_months = min(policy.remaining_months, params.max_months);\n\n");

    let mut month_body = String::new();
    emit_wgsl_stmts(&mut month_body, &spec.month_body, 20, &wgsl_hooks);

    super::aggregate::emit_wgsl_tiled_main_256(&mut out, &cfg, &policy_init, &month_body, "", "");
    out
}

/// Emit the complete WGSL compute shader (`inner_loop.wgsl`) for `UlStandard`.
pub fn emit_wgsl(spec: &KernelSpec) -> String {
    let schema = super::schema::ul_kernel_schema();
    emit_wgsl_for_schema(&schema, spec)
}

/// Emit the complete WGSL compute shader for `(schema, spec)` under `mode`.
pub fn emit_wgsl_for_schema_mode(
    schema: &KernelSchema,
    spec: &KernelSpec,
    mode: ArithMode,
) -> String {
    match mode {
        ArithMode::Primal => emit_wgsl_for_schema(schema, spec),
        ArithMode::Dual => emit_wgsl_dual_for_schema(schema, spec),
    }
}

/// Emit the forward-mode AD WGSL compute shader (`ul_greeks_inner_loop.wgsl`)
/// for `KernelId::UlStandardGreeks` (`spec/ad-chunking-and-ul-greeks` REQ-202).
pub fn emit_ul_greeks_wgsl(spec: &KernelSpec) -> String {
    let schema = super::schema::ul_kernel_schema();
    emit_wgsl_dual_for_schema(&schema, spec)
}

#[derive(Default)]
struct DualHookHits {
    mortality: usize,
    lapse: usize,
    expense: usize,
    coi: usize,
    banded_coi: usize,
    discontinuity: usize,
}

impl DualHookHits {
    fn assert_all_hit(&self, backend: &str) {
        assert!(
            self.mortality == 1
                && self.lapse == 1
                && self.expense == 1
                && self.coi == 1
                && self.banded_coi == 1
                && self.discontinuity == 1,
            "{backend} dual UL codegen expected all 6 hooks exactly once, got \
             mortality={}, lapse={}, expense={}, coi={}, banded_coi={}, discontinuity={}",
            self.mortality,
            self.lapse,
            self.expense,
            self.coi,
            self.banded_coi,
            self.discontinuity,
        );
    }
}

struct UlWgslDualStmtHooks {
    hits: DualHookHits,
}

impl DualStmtHooks for UlWgslDualStmtHooks {
    fn before_let(&mut self, out: &mut String, pad: &str, name: &str) {
        if name == "av_bop" {
            writeln!(
                out,
                "{pad}lapse_rate = ul_seed_mult(lapse_rate, params.lane_kind, {UL_LANE_LAPSE}u);"
            )
            .unwrap();
            self.hits.lapse += 1;
        } else if name == "coi_per_unit" {
            writeln!(
                out,
                "{pad}coi_rate = ul_seed_mult(coi_rate, params.lane_kind, {UL_LANE_COI_SCALE}u);"
            )
            .unwrap();
            self.hits.coi += 1;
        }
    }

    fn wrap_let_rhs(&mut self, name: &str, rhs: String) -> String {
        if name == "qx" {
            self.hits.mortality += 1;
            format!("ul_seed_mult({rhs}, params.lane_kind, {UL_LANE_MORTALITY}u)")
        } else if name == "expense_per_unit" {
            self.hits.expense += 1;
            format!("ul_seed_mult({rhs}, params.lane_kind, {UL_LANE_EXPENSE_SCALE}u)")
        } else {
            rhs
        }
    }

    fn after_let(&mut self, out: &mut String, pad: &str, name: &str) {
        if name == "num_bands" {
            writeln!(out, "{pad}var cur_coi_band: i32 = i32(num_bands - 1u);").unwrap();
        } else if name == "terminated" {
            writeln!(
                out,
                "{pad}if (terminated || (nlg_active != nlg_active_bop)) {{"
            )
            .unwrap();
            writeln!(out, "{pad}    hit_jump = true;").unwrap();
            writeln!(out, "{pad}}}").unwrap();
            writeln!(out, "{pad}if (params.proximity_eps > 0.0) {{").unwrap();
            writeln!(
                out,
                "{pad}    let prox_band = params.proximity_eps * policy.face_amount;"
            )
            .unwrap();
            writeln!(out, "{pad}    if ((!(lapse_protected) && (av.x > 0.0) && (av.x <= prox_band)) || ((policy.has_nlg == 1u) && (shadow_av.x > 0.0) && (shadow_av.x <= prox_band))) {{").unwrap();
            writeln!(out, "{pad}        hit_jump = true;").unwrap();
            writeln!(out, "{pad}    }}").unwrap();
            writeln!(out, "{pad}}}").unwrap();
            self.hits.discontinuity += 1;
        }
    }

    fn before_assign(&mut self, out: &mut String, pad: &str, name: &str, expr: &Expr) {
        if name == "coi_rate"
            && matches!(
                expr,
                Expr::Bin(BinOp::Mul, _, rhs) if matches!(rhs.as_ref(), Expr::Var("band_mult"))
            )
        {
            writeln!(
                out,
                "{pad}if (prev_coi_band >= 0 && cur_coi_band != prev_coi_band) {{"
            )
            .unwrap();
            writeln!(out, "{pad}    hit_jump = true;").unwrap();
            writeln!(out, "{pad}}}").unwrap();
            writeln!(out, "{pad}prev_coi_band = cur_coi_band;").unwrap();
            writeln!(out, "{pad}if (params.proximity_eps > 0.0) {{").unwrap();
            writeln!(
                out,
                "{pad}    let coi_prox = params.proximity_eps * policy.face_amount;"
            )
            .unwrap();
            writeln!(
                out,
                "{pad}    for (var pbi: u32 = 0u; pbi < (num_bands - 1u); pbi = pbi + 1u) {{"
            )
            .unwrap();
            writeln!(
                out,
                "{pad}        let edge = aux_tables[cell_tbl.banded_coi_offset + (pbi * 2u)];"
            )
            .unwrap();
            writeln!(out, "{pad}        if (abs(nar.x - edge) <= coi_prox) {{").unwrap();
            writeln!(out, "{pad}            hit_jump = true;").unwrap();
            writeln!(out, "{pad}        }}").unwrap();
            writeln!(out, "{pad}    }}").unwrap();
            writeln!(out, "{pad}}}").unwrap();
            self.hits.banded_coi += 1;
        }
    }

    fn after_assign(&mut self, out: &mut String, pad: &str, name: &str) {
        if name == "band_mult" {
            writeln!(out, "{pad}cur_coi_band = i32(bi);").unwrap();
        }
    }
}

fn emit_wgsl_dual_for_schema(schema: &KernelSchema, spec: &KernelSpec) -> String {
    let mut out = String::new();
    out.push_str(
        "// GENERATED BY actuarial-math/src/gpu/kernel_ir.rs (ArithMode::Dual) — DO NOT EDIT BY HAND.\n\
         // Regenerate with:\n\
         //   cargo test -p actuarial-math --lib gpu::kernel_ir::tests::regenerate_gpu_kernel_files -- --ignored\n\
         //\n\
         // Forward-mode AD (vec4<f32> = [primal, t0, t1, t2]) Universal Life inner-loop\n\
         // stochastic reserve compute shader (KernelId::UlStandardGreeks, spec/ad-chunking-and-ul-greeks).\n\
         \n",
    );
    out.push_str(&super::schema::emit_wgsl_ul_greeks_structs(schema));
    out.push('\n');
    super::dual_wgsl::emit_wgsl_dual_vec4_preamble(&mut out);
    let inforce_floor =
        super::schema::fmt_wgsl_f32_const(crate::policy_month::conventions::INFORCE_FLOOR);
    let inforce_floor_decl = format!("const INFORCE_FLOOR: f32 = {inforce_floor};");
    out.push_str(
        "\n\n\
         fn ul_seed_mult(x: vec4<f32>, lk: vec4<u32>, kind: u32) -> vec4<f32> {\n\
             return vec4<f32>(\n\
                 x.x,\n\
                 x.y + select(0.0, x.x, lk.x == kind),\n\
                 x.z + select(0.0, x.x, lk.y == kind),\n\
                 x.w + select(0.0, x.x, lk.z == kind),\n\
             );\n\
         }\n\
         \n\
         @group(0) @binding(0) var<storage, read> policies: array<PolicyInput>;\n\
         @group(0) @binding(1) var<storage, read> scenario_rates: array<vec4<f32>>;\n\
         @group(0) @binding(2) var<storage, read> mortality_table: array<f32>;\n\
         @group(0) @binding(3) var<storage, read_write> agg_ncf: array<vec4<f32>>;\n\
         @group(0) @binding(4) var<uniform> params: Params;\n\
         @group(0) @binding(5) var<storage, read> aux_tables: array<f32>;\n\
         @group(0) @binding(6) var<storage, read> cell_tables: array<CellTables>;\n\
         @group(0) @binding(7) var<storage, read_write> agg_comp: array<vec4<f32>>;\n\
         @group(0) @binding(8) var<storage, read_write> jump_flags: array<atomic<u32>>;\n\
         \n\
         var<workgroup> shared_ncf: array<vec4<f32>, 256>;\n\
         var<workgroup> shared_jump: array<u32, 256>;\n\
         \n",
    );

    let wgsl_hooks = UlWgslHooks { schema };
    let mut env = ScopeStack::new(schema);
    let mut dual_hooks = UlWgslDualStmtHooks {
        hits: DualHookHits::default(),
    };
    let cfg = super::aggregate::WgslTiledMainConfig {
        is_vec4: true,
        shell_indent: "",
        reduce_indent: "            ",
        reduce_body_indent: "    ",
        month_loop_close_indent: "        ",
        post_stride_decls: &[inforce_floor_decl.as_str(), "var any_jump: u32 = 0u;"],
        post_pol_active_decls: &[
            "var hit_jump: bool = false;",
            "var prev_coi_band: i32 = -1;",
        ],
        fold_comment: Some(
            "// Fold Neumaier compensation into agg_ncf in 256-way parallel before readback.",
        ),
    };
    let mut policy_init = String::from(
        "let cell_tbl = cell_tables[min(policy.table_cell_index, params.num_cells - 1u)];\n\n",
    );
    emit_wgsl_dual_stmts(
        &mut policy_init,
        &spec.init_lets,
        8,
        &mut env,
        &wgsl_hooks,
        &mut dual_hooks,
    );
    for sv in &spec.state_vars {
        writeln!(
            policy_init,
            "        var {}: {} = {};",
            sv.name,
            wgsl_type_for_mode(sv.ty, ArithMode::Dual),
            emit_wgsl_dual_expr(&sv.init, &env, &wgsl_hooks)
        )
        .unwrap();
        env.define(sv.name, sv.ty, true);
    }
    policy_init.push_str("\nlet max_months = min(policy.remaining_months, params.max_months);\n\n");

    let mut month_body = String::new();
    env.push();
    env.define("m", Type::U32, false);
    env.define("max_months", Type::U32, false);
    emit_wgsl_dual_stmts(
        &mut month_body,
        &spec.month_body,
        20,
        &mut env,
        &wgsl_hooks,
        &mut dual_hooks,
    );
    env.pop();
    dual_hooks.hits.assert_all_hit("WGSL");

    let mut post_tile_loop = String::new();
    let jump_lane0_lines = [
        "    let wg_jumps = shared_jump[0u] + shared_jump[1u];",
        "    if (wg_jumps > 0u) {",
        "        atomicAdd(&jump_flags[0u], wg_jumps);",
        "    }",
    ];
    super::aggregate::emit_wgsl_workgroup_reduce_256(
        &mut post_tile_loop,
        "    ",
        "shared_jump",
        "any_jump",
        "li == 0u",
        &jump_lane0_lines,
        false,
    );
    post_tile_loop.push('\n');

    super::aggregate::emit_wgsl_tiled_main_256(
        &mut out,
        &cfg,
        &policy_init,
        &month_body,
        "if (hit_jump) {\nany_jump = any_jump + 1u;\n}\n",
        &post_tile_loop,
    );
    out
}

// ── Rust Backend (via shared `gpu::ir::emit_rust`) ──────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RustEmitMode {
    PushVec,
    AccumulateInto,
    DualInto,
}

struct UlRustHooks {
    mode: RustEmitMode,
}

impl RustEmitHooks for UlRustHooks {
    fn emit_call(&self, name: &str, args: &[String]) -> String {
        panic!("UL kernel has no Rust call '{name}' ({} args)", args.len())
    }

    fn emit_ncf(&self, out: &mut String, pad: &str, ncf_expr: &str) {
        match self.mode {
            RustEmitMode::PushVec => {
                writeln!(out, "{pad}gross_benefits += benefits;").unwrap();
                writeln!(out, "{pad}ncf.push({ncf_expr} * weight);").unwrap();
            }
            RustEmitMode::AccumulateInto => {
                writeln!(out, "{pad}gross_benefits += benefits;").unwrap();
                writeln!(out, "{pad}out_ncf[m as usize] += {ncf_expr} * weight;").unwrap();
            }
            RustEmitMode::DualInto => {
                writeln!(out, "{pad}out_ncf[m as usize] += {ncf_expr} * weight;").unwrap();
            }
        }
    }

    fn emit_terminate(&self, out: &mut String, pad: &str) {
        writeln!(out, "{pad}break;").unwrap();
    }

    fn emit_float_lit(&self, v: f64, _width: FloatWidth) -> String {
        fmt_f(v)
    }

    fn emit_const_f(&self, name: &str, width: FloatWidth) -> String {
        if name == "INFORCE_FLOOR" {
            match width {
                FloatWidth::F64 => "crate::policy_month::conventions::INFORCE_FLOOR".to_string(),
                FloatWidth::F32 => {
                    "crate::policy_month::conventions::INFORCE_FLOOR as f32".to_string()
                }
            }
        } else {
            name.to_string()
        }
    }

    fn emit_param(&self, name: &str, width: FloatWidth) -> String {
        let is_float = PARAMS_FIELDS
            .iter()
            .chain(CELL_HEAD_FIELDS.iter())
            .any(|(n, ty)| *n == name && *ty == ScalarType::Float);
        if is_float && width == FloatWidth::F32 {
            format!("params.{name} as f32")
        } else {
            format!("params.{name}")
        }
    }

    fn emit_scenario_rate(&self, width: FloatWidth) -> String {
        match width {
            FloatWidth::F64 => "credited_rates[m as usize] as f64".to_string(),
            FloatWidth::F32 => "credited_rates[m as usize]".to_string(),
        }
    }

    fn emit_scenario_rate_dual(&self) -> String {
        "credited_rates[m as usize]".to_string()
    }

    fn emit_table(&self, name: &str, index: &str, width: FloatWidth) -> String {
        let path = if name == "mortality_table" {
            format!("params.{name}[{index} as usize]")
        } else {
            format!("params.aux.{name}[{index} as usize]")
        };
        match width {
            FloatWidth::F64 => format!("{path} as f64"),
            FloatWidth::F32 => path,
        }
    }

    fn emit_table_len(&self, table_name: &str, _wgsl_param: &str) -> String {
        if table_name == "mortality_table" {
            format!("params.{table_name}.len() as u32")
        } else {
            format!("params.aux.{table_name}.len() as u32")
        }
    }

    fn emit_for_header(&self, var: &str, bound: &str) -> String {
        format!("for {var} in 0_u32..{bound} {{")
    }
}

fn policy_input_rust_type(width: FloatWidth) -> &'static str {
    match width {
        FloatWidth::F64 => "UlPolicyInputF64",
        FloatWidth::F32 => "GpuPolicyInput",
    }
}

fn emit_rust_fn(out: &mut String, spec: &KernelSpec, fn_name: &str, width: FloatWidth) {
    let f = width.rust_type();
    let policy_ty = policy_input_rust_type(width);
    let hooks = UlRustHooks {
        mode: RustEmitMode::PushVec,
    };
    writeln!(
        out,
        "#[allow(\n    clippy::unnecessary_cast,\n    clippy::needless_range_loop,\n    clippy::assign_op_pattern,\n    clippy::double_parens,\n    clippy::manual_is_multiple_of,\n    unused_parens,\n)]\npub fn {fn_name}(\n    policy: &{policy_ty},\n    credited_rates: &[f32],\n    params: &PairProjectionParams<'_>,\n) -> PairCashFlows<{f}> {{"
    )
    .unwrap();

    emit_rust_stmts(out, &spec.init_lets, 4, width, &hooks);
    for sv in &spec.state_vars {
        writeln!(
            out,
            "    let mut {}: {} = {};",
            sv.name,
            rust_type_for_mode(sv.ty, width, ArithMode::Primal),
            emit_rust_expr(&sv.init, width, &hooks),
        )
        .unwrap();
    }
    writeln!(out, "    let weight: {f} = policy.weight;").unwrap();
    writeln!(out, "    let mut gross_benefits: {f} = 0.0;").unwrap();
    writeln!(
        out,
        "    let max_months: u32 = policy.remaining_months.min(credited_rates.len() as u32);"
    )
    .unwrap();
    writeln!(
        out,
        "    let mut ncf: Vec<{f}> = Vec::with_capacity(max_months as usize);"
    )
    .unwrap();
    writeln!(out, "\n    for m in 0..max_months {{").unwrap();
    emit_rust_stmts(out, &spec.month_body, 8, width, &hooks);
    writeln!(out, "    }}\n").unwrap();
    writeln!(
        out,
        "    PairCashFlows {{\n        ncf,\n        gross_benefits: gross_benefits * weight,\n    }}\n}}"
    )
    .unwrap();
}

fn emit_rust_fn_into(out: &mut String, spec: &KernelSpec, fn_name: &str, width: FloatWidth) {
    let f = width.rust_type();
    let policy_ty = policy_input_rust_type(width);
    let hooks = UlRustHooks {
        mode: RustEmitMode::AccumulateInto,
    };
    writeln!(
        out,
        "#[allow(\n    clippy::unnecessary_cast,\n    clippy::needless_range_loop,\n    clippy::assign_op_pattern,\n    clippy::double_parens,\n    clippy::manual_is_multiple_of,\n    unused_parens,\n)]\npub fn {fn_name}(\n    policy: &{policy_ty},\n    credited_rates: &[f32],\n    params: &PairProjectionParams<'_>,\n    out_ncf: &mut [{f}],\n) -> {f} {{"
    )
    .unwrap();

    emit_rust_stmts(out, &spec.init_lets, 4, width, &hooks);
    for sv in &spec.state_vars {
        writeln!(
            out,
            "    let mut {}: {} = {};",
            sv.name,
            rust_type_for_mode(sv.ty, width, ArithMode::Primal),
            emit_rust_expr(&sv.init, width, &hooks),
        )
        .unwrap();
    }
    writeln!(out, "    let weight: {f} = policy.weight;").unwrap();
    writeln!(out, "    let mut gross_benefits: {f} = 0.0;").unwrap();
    writeln!(
        out,
        "    let max_months: u32 = policy\n        .remaining_months\n        .min(credited_rates.len() as u32)\n        .min(out_ncf.len() as u32);"
    )
    .unwrap();
    writeln!(out, "\n    for m in 0..max_months {{").unwrap();
    emit_rust_stmts(out, &spec.month_body, 8, width, &hooks);
    writeln!(out, "    }}\n").unwrap();
    writeln!(out, "    gross_benefits * weight\n}}").unwrap();
}

/// Emit the Rust reference (`f64`) and shader mirror (`f32`) module
/// (`generated_kernel.rs`) from `spec`.
pub fn emit_rust(spec: &KernelSpec) -> String {
    let mut out = String::new();
    out.push_str(
        "// GENERATED BY actuarial-math/src/gpu/kernel_ir.rs — DO NOT EDIT BY HAND.\n\
         // Regenerate with:\n\
         //   cargo test -p actuarial-math --lib gpu::kernel_ir::tests::regenerate_gpu_kernel_files -- --ignored\n\
         \n\
         use super::aggregate::PairCashFlows;\n\
         use super::{GpuPolicyInput, PairProjectionParams, UlPolicyInputF64};\n\
         \n",
    );
    emit_rust_fn(&mut out, spec, "project_pair_ncf_f64", FloatWidth::F64);
    out.push('\n');
    emit_rust_fn_into(&mut out, spec, "project_pair_ncf_f64_into", FloatWidth::F64);
    out.push('\n');
    emit_rust_fn(
        &mut out,
        spec,
        "project_pair_ncf_f32_shader_mirror",
        FloatWidth::F32,
    );
    out
}

struct UlRustDualStmtHooks {
    hits: DualHookHits,
}

impl DualStmtHooks for UlRustDualStmtHooks {
    fn before_let(&mut self, out: &mut String, pad: &str, name: &str) {
        if name == "av_bop" {
            writeln!(
                out,
                "{pad}lapse_rate = ul_seed_mult(lapse_rate, lane_kind, {UL_LANE_LAPSE}_u32);"
            )
            .unwrap();
            self.hits.lapse += 1;
        } else if name == "coi_per_unit" {
            writeln!(
                out,
                "{pad}coi_rate = ul_seed_mult(coi_rate, lane_kind, {UL_LANE_COI_SCALE}_u32);"
            )
            .unwrap();
            self.hits.coi += 1;
        }
    }

    fn wrap_let_rhs(&mut self, name: &str, rhs: String) -> String {
        if name == "qx" {
            self.hits.mortality += 1;
            format!("ul_seed_mult({rhs}, lane_kind, {UL_LANE_MORTALITY}_u32)")
        } else if name == "expense_per_unit" {
            self.hits.expense += 1;
            format!("ul_seed_mult({rhs}, lane_kind, {UL_LANE_EXPENSE_SCALE}_u32)")
        } else {
            rhs
        }
    }

    fn after_let(&mut self, out: &mut String, pad: &str, name: &str) {
        if name == "num_bands" {
            writeln!(
                out,
                "{pad}let mut cur_coi_band: i32 = (num_bands - 1_u32) as i32;"
            )
            .unwrap();
        } else if name == "terminated" {
            writeln!(
                out,
                "{pad}if terminated || (nlg_active != nlg_active_bop) {{"
            )
            .unwrap();
            writeln!(out, "{pad}    hit_jump = true;").unwrap();
            writeln!(out, "{pad}}}").unwrap();
            writeln!(out, "{pad}if proximity_eps > 0.0 {{").unwrap();
            writeln!(
                out,
                "{pad}    let prox_band = proximity_eps * policy.face_amount;"
            )
            .unwrap();
            writeln!(out, "{pad}    if (!lapse_protected && av.val > 0.0 && av.val <= prox_band) || (policy.has_nlg == 1_u32 && shadow_av.val > 0.0 && shadow_av.val <= prox_band) {{").unwrap();
            writeln!(out, "{pad}        hit_jump = true;").unwrap();
            writeln!(out, "{pad}    }}").unwrap();
            writeln!(out, "{pad}}}").unwrap();
            self.hits.discontinuity += 1;
        }
    }

    fn before_assign(&mut self, out: &mut String, pad: &str, name: &str, expr: &Expr) {
        if name == "coi_rate"
            && matches!(
                expr,
                Expr::Bin(BinOp::Mul, _, rhs) if matches!(rhs.as_ref(), Expr::Var("band_mult"))
            )
        {
            writeln!(
                out,
                "{pad}if prev_coi_band >= 0 && cur_coi_band != prev_coi_band {{"
            )
            .unwrap();
            writeln!(out, "{pad}    hit_jump = true;").unwrap();
            writeln!(out, "{pad}}}").unwrap();
            writeln!(out, "{pad}prev_coi_band = cur_coi_band;").unwrap();
            writeln!(out, "{pad}if proximity_eps > 0.0 {{").unwrap();
            writeln!(
                out,
                "{pad}    let coi_prox = proximity_eps * policy.face_amount;"
            )
            .unwrap();
            writeln!(out, "{pad}    for pbi in 0_u32..(num_bands - 1_u32) {{").unwrap();
            writeln!(
                out,
                "{pad}        let edge = params.aux.banded_coi_table[(pbi * 2_u32) as usize] as f64;"
            )
            .unwrap();
            writeln!(out, "{pad}        if (nar.val - edge).abs() <= coi_prox {{").unwrap();
            writeln!(out, "{pad}            hit_jump = true;").unwrap();
            writeln!(out, "{pad}        }}").unwrap();
            writeln!(out, "{pad}    }}").unwrap();
            writeln!(out, "{pad}}}").unwrap();
            self.hits.banded_coi += 1;
        }
    }

    fn after_assign(&mut self, out: &mut String, pad: &str, name: &str) {
        if name == "band_mult" {
            writeln!(out, "{pad}cur_coi_band = bi as i32;").unwrap();
        }
    }
}

/// Emit the Rust `Dual<f64, 3>` reference module (`generated_ul_greeks_kernel.rs`)
/// from `spec` (`spec/ad-chunking-and-ul-greeks` REQ-202).
pub fn emit_ul_greeks_rust(spec: &KernelSpec) -> String {
    let schema = super::schema::ul_kernel_schema();
    let mut env = ScopeStack::new(&schema);
    let rust_hooks = UlRustHooks {
        mode: RustEmitMode::DualInto,
    };
    let mut dual_hooks = UlRustDualStmtHooks {
        hits: DualHookHits::default(),
    };
    let mut out = String::new();
    out.push_str(
        "// GENERATED BY actuarial-math/src/gpu/kernel_ir.rs (ArithMode::Dual) — DO NOT EDIT BY HAND.\n\
         // Regenerate with:\n\
         //   cargo test -p actuarial-math --lib gpu::kernel_ir::tests::regenerate_gpu_kernel_files -- --ignored\n\
         \n\
         use super::{PairProjectionParams, UlPolicyInputF64};\n\
         use crate::ad::Dual;\n\
         \n\
         type D3 = Dual<f64, 3>;\n\
         \n\
         #[inline]\n\
         fn ul_seed_mult(x: Dual<f64, 3>, lane_kind: [u32; 3], target: u32) -> Dual<f64, 3> {\n\
             Dual {\n\
                 val: x.val,\n\
                 d: [\n\
                     x.d[0] + if lane_kind[0] == target { x.val } else { 0.0 },\n\
                     x.d[1] + if lane_kind[1] == target { x.val } else { 0.0 },\n\
                     x.d[2] + if lane_kind[2] == target { x.val } else { 0.0 },\n\
                 ],\n\
             }\n\
         }\n\
         \n\
         #[allow(\n\
             clippy::unnecessary_cast,\n\
             clippy::needless_range_loop,\n\
             clippy::assign_op_pattern,\n\
             clippy::double_parens,\n\
             clippy::manual_is_multiple_of,\n\
             unused_parens,\n\
         )]\n\
         pub fn project_pair_ncf_dual_f64_into(\n\
             policy: &UlPolicyInputF64,\n\
             credited_rates: &[Dual<f64, 3>],\n\
             params: &PairProjectionParams<'_>,\n\
             lane_kind: [u32; 3],\n\
             proximity_eps: f64,\n\
             out_ncf: &mut [Dual<f64, 3>],\n\
         ) -> bool {\n",
    );
    emit_rust_dual_stmts(
        &mut out,
        &spec.init_lets,
        4,
        &mut env,
        &rust_hooks,
        &mut dual_hooks,
    );
    for sv in &spec.state_vars {
        writeln!(
            out,
            "    let mut {}: {} = {};",
            sv.name,
            rust_type_for_mode(sv.ty, FloatWidth::F64, ArithMode::Dual),
            emit_rust_dual_expr(&sv.init, &env, &rust_hooks),
        )
        .unwrap();
        env.define(sv.name, sv.ty, true);
    }
    writeln!(out, "    let weight: f64 = policy.weight;").unwrap();
    writeln!(out, "    let mut hit_jump: bool = false;").unwrap();
    writeln!(out, "    let mut prev_coi_band: i32 = -1;").unwrap();
    writeln!(
        out,
        "    let max_months: u32 = policy\n        .remaining_months\n        .min(credited_rates.len() as u32)\n        .min(out_ncf.len() as u32);"
    )
    .unwrap();
    writeln!(out, "\n    for m in 0..max_months {{").unwrap();
    env.push();
    env.define("m", Type::U32, false);
    env.define("max_months", Type::U32, false);
    emit_rust_dual_stmts(
        &mut out,
        &spec.month_body,
        8,
        &mut env,
        &rust_hooks,
        &mut dual_hooks,
    );
    env.pop();
    dual_hooks.hits.assert_all_hit("Rust");
    writeln!(out, "    }}\n    hit_jump\n}}").unwrap();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn gpu_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/gpu")
    }

    /// CI drift gate: checked-in `inner_loop.wgsl` must match `emit_wgsl(&ul_kernel_spec())`.
    #[test]
    fn generated_wgsl_matches_ir() {
        let expected = emit_wgsl(&ul_kernel_spec());
        let actual = include_str!("inner_loop.wgsl");
        assert_eq!(
            actual, expected,
            "inner_loop.wgsl drifted from kernel_ir.rs; run \
             `cargo test -p actuarial-math --lib gpu::kernel_ir::tests::regenerate_gpu_kernel_files -- --ignored`"
        );
    }

    /// CI drift gate: checked-in `generated_kernel.rs` must match `emit_rust(&ul_kernel_spec())`.
    #[test]
    fn generated_rust_matches_ir() {
        let expected = emit_rust(&ul_kernel_spec());
        let actual = include_str!("generated_kernel.rs");
        assert_eq!(
            actual, expected,
            "generated_kernel.rs drifted from kernel_ir.rs; run \
             `cargo test -p actuarial-math --lib gpu::kernel_ir::tests::regenerate_gpu_kernel_files -- --ignored`"
        );
    }

    #[test]
    fn static_ir_validator_accepts_ul_kernel_and_rejects_malformed_ir() {
        let schema = crate::gpu::schema::ul_kernel_schema();
        let valid = ul_kernel_spec();
        validate_kernel_ir(&schema, &valid).expect("UL kernel IR must validate");

        // 1. Undefined variable
        let bad_var = KernelSpec {
            init_lets: vec![],
            state_vars: vec![],
            month_body: vec![Stmt::Let {
                name: "x",
                expr: var("does_not_exist"),
            }],
        };
        assert!(
            validate_kernel_ir(&schema, &bad_var)
                .unwrap_err()
                .to_string()
                .contains("undefined variable 'does_not_exist'")
        );

        // 2. Assignment to immutable `let`
        let bad_assign = KernelSpec {
            init_lets: vec![Stmt::Let {
                name: "immutable_x",
                expr: lit_f(1.0),
            }],
            state_vars: vec![],
            month_body: vec![Stmt::Assign {
                name: "immutable_x",
                expr: lit_f(2.0),
            }],
        };
        assert!(
            validate_kernel_ir(&schema, &bad_assign)
                .unwrap_err()
                .to_string()
                .contains("immutable binding 'immutable_x'")
        );

        // 3. Unknown policy field
        let bad_field = KernelSpec {
            init_lets: vec![],
            state_vars: vec![],
            month_body: vec![Stmt::Let {
                name: "x",
                expr: Expr::Policy("phantom_field"),
            }],
        };
        assert!(
            validate_kernel_ir(&schema, &bad_field)
                .unwrap_err()
                .to_string()
                .contains("unknown policy field 'phantom_field'")
        );

        // 4. Policy field type mismatch
        let bad_field_ty = KernelSpec {
            init_lets: vec![],
            state_vars: vec![],
            month_body: vec![Stmt::Var {
                name: "x",
                ty: Type::U32,
                expr: Expr::Policy("account_value"),
            }],
        };
        assert!(
            validate_kernel_ir(&schema, &bad_field_ty)
                .unwrap_err()
                .to_string()
                .contains("declared U32, initializer has type Float")
        );

        // 5. Unknown aux table & non-U32 table index
        let bad_table = KernelSpec {
            init_lets: vec![],
            state_vars: vec![],
            month_body: vec![Stmt::Let {
                name: "x",
                expr: Expr::Table {
                    name: "ghost_table",
                    index: Box::new(lit_u(0)),
                },
            }],
        };
        assert!(
            validate_kernel_ir(&schema, &bad_table)
                .unwrap_err()
                .to_string()
                .contains("unknown lookup table 'ghost_table'")
        );

        let bad_idx = KernelSpec {
            init_lets: vec![],
            state_vars: vec![],
            month_body: vec![Stmt::Let {
                name: "x",
                expr: Expr::Table {
                    name: "lapse_table",
                    index: Box::new(lit_f(0.0)),
                },
            }],
        };
        assert!(
            validate_kernel_ir(&schema, &bad_idx)
                .unwrap_err()
                .to_string()
                .contains("index must be U32")
        );

        // 6. Binary operand type mismatch & non-Bool if condition
        let bad_bin = KernelSpec {
            init_lets: vec![],
            state_vars: vec![],
            month_body: vec![Stmt::Let {
                name: "x",
                expr: add(lit_f(1.0), lit_u(1)),
            }],
        };
        assert!(
            validate_kernel_ir(&schema, &bad_bin)
                .unwrap_err()
                .to_string()
                .contains("operand type mismatch")
        );

        let bad_if = KernelSpec {
            init_lets: vec![],
            state_vars: vec![],
            month_body: vec![Stmt::If {
                cond: lit_u(1),
                then_body: vec![],
                else_body: vec![],
            }],
        };
        assert!(
            validate_kernel_ir(&schema, &bad_if)
                .unwrap_err()
                .to_string()
                .contains("if condition must be Bool")
        );

        // 7. Break outside loop (in init_lets)
        let bad_break = KernelSpec {
            init_lets: vec![Stmt::Break],
            state_vars: vec![],
            month_body: vec![],
        };
        assert!(
            validate_kernel_ir(&schema, &bad_break)
                .unwrap_err()
                .to_string()
                .contains("break statement is only valid inside a loop")
        );
    }

    /// CI drift gate: checked-in `ul_greeks_inner_loop.wgsl` must match `emit_ul_greeks_wgsl(&ul_kernel_spec())`.
    #[test]
    fn generated_ul_greeks_wgsl_matches_ir() {
        let expected = emit_ul_greeks_wgsl(&ul_kernel_spec());
        let actual = include_str!("ul_greeks_inner_loop.wgsl");
        assert_eq!(
            actual, expected,
            "ul_greeks_inner_loop.wgsl drifted from kernel_ir.rs; run \
             `cargo test -p actuarial-math --lib gpu::kernel_ir::tests::regenerate_gpu_kernel_files -- --ignored`"
        );
    }

    /// CI drift gate: checked-in `generated_ul_greeks_kernel.rs` must match `emit_ul_greeks_rust(&ul_kernel_spec())`.
    #[test]
    fn generated_ul_greeks_rust_matches_ir() {
        let expected = emit_ul_greeks_rust(&ul_kernel_spec());
        let actual = include_str!("generated_ul_greeks_kernel.rs");
        assert_eq!(
            actual, expected,
            "generated_ul_greeks_kernel.rs drifted from kernel_ir.rs; run \
             `cargo test -p actuarial-math --lib gpu::kernel_ir::tests::regenerate_gpu_kernel_files -- --ignored`"
        );
    }

    /// Verify generated `project_pair_ncf_dual_f64_into` reproduces primal `f64`
    /// NCF at 0-ULP on a smooth policy (zero jumps) and flags termination jumps.
    #[test]
    fn generated_ul_greeks_kernel_matches_primal_and_flags_termination_jump() {
        use crate::ad::Dual;
        use crate::gpu::generated_kernel::project_pair_ncf_f64_into;
        use crate::gpu::generated_ul_greeks_kernel::project_pair_ncf_dual_f64_into;
        use crate::gpu::{AuxTableRefs, PairProjectionParams, UlPolicyInputF64};

        let mort = vec![0.0008_f32; 1440];
        let lapse = vec![0.005_f32; 120];
        let params = PairProjectionParams {
            mortality_table: &mort,
            aux: AuxTableRefs {
                lapse_table: &lapse,
                ..AuxTableRefs::default()
            },
            corridor_factor: 1.5,
            coi_discount_rate_monthly: 0.0,
            expense_rate_monthly: 0.0005,
        };
        let rates_f32 = vec![0.0035_f32; 24];
        let rates_dual: Vec<Dual<f64, 3>> = rates_f32
            .iter()
            .map(|&r| Dual {
                val: r as f64,
                d: [0.0, 0.0, 1.0],
            })
            .collect();

        let smooth = UlPolicyInputF64 {
            account_value: 50_000.0,
            face_amount: 200_000.0,
            premium_monthly: 400.0,
            attained_age_months: 480,
            remaining_months: 24,
            policy_month: 12,
            weight: 1.0,
            expense_per_policy_monthly: 10.0,
            ..UlPolicyInputF64::default()
        };
        let mut primal_ncf = vec![0.0_f64; 24];
        project_pair_ncf_f64_into(&smooth, &rates_f32, &params, &mut primal_ncf);
        let mut dual_ncf = vec![Dual::<f64, 3>::zero(); 24];
        let smooth_jump = project_pair_ncf_dual_f64_into(
            &smooth,
            &rates_dual,
            &params,
            [UL_LANE_MORTALITY, UL_LANE_LAPSE, UL_LANE_RATE_PATH],
            0.0,
            &mut dual_ncf,
        );
        assert!(!smooth_jump, "smooth UL policy must not flag jump");
        for m in 0..24 {
            assert_eq!(dual_ncf[m].val.to_bits(), primal_ncf[m].to_bits(), "m={m}");
        }
        assert!(dual_ncf.iter().any(|d| d.d[0].abs() > 0.0));
        assert!(dual_ncf.iter().any(|d| d.d[1].abs() > 0.0));
        assert!(dual_ncf.iter().any(|d| d.d[2].abs() > 0.0));

        let thin = UlPolicyInputF64 {
            account_value: 100.0,
            face_amount: 400_000.0,
            premium_monthly: 0.0,
            ..smooth
        };
        let mut thin_ncf = vec![Dual::<f64, 3>::zero(); 24];
        let thin_jump = project_pair_ncf_dual_f64_into(
            &thin,
            &rates_dual,
            &params,
            [UL_LANE_MORTALITY, UL_LANE_COI_SCALE, UL_LANE_EXPENSE_SCALE],
            0.0,
            &mut thin_ncf,
        );
        assert!(thin_jump, "exhausted UL policy must flag jump");
    }

    /// Regenerates `inner_loop.wgsl`, `generated_kernel.rs`, `generated_schema.rs`,
    /// `ul_greeks_inner_loop.wgsl`, and `generated_ul_greeks_kernel.rs`
    /// from `ul_kernel_schema()` and `ul_kernel_spec()`.
    #[test]
    #[ignore = "explicit codegen command; run with -- --ignored"]
    fn regenerate_gpu_kernel_files() {
        let schema = crate::gpu::schema::ul_kernel_schema();
        let spec = ul_kernel_spec();
        let wgsl = emit_wgsl_for_schema(&schema, &spec);
        let dir = gpu_dir();
        std::fs::write(dir.join("inner_loop.wgsl"), &wgsl).expect("write inner_loop.wgsl");
        std::fs::write(dir.join("generated_kernel.rs"), emit_rust(&spec))
            .expect("write generated_kernel.rs");
        std::fs::write(
            dir.join("generated_schema.rs"),
            crate::gpu::schema::emit_schema_rust(&schema, &wgsl),
        )
        .expect("write generated_schema.rs");
        std::fs::write(
            dir.join("ul_greeks_inner_loop.wgsl"),
            emit_wgsl_for_schema_mode(&schema, &spec, ArithMode::Dual),
        )
        .expect("write ul_greeks_inner_loop.wgsl");
        std::fs::write(
            dir.join("generated_ul_greeks_kernel.rs"),
            emit_ul_greeks_rust(&spec),
        )
        .expect("write generated_ul_greeks_kernel.rs");
    }
}
