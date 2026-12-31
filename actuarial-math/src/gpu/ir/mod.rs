//! Shared GPU kernel IR core (`actuarial-math/src/gpu/ir/`, Issue #605).
//!
//! Single concrete expression and statement AST shared across product GPU
//! reserve kernels, with schema-backed policy-field validation, static
//! finiteness/nonzero-divisor analysis, and dual WGSL / Rust emitters
//! parameterized by target hooks.

use std::collections::HashMap;
use std::fmt;

use super::schema::{GpuFieldType, GpuStructDef, KernelSchema, ScalarType};

pub mod emit_rust;
pub mod emit_wgsl;
pub mod validate;

/// Error returned when mechanic assembly or static IR validation fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrValidationError {
    pub message: String,
}

impl IrValidationError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for IrValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for IrValidationError {}

/// Arithmetic execution mode for IR emission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArithMode {
    /// Standard primal scalar (`f32` in WGSL, `f64`/`f32` in Rust).
    Primal,
    /// Forward-mode 3-lane dual (`vec4<f32>` in WGSL, `Dual<f64, 3>` in Rust).
    Dual,
}

/// Scalar floating-point precision for Rust host-mirror emission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FloatWidth {
    F32,
    F64,
}

impl FloatWidth {
    pub const fn rust_type(self) -> &'static str {
        match self {
            Self::F32 => "f32",
            Self::F64 => "f64",
        }
    }
}

/// Scalar or small-tuple value type for local variable and helper declarations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IrType {
    Float,
    U32,
    Bool,
    Vec2,
}

impl From<ScalarType> for IrType {
    fn from(s: ScalarType) -> Self {
        match s {
            ScalarType::Float => Self::Float,
            ScalarType::U32 => Self::U32,
        }
    }
}

/// Binary arithmetic, bitwise, and min/max operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Max,
    Min,
    Pow,
    BitAnd,
    BitOr,
    Shl,
    Shr,
}

/// Scalar comparison operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CmpOp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

/// Boolean logical operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogicOp {
    And,
    Or,
}

/// Unary expression operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnaryOp {
    Not,
    Neg,
    Abs,
    Exp,
    Ln,
    Sqrt,
    /// First element of a `Vec2` (`x` in WGSL, `.0` in Rust).
    Field0,
    /// Second element of a `Vec2` (`y` in WGSL, `.1` in Rust).
    Field1,
    /// Cast a `u32` expression to the target float scalar (`f32` in WGSL, `f32`/`f64` in Rust).
    U32ToFloat,
}

/// Target-neutral scalar expression AST.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    LitF(f64),
    LitU(u32),
    LitBool(bool),
    /// Named float constant emitted into both WGSL and Rust (e.g. `INFORCE_FLOOR`).
    ConstF(&'static str),
    /// Named `u32` constant emitted verbatim into both WGSL and Rust (e.g. `FLAG_DEPLETED`).
    ConstU(&'static str),
    Var(&'static str),
    /// Named scalar field on the policy struct (`policy.<field>`), validated against
    /// [`PolicyFieldCatalog`] built from `gpu::schema`.
    Policy(&'static str),
    /// Named kernel parameter field (`params.<field>` or `cell_tbl.<field>`).
    Param(&'static str),
    /// Current month's scenario rate (e.g. UL credited rate).
    ScenarioRate,
    /// Read-only lookup table access (`table[index]`), returning `IrType::Float`.
    Table {
        name: &'static str,
        index: Box<Expr>,
    },
    /// Length of a read-only lookup table (`u32`).
    TableLen {
        table_name: &'static str,
        wgsl_param: &'static str,
    },
    Bin(BinOp, Box<Expr>, Box<Expr>),
    Cmp(CmpOp, Box<Expr>, Box<Expr>),
    Logic(LogicOp, Box<Expr>, Box<Expr>),
    Unary(UnaryOp, Box<Expr>),
    Select {
        cond: Box<Expr>,
        if_true: Box<Expr>,
        if_false: Box<Expr>,
    },
    /// Clamped scalar `clamp(val, lo, hi)`.
    Clamp {
        val: Box<Expr>,
        lo: Box<Expr>,
        hi: Box<Expr>,
    },
    /// 2-element float pair (`vec2<f32>` in WGSL, `(f32, f32)` / `(f64, f64)` in Rust).
    Vec2(Box<Expr>, Box<Expr>),
    /// Element read `array[idx]` from a per-thread fixed-size ring/cohort buffer.
    ArrayGet {
        array: &'static str,
        idx: Box<Expr>,
    },
    /// Product helper or target intrinsic call validated via [`CallContract`].
    Call {
        name: &'static str,
        args: Vec<Expr>,
    },
}

/// Target-neutral imperative statement AST.
#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    Comment(&'static str),
    Let {
        name: &'static str,
        expr: Expr,
    },
    Var {
        name: &'static str,
        ty: IrType,
        expr: Expr,
    },
    Assign {
        name: &'static str,
        expr: Expr,
    },
    ArrayAssign {
        array: &'static str,
        idx: Expr,
        expr: Expr,
    },
    If {
        cond: Expr,
        then_body: Vec<Stmt>,
        else_body: Vec<Stmt>,
    },
    /// Counted `u32` loop `for var in 0..end`.
    For {
        var: &'static str,
        end: Expr,
        body: Vec<Stmt>,
    },
    Break,
    Block(Vec<Stmt>),
    /// Return a value from a [`HelperFn`].
    Return(Expr),
    /// Product-specific target intrinsic statement validated via [`IntrinsicContract`].
    Intrinsic {
        name: &'static str,
        args: Vec<Expr>,
    },
    /// Emit monthly net cash flow via target hook.
    EmitNcf {
        ncf: Expr,
    },
    /// Terminate policy projection early via target hook.
    Terminate,
}

/// Single-source helper function emitted into both WGSL (`f32`) and Rust (`f32`/`f64`).
#[derive(Debug, Clone)]
pub struct HelperFn {
    pub name_wgsl: &'static str,
    pub name_rust: &'static str,
    pub params: Vec<(&'static str, IrType)>,
    pub ret_ty: IrType,
    pub body: Vec<Stmt>,
}

/// Mandatory finiteness contract enforced statically on every kernel mechanic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinitenessContract {
    BoundedCashFlow {
        envelope_description: &'static str,
        preserves_f32_finite: bool,
    },
}

/// Static finiteness, arity, and nonzero-output contract for an [`Expr::Call`].
///
/// Every helper call or target intrinsic invoked from IR must declare a
/// `CallContract` so the static validator enforces finiteness end-to-end rather
/// than treating calls as opaque escape hatches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallContract {
    pub name: &'static str,
    pub arg_count: usize,
    pub preserves_finite: bool,
    pub always_nonzero: bool,
}

impl CallContract {
    pub const fn finite(name: &'static str, arg_count: usize) -> Self {
        Self {
            name,
            arg_count,
            preserves_finite: true,
            always_nonzero: false,
        }
    }
}

/// Lexical type environment required by [`ArithMode::Dual`] emitters to
/// distinguish dual-lifted `Float` expressions from scalar `U32` / `Bool`.
pub trait DualTypeEnv {
    fn expr_type(&self, expr: &Expr) -> IrType;
    fn push_scope(&mut self);
    fn pop_scope(&mut self);
    fn define(&mut self, name: &'static str, ty: IrType, mutable: bool);
}

/// Optional statement-level AD hooks (tangent seeding and discontinuity
/// tracking) invoked during [`ArithMode::Dual`] statement emission.
pub trait DualStmtHooks {
    fn before_let(&mut self, _out: &mut String, _pad: &str, _name: &str) {}
    fn wrap_let_rhs(&mut self, _name: &str, rhs: String) -> String {
        rhs
    }
    fn after_let(&mut self, _out: &mut String, _pad: &str, _name: &str) {}
    fn before_assign(&mut self, _out: &mut String, _pad: &str, _name: &str, _expr: &Expr) {}
    fn after_assign(&mut self, _out: &mut String, _pad: &str, _name: &str) {}
}

/// Static arity and finiteness contract for a [`Stmt::Intrinsic`].
///
/// Every target intrinsic statement invoked from IR must declare an
/// `IntrinsicContract` so the static validator enforces finiteness end-to-end
/// rather than treating intrinsics as opaque escape hatches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntrinsicContract {
    pub name: &'static str,
    pub arg_count: usize,
    pub preserves_finite: bool,
}

impl IntrinsicContract {
    pub const fn finite(name: &'static str, arg_count: usize) -> Self {
        Self {
            name,
            arg_count,
            preserves_finite: true,
        }
    }
}

/// Zero-sized no-op [`DualStmtHooks`] for Dual kernels without statement-level AD hooks.
pub struct NoopDualStmtHooks;

impl DualStmtHooks for NoopDualStmtHooks {}

/// Schema-backed catalog of valid scalar policy field names and types.
///
/// Built directly from [`GpuStructDef`] in `gpu::schema` so [`Expr::Policy`]
/// references are checked against the authoritative struct layout at IR
/// validation time.
#[derive(Debug, Clone, Default)]
pub struct PolicyFieldCatalog {
    fields: HashMap<&'static str, IrType>,
}

impl PolicyFieldCatalog {
    /// Construct a catalog of all scalar (`f32` / `u32`) fields from a
    /// [`GpuStructDef`]. Packed `vec4` fields are omitted because `Expr::Policy`
    /// addresses scalar fields with identical names in WGSL and Rust.
    pub fn from_gpu_struct(def: &GpuStructDef) -> Self {
        let mut fields = HashMap::new();
        for f in def.fields {
            let ty = match f.ty {
                GpuFieldType::F32 => Some(IrType::Float),
                GpuFieldType::U32 => Some(IrType::U32),
                GpuFieldType::Vec4F32 | GpuFieldType::Vec4U32 => None,
            };
            if let Some(ty) = ty {
                fields.insert(f.name, ty);
            }
        }
        Self { fields }
    }

    /// Construct a catalog of all policy fields from a [`KernelSchema`].
    pub fn from_kernel_schema(schema: &KernelSchema) -> Self {
        let mut fields = HashMap::with_capacity(schema.policy_fields.len());
        for f in &schema.policy_fields {
            fields.insert(f.name, IrType::from(f.ty));
        }
        Self { fields }
    }

    /// Construct a catalog from an explicit slice of `(name, IrType)` entries.
    pub fn from_entries(entries: &[(&'static str, IrType)]) -> Self {
        let mut fields = HashMap::with_capacity(entries.len());
        for &(name, ty) in entries {
            fields.insert(name, ty);
        }
        Self { fields }
    }

    pub fn field_type(&self, name: &str) -> Option<IrType> {
        self.fields.get(name).copied()
    }
}

/// Format an `f64` literal cleanly with an explicit decimal point or exponent
/// so both WGSL and Rust parse it as a float literal.
pub fn fmt_f(v: f64) -> String {
    let s = format!("{v}");
    if s.contains('.') || s.contains('e') || s.contains('E') {
        s
    } else {
        format!("{s}.0")
    }
}

/// Concise AST builder functions for authoring kernel mechanics.
pub mod builders {
    use super::{BinOp, CmpOp, Expr, LogicOp, Stmt, UnaryOp};

    pub fn lit_f(v: f64) -> Expr {
        Expr::LitF(v)
    }
    pub fn lit_u(v: u32) -> Expr {
        Expr::LitU(v)
    }
    pub fn lit_bool(v: bool) -> Expr {
        Expr::LitBool(v)
    }
    pub fn const_f(name: &'static str) -> Expr {
        Expr::ConstF(name)
    }
    pub fn const_u(name: &'static str) -> Expr {
        Expr::ConstU(name)
    }
    pub fn var(name: &'static str) -> Expr {
        Expr::Var(name)
    }
    pub fn pol(name: &'static str) -> Expr {
        Expr::Policy(name)
    }
    pub fn bin(op: BinOp, a: Expr, b: Expr) -> Expr {
        Expr::Bin(op, Box::new(a), Box::new(b))
    }
    pub fn cmp(op: CmpOp, a: Expr, b: Expr) -> Expr {
        Expr::Cmp(op, Box::new(a), Box::new(b))
    }
    pub fn add(a: Expr, b: Expr) -> Expr {
        bin(BinOp::Add, a, b)
    }
    pub fn sub(a: Expr, b: Expr) -> Expr {
        bin(BinOp::Sub, a, b)
    }
    pub fn mul(a: Expr, b: Expr) -> Expr {
        bin(BinOp::Mul, a, b)
    }
    pub fn div(a: Expr, b: Expr) -> Expr {
        bin(BinOp::Div, a, b)
    }
    pub fn mod_e(a: Expr, b: Expr) -> Expr {
        bin(BinOp::Mod, a, b)
    }
    pub fn max_e(a: Expr, b: Expr) -> Expr {
        bin(BinOp::Max, a, b)
    }
    pub fn min_e(a: Expr, b: Expr) -> Expr {
        bin(BinOp::Min, a, b)
    }
    pub fn bit_and(a: Expr, b: Expr) -> Expr {
        bin(BinOp::BitAnd, a, b)
    }
    pub fn bit_or(a: Expr, b: Expr) -> Expr {
        bin(BinOp::BitOr, a, b)
    }
    pub fn shl(a: Expr, b: Expr) -> Expr {
        bin(BinOp::Shl, a, b)
    }
    pub fn shr(a: Expr, b: Expr) -> Expr {
        bin(BinOp::Shr, a, b)
    }
    pub fn lt(a: Expr, b: Expr) -> Expr {
        cmp(CmpOp::Lt, a, b)
    }
    pub fn le(a: Expr, b: Expr) -> Expr {
        cmp(CmpOp::Le, a, b)
    }
    pub fn gt(a: Expr, b: Expr) -> Expr {
        cmp(CmpOp::Gt, a, b)
    }
    pub fn ge(a: Expr, b: Expr) -> Expr {
        cmp(CmpOp::Ge, a, b)
    }
    pub fn eq(a: Expr, b: Expr) -> Expr {
        cmp(CmpOp::Eq, a, b)
    }
    pub fn ne(a: Expr, b: Expr) -> Expr {
        cmp(CmpOp::Ne, a, b)
    }
    pub fn and(a: Expr, b: Expr) -> Expr {
        Expr::Logic(LogicOp::And, Box::new(a), Box::new(b))
    }
    pub fn or(a: Expr, b: Expr) -> Expr {
        Expr::Logic(LogicOp::Or, Box::new(a), Box::new(b))
    }
    pub fn not(a: Expr) -> Expr {
        Expr::Unary(UnaryOp::Not, Box::new(a))
    }
    pub fn neg(a: Expr) -> Expr {
        Expr::Unary(UnaryOp::Neg, Box::new(a))
    }
    pub fn abs_e(a: Expr) -> Expr {
        Expr::Unary(UnaryOp::Abs, Box::new(a))
    }
    pub fn exp_e(a: Expr) -> Expr {
        Expr::Unary(UnaryOp::Exp, Box::new(a))
    }
    pub fn ln_e(a: Expr) -> Expr {
        Expr::Unary(UnaryOp::Ln, Box::new(a))
    }
    pub fn sqrt_e(a: Expr) -> Expr {
        Expr::Unary(UnaryOp::Sqrt, Box::new(a))
    }
    pub fn pow_e(a: Expr, b: Expr) -> Expr {
        bin(BinOp::Pow, a, b)
    }
    pub fn to_f(x: Expr) -> Expr {
        Expr::Unary(UnaryOp::U32ToFloat, Box::new(x))
    }
    pub fn vec2_e(a: Expr, b: Expr) -> Expr {
        Expr::Vec2(Box::new(a), Box::new(b))
    }
    pub fn f0(a: Expr) -> Expr {
        Expr::Unary(UnaryOp::Field0, Box::new(a))
    }
    pub fn f1(a: Expr) -> Expr {
        Expr::Unary(UnaryOp::Field1, Box::new(a))
    }
    pub fn ret_s(expr: Expr) -> Stmt {
        Stmt::Return(expr)
    }
    pub fn let_s(name: &'static str, expr: Expr) -> Stmt {
        Stmt::Let { name, expr }
    }
    pub fn select_e(cond: Expr, if_true: Expr, if_false: Expr) -> Expr {
        Expr::Select {
            cond: Box::new(cond),
            if_true: Box::new(if_true),
            if_false: Box::new(if_false),
        }
    }
    pub fn clamp_e(val: Expr, lo: Expr, hi: Expr) -> Expr {
        Expr::Clamp {
            val: Box::new(val),
            lo: Box::new(lo),
            hi: Box::new(hi),
        }
    }
    pub fn arr_get(array: &'static str, idx: Expr) -> Expr {
        Expr::ArrayGet {
            array,
            idx: Box::new(idx),
        }
    }
    pub fn arr_set(array: &'static str, idx: Expr, expr: Expr) -> Stmt {
        Stmt::ArrayAssign { array, idx, expr }
    }
    pub fn call(name: &'static str, args: Vec<Expr>) -> Expr {
        Expr::Call { name, args }
    }
    pub fn intrinsic(name: &'static str, args: Vec<Expr>) -> Stmt {
        Stmt::Intrinsic { name, args }
    }
}
