//! Single-source-of-truth schema for GPU inner-loop reserve kernels (Issue #423).
//!
//! Declares per-policy inputs, auxiliary lookup tables, and uniform parameter
//! layout once per kernel family. Pure-Rust emitters generate:
//! - `actuarial-math/src/gpu/generated_schema.rs`:
//!   - [`UlPolicyInputF64`] (canonical `f64` wire & CPU reference input, binary LE codec,
//!     and narrowing [`UlPolicyInputF64::to_gpu_f32`]),
//!   - [`GpuPolicyInput`] (`#[repr(C)]`, `bytemuck::Pod`, 16-byte aligned),
//!   - [`GpuParams`] (`#[repr(C)]`, `bytemuck::Pod`, 16-byte aligned),
//!   - [`AuxTableSet`] / [`AuxTableRefs`] / [`AuxTableOffsets`] (owned + borrowed
//!     table containers, GPU contiguous packer, binary LE codec),
//!   - Typed field & table enums (`UlPolicyField`, `UlAuxTable`),
//!   - Automatic [`UL_SCHEMA_FINGERPRINT`] hashing schema fields, tables, and WGSL source.
//! - WGSL `struct PolicyInput` and `struct Params` emitted into `inner_loop.wgsl`
//!   via [`emit_wgsl_structs`].
//!
//! Regenerate all checked-in kernel files (`generated_schema.rs`, `inner_loop.wgsl`,
//! `generated_kernel.rs`) together via:
//! ```bash
//! cargo test -p actuarial-math --lib gpu::kernel_ir::tests::regenerate_gpu_kernel_files -- --ignored
//! ```

use std::fmt::Write;

use sha2::{Digest, Sha256};

/// Scalar storage type for a kernel policy input field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScalarType {
    /// Floating-point scalar (`f64` in canonical wire/CPU structs; `f32` in GPU/WGSL).
    Float,
    /// Unsigned 32-bit integer (`u32` everywhere).
    U32,
}

impl ScalarType {
    pub const fn wgsl_type(self) -> &'static str {
        match self {
            ScalarType::Float => "f32",
            ScalarType::U32 => "u32",
        }
    }

    pub const fn gpu_rust_type(self) -> &'static str {
        match self {
            ScalarType::Float => "f32",
            ScalarType::U32 => "u32",
        }
    }

    pub const fn canonical_rust_type(self) -> &'static str {
        match self {
            ScalarType::Float => "f64",
            ScalarType::U32 => "u32",
        }
    }

    pub const fn canonical_byte_len(self) -> usize {
        match self {
            ScalarType::Float => 8,
            ScalarType::U32 => 4,
        }
    }
}

/// Default value for a policy input field.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DefaultValue {
    F64(f64),
    U32(u32),
}

impl DefaultValue {
    fn is_zero(self) -> bool {
        match self {
            DefaultValue::F64(v) => v == 0.0,
            DefaultValue::U32(v) => v == 0,
        }
    }

    fn fmt_f64(v: f64) -> String {
        let s = format!("{v}");
        if s.contains('.') || s.contains('e') || s.contains('E') {
            s
        } else {
            format!("{s}.0")
        }
    }

    fn fmt_f32(v: f64) -> String {
        Self::fmt_f64(v)
    }

    fn rust_canonical_expr(self) -> String {
        match self {
            DefaultValue::F64(v) => Self::fmt_f64(v),
            DefaultValue::U32(v) => format!("{v}"),
        }
    }

    fn rust_gpu_expr(self) -> String {
        match self {
            DefaultValue::F64(v) => Self::fmt_f32(v),
            DefaultValue::U32(v) => format!("{v}"),
        }
    }
}

/// One per-policy input field in a kernel schema.
#[derive(Debug, Clone, Copy)]
pub struct PolicyFieldDef {
    pub name: &'static str,
    pub ty: ScalarType,
    pub default: DefaultValue,
    /// Optional legacy JSON deserialization alias (e.g. `"inforce"` for `"weight"`).
    pub serde_alias: Option<&'static str>,
    pub doc: &'static str,
}

/// One auxiliary read-only `f32` lookup table packed into the GPU `aux_tables` buffer.
#[derive(Debug, Clone, Copy)]
pub struct AuxTableDef {
    pub name: &'static str,
    pub wgsl_offset: &'static str,
    pub wgsl_len: &'static str,
    pub doc: &'static str,
}

/// Complete input + table + uniform-parameter schema for a GPU reserve kernel.
#[derive(Debug, Clone)]
pub struct KernelSchema {
    pub name: &'static str,
    pub policy_fields: Vec<PolicyFieldDef>,
    pub aux_tables: Vec<AuxTableDef>,
}

/// Number of `u32` padding slots required to pad `word_count` 4-byte fields to a
/// 16-byte WGSL struct boundary.
fn pad_words_to_16(word_count: usize) -> usize {
    (4 - (word_count % 4)) % 4
}

fn to_pascal_case(snake: &str) -> String {
    let mut out = String::with_capacity(snake.len());
    for part in snake.split('_') {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

/// Authoritative schema for the UL stochastic inner-loop reserve kernel.
///
/// Assembled directly from the composable mechanic modules in
/// [`super::mechanics::ul_mechanics`]. Adding a new field or auxiliary table to
/// a mechanic and regenerating updates `UlPolicyInputF64`, `GpuPolicyInput`,
/// `GpuParams`, `AuxTableSet`, `AuxTableRefs`, binary wire codecs, WGSL
/// structs, and `UL_SCHEMA_FINGERPRINT` simultaneously.
pub fn ul_kernel_schema() -> KernelSchema {
    super::mechanics::ul_kernel_schema()
}

/// Dispatch-wide scalar uniform fields in `GpuParams` (32 bytes, 16-byte aligned).
pub(crate) const PARAMS_FIELDS: &[(&str, ScalarType)] = &[
    ("num_policies", ScalarType::U32),
    ("num_scenarios", ScalarType::U32),
    ("max_months", ScalarType::U32),
    ("corridor_factor", ScalarType::Float),
    ("num_tiles", ScalarType::U32),
    ("policy_offset", ScalarType::U32),
    ("num_cells", ScalarType::U32),
];

/// Per-assumption-cell scalar fields in `GpuCellTables` before the auxiliary
/// table `(offset, len)` pairs.
pub(crate) const CELL_HEAD_FIELDS: &[(&str, ScalarType)] = &[
    ("mortality_offset", ScalarType::U32),
    ("mortality_len", ScalarType::U32),
    ("coi_discount_rate_monthly", ScalarType::Float),
    ("expense_rate_monthly", ScalarType::Float),
];

/// Deterministic 64-bit fingerprint over schema identity, policy fields, aux tables,
/// and emitted WGSL source. Changes automatically whenever any field, table, or IR
/// statement is modified so mismatched remote workers are rejected immediately.
pub fn compute_schema_fingerprint(schema: &KernelSchema, wgsl_source: &str) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(b"RIPS_KERNEL_SCHEMA_V1\0");
    hasher.update(schema.name.as_bytes());
    hasher.update(b"\0FIELDS\0");
    for f in &schema.policy_fields {
        hasher.update(f.name.as_bytes());
        hasher.update(b":");
        hasher.update(f.ty.canonical_rust_type().as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(b"\0TABLES\0");
    for t in &schema.aux_tables {
        hasher.update(t.name.as_bytes());
        hasher.update(b":");
        hasher.update(t.wgsl_offset.as_bytes());
        hasher.update(b":");
        hasher.update(t.wgsl_len.as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(b"\0WGSL\0");
    hasher.update(wgsl_source.as_bytes());
    let digest = hasher.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("8 bytes"))
}

/// Field storage type in a 16-byte-aligned GPU/Rust `#[repr(C)]` struct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuFieldType {
    F32,
    U32,
    Vec4F32,
    Vec4U32,
}

impl GpuFieldType {
    pub const fn wgsl_type(self) -> &'static str {
        match self {
            Self::F32 => "f32",
            Self::U32 => "u32",
            Self::Vec4F32 => "vec4<f32>",
            Self::Vec4U32 => "vec4<u32>",
        }
    }

    pub const fn rust_type(self) -> &'static str {
        match self {
            Self::F32 => "f32",
            Self::U32 => "u32",
            Self::Vec4F32 => "[f32; 4]",
            Self::Vec4U32 => "[u32; 4]",
        }
    }

    pub const fn byte_size(self) -> usize {
        match self {
            Self::F32 | Self::U32 => 4,
            Self::Vec4F32 | Self::Vec4U32 => 16,
        }
    }

    pub const fn wgsl_align(self) -> usize {
        match self {
            Self::F32 | Self::U32 => 4,
            Self::Vec4F32 | Self::Vec4U32 => 16,
        }
    }

    pub const fn is_float(self) -> bool {
        matches!(self, Self::F32 | Self::Vec4F32)
    }
}

/// One field in a shared GPU/Rust `#[repr(C)]` struct definition.
#[derive(Debug, Clone, Copy)]
pub struct GpuStructField {
    pub name: &'static str,
    /// Optional distinct WGSL field name when Rust preserves a legacy field name
    /// (e.g. `VaPathState::meta` in Rust vs `u0` in WGSL).
    pub wgsl_name: Option<&'static str>,
    pub ty: GpuFieldType,
}

impl GpuStructField {
    pub const fn new(name: &'static str, ty: GpuFieldType) -> Self {
        Self {
            name,
            wgsl_name: None,
            ty,
        }
    }

    pub const fn with_wgsl_name(
        name: &'static str,
        wgsl_name: &'static str,
        ty: GpuFieldType,
    ) -> Self {
        Self {
            name,
            wgsl_name: Some(wgsl_name),
            ty,
        }
    }

    pub const fn wgsl_ident(self) -> &'static str {
        match self.wgsl_name {
            Some(n) => n,
            None => self.name,
        }
    }
}

/// Authoritative single-source layout for a `#[repr(C)]` GPU struct shared
/// between Rust (`bytemuck::Pod`) and WGSL (`struct ...`).
#[derive(Debug, Clone, Copy)]
pub struct GpuStructDef {
    pub rust_name: &'static str,
    pub wgsl_name: &'static str,
    pub doc: &'static str,
    pub fields: &'static [GpuStructField],
}

impl GpuStructDef {
    /// Compute `(field_offsets, total_bytes)`, panicking at codegen/test time
    /// if any field would require implicit WGSL padding or if total size is not
    /// a multiple of 16 bytes.
    pub fn checked_layout(&self) -> (Vec<(&'static str, usize)>, usize) {
        let mut offsets = Vec::with_capacity(self.fields.len());
        let mut off = 0usize;
        for f in self.fields {
            let align = f.ty.wgsl_align();
            assert!(
                off.is_multiple_of(align),
                "{}: field '{}' ({:?}) at byte offset {off} is not {align}-byte aligned (add explicit padding)",
                self.rust_name,
                f.name,
                f.ty
            );
            offsets.push((f.name, off));
            off += f.ty.byte_size();
        }
        assert!(
            off.is_multiple_of(16),
            "{}: total byte size {off} is not a multiple of 16",
            self.rust_name
        );
        (offsets, off)
    }
}

/// Emit a single WGSL `struct <wgsl_name> { ... }` from a [`GpuStructDef`].
pub fn emit_wgsl_struct(out: &mut String, def: &GpuStructDef) {
    let _ = def.checked_layout();
    writeln!(out, "struct {} {{", def.wgsl_name).unwrap();
    for f in def.fields {
        writeln!(out, "    {}: {},", f.wgsl_ident(), f.ty.wgsl_type()).unwrap();
    }
    out.push_str("}\n");
}

/// Emit a Rust `#[repr(C)]` struct plus compile-time `size_of` and `offset_of!`
/// assertions matching the WGSL byte layout.
pub fn emit_rust_gpu_struct(out: &mut String, def: &GpuStructDef) {
    let (offsets, total_bytes) = def.checked_layout();
    let all_int = def.fields.iter().all(|f| !f.ty.is_float());
    let derives = if all_int {
        "Debug, Clone, Copy, Default, PartialEq, Eq"
    } else {
        "Debug, Clone, Copy, Default, PartialEq"
    };
    writeln!(
        out,
        "/// {} ({total_bytes} bytes, 16-byte aligned; matches WGSL `struct {}`).\n\
         #[repr(C)]\n\
         #[derive({derives})]\n\
         #[cfg_attr(feature = \"gpu\", derive(bytemuck::Pod, bytemuck::Zeroable))]\n\
         pub struct {} {{",
        def.doc, def.wgsl_name, def.rust_name,
    )
    .unwrap();
    for f in def.fields {
        writeln!(out, "    pub {}: {},", f.name, f.ty.rust_type()).unwrap();
    }
    writeln!(
        out,
        "}}\n\n\
         const _: () = assert!(std::mem::size_of::<{}>() == {total_bytes});\n\
         const _: () = assert!(std::mem::size_of::<{}>().is_multiple_of(16));",
        def.rust_name, def.rust_name,
    )
    .unwrap();
    for (name, off) in offsets {
        writeln!(
            out,
            "const _: () = assert!(std::mem::offset_of!({}, {name}) == {off});",
            def.rust_name
        )
        .unwrap();
    }
    out.push('\n');
}

/// Format an `f64` constant cleanly for WGSL `f32` emission (e.g. `1e-12`,
/// `0.005`, `-2.0`).
pub fn fmt_wgsl_f32_const(v: f64) -> String {
    if v == 0.0 {
        "0.0".to_string()
    } else if v.abs() < 1e-4 || v.abs() >= 1e7 {
        format!("{v:e}")
    } else {
        let s = format!("{v}");
        if s.contains('.') { s } else { format!("{s}.0") }
    }
}

/// Emit `const NAME: f32 = <value>;` into a WGSL source buffer from an
/// authoritative Rust constant.
pub fn emit_wgsl_const_f32(out: &mut String, name: &str, value: f64) {
    writeln!(out, "const {name}: f32 = {};", fmt_wgsl_f32_const(value)).unwrap();
}

/// Emit `const NAME: u32 = <value>u;` into a WGSL source buffer from an
/// authoritative Rust constant.
pub fn emit_wgsl_const_u32(out: &mut String, name: &str, value: u32) {
    writeln!(out, "const {name}: u32 = {value}u;").unwrap();
}

/// Emit a shared 8-year surrender-charge lookup WGSL helper reading `p.sc0` /
/// `p.sc1` (used by RILA and IUL kernels).
pub fn emit_wgsl_sc_rate_fn(out: &mut String, fn_name: &str, policy_wgsl_type: &str) {
    writeln!(
        out,
        "fn {fn_name}(p: {policy_wgsl_type}, year: u32) -> f32 {{\n\
         \x20   if (year == 1u) {{ return p.sc0.x; }}\n\
         \x20   if (year == 2u) {{ return p.sc0.y; }}\n\
         \x20   if (year == 3u) {{ return p.sc0.z; }}\n\
         \x20   if (year == 4u) {{ return p.sc0.w; }}\n\
         \x20   if (year == 5u) {{ return p.sc1.x; }}\n\
         \x20   if (year == 6u) {{ return p.sc1.y; }}\n\
         \x20   if (year == 7u) {{ return p.sc1.z; }}\n\
         \x20   if (year == 8u) {{ return p.sc1.w; }}\n\
         \x20   return 0.0;\n\
         }}\n"
    )
    .unwrap();
}

/// Authoritative layout for `UlGreeksUniformParams` (WGSL `Params` in `ul_greeks_inner_loop.wgsl`).
pub const UL_GREEKS_UNIFORM_PARAMS_LAYOUT: GpuStructDef = GpuStructDef {
    rust_name: "UlGreeksUniformParams",
    wgsl_name: "Params",
    doc: "Uniform dispatch parameters for `ul_greeks_inner_loop.wgsl` (`KernelId::UlStandardGreeks`)",
    fields: &[
        GpuStructField::new("num_policies", GpuFieldType::U32),
        GpuStructField::new("num_scenarios", GpuFieldType::U32),
        GpuStructField::new("max_months", GpuFieldType::U32),
        GpuStructField::new("corridor_factor", GpuFieldType::F32),
        GpuStructField::new("num_tiles", GpuFieldType::U32),
        GpuStructField::new("policy_offset", GpuFieldType::U32),
        GpuStructField::new("num_cells", GpuFieldType::U32),
        GpuStructField::new("proximity_eps", GpuFieldType::F32),
        GpuStructField::new("lane_kind", GpuFieldType::Vec4U32),
        GpuStructField::new("lane_param", GpuFieldType::Vec4U32),
    ],
};

/// Authoritative layout for `VaPathState` (shared by `va_inner_loop.wgsl` and `va_greeks_inner_loop.wgsl`).
pub const VA_PATH_STATE_LAYOUT: GpuStructDef = GpuStructDef {
    rust_name: "VaPathState",
    wgsl_name: "VaPathState",
    doc: "Live VA path state shared between Rust and WGSL",
    fields: &[
        GpuStructField::new("sa0", GpuFieldType::Vec4F32),
        GpuStructField::new("sa1", GpuFieldType::Vec4F32),
        GpuStructField::new("v0", GpuFieldType::Vec4F32),
        GpuStructField::new("v1", GpuFieldType::Vec4F32),
        GpuStructField::with_wgsl_name("meta", "u0", GpuFieldType::Vec4U32),
    ],
};

/// Authoritative layout for `VaGpuPolicy` (shared by `va_inner_loop.wgsl` and `va_greeks_inner_loop.wgsl`).
pub const VA_GPU_POLICY_LAYOUT: GpuStructDef = GpuStructDef {
    rust_name: "VaGpuPolicy",
    wgsl_name: "VaGpuPolicy",
    doc: "Static per-policy parameters for VA nested stochastic & Greeks kernels",
    fields: &[
        GpuStructField::new("alloc0", GpuFieldType::Vec4F32),
        GpuStructField::new("alloc1", GpuFieldType::Vec4F32),
        GpuStructField::new("exp_factor0", GpuFieldType::Vec4F32),
        GpuStructField::new("exp_factor1", GpuFieldType::Vec4F32),
        GpuStructField::new("contract0", GpuFieldType::Vec4F32),
        GpuStructField::new("contract1", GpuFieldType::Vec4F32),
        GpuStructField::new("lb0", GpuFieldType::Vec4F32),
        GpuStructField::new("lb1", GpuFieldType::Vec4F32),
        GpuStructField::new("sc0", GpuFieldType::Vec4F32),
        GpuStructField::new("sc1", GpuFieldType::Vec4F32),
        GpuStructField::new("cfg0", GpuFieldType::Vec4U32),
    ],
};

/// Authoritative layout for `VaUniformParams` (`va_inner_loop.wgsl`).
pub const VA_UNIFORM_PARAMS_LAYOUT: GpuStructDef = GpuStructDef {
    rust_name: "VaUniformParams",
    wgsl_name: "VaUniformParams",
    doc: "Uniform buffer for `va_backbone` and `va_inner_sp` WGSL kernels",
    fields: &[
        GpuStructField::new("num_policies", GpuFieldType::U32),
        GpuStructField::new("num_scenarios", GpuFieldType::U32),
        GpuStructField::new("outer_months", GpuFieldType::U32),
        GpuStructField::new("max_inner_months", GpuFieldType::U32),
        GpuStructField::new("mort_stride", GpuFieldType::U32),
        GpuStructField::new("lapse_stride", GpuFieldType::U32),
        GpuStructField::new("lapse_offset", GpuFieldType::U32),
        GpuStructField::new("disc_offset", GpuFieldType::U32),
        GpuStructField::new("sp_slot_start", GpuFieldType::U32),
        GpuStructField::new("sp_list_offset", GpuFieldType::U32),
        GpuStructField::new("num_p_groups", GpuFieldType::U32),
        GpuStructField::new("metric", GpuFieldType::U32),
        GpuStructField::new("_pad0", GpuFieldType::U32),
        GpuStructField::new("_pad1", GpuFieldType::U32),
        GpuStructField::new("_pad2", GpuFieldType::U32),
        GpuStructField::new("_pad3", GpuFieldType::U32),
    ],
};

/// Authoritative layout for `VaGreeksPolicyMeta` (`va_greeks_inner_loop.wgsl`).
pub const VA_GREEKS_POLICY_META_LAYOUT: GpuStructDef = GpuStructDef {
    rust_name: "VaGreeksPolicyMeta",
    wgsl_name: "VaGreeksPolicyMeta",
    doc: "Per-policy pathwise AD metadata for `va_greeks_inner_sp`",
    fields: &[
        GpuStructField::new("d_gmib_pv_factor_dr", GpuFieldType::F32),
        GpuStructField::new("d_gmib_pv_factor_dmort", GpuFieldType::F32),
        GpuStructField::new("d_gmib_rg_dmort", GpuFieldType::F32),
        GpuStructField::new("delta_inv_norm", GpuFieldType::F32),
        GpuStructField::new("delta_class_mask", GpuFieldType::U32),
        GpuStructField::new("balanced_delta_weight", GpuFieldType::F32),
        GpuStructField::new("_pad0", GpuFieldType::U32),
        GpuStructField::new("_pad1", GpuFieldType::U32),
    ],
};

/// Authoritative layout for `VaGreeksUniformParams` (`va_greeks_inner_loop.wgsl`).
pub const VA_GREEKS_UNIFORM_PARAMS_LAYOUT: GpuStructDef = GpuStructDef {
    rust_name: "VaGreeksUniformParams",
    wgsl_name: "VaGreeksUniformParams",
    doc: "Uniform buffer for `va_greeks_inner_sp` and `va_greeks_inner_sp_chunk` WGSL kernels",
    fields: &[
        GpuStructField::new("num_policies", GpuFieldType::U32),
        GpuStructField::new("num_scenarios", GpuFieldType::U32),
        GpuStructField::new("outer_months", GpuFieldType::U32),
        GpuStructField::new("max_inner_months", GpuFieldType::U32),
        GpuStructField::new("mort_stride", GpuFieldType::U32),
        GpuStructField::new("lapse_stride", GpuFieldType::U32),
        GpuStructField::new("lapse_offset", GpuFieldType::U32),
        GpuStructField::new("disc_offset", GpuFieldType::U32),
        GpuStructField::new("sp_slot_start", GpuFieldType::U32),
        GpuStructField::new("sp_list_offset", GpuFieldType::U32),
        GpuStructField::new("num_p_groups", GpuFieldType::U32),
        GpuStructField::new("metric", GpuFieldType::U32),
        GpuStructField::new("rf_offset", GpuFieldType::U32),
        GpuStructField::new("_pad0", GpuFieldType::U32),
        GpuStructField::new("_pad1", GpuFieldType::U32),
        GpuStructField::new("has_rf", GpuFieldType::U32),
        GpuStructField::new("lane_kind", GpuFieldType::Vec4U32),
        GpuStructField::new("lane_param", GpuFieldType::Vec4U32),
    ],
};

/// Authoritative layout for `RilaGpuPolicy` (WGSL `RilaPolicy` in `rila_inner_loop.wgsl`).
pub const RILA_GPU_POLICY_LAYOUT: GpuStructDef = GpuStructDef {
    rust_name: "RilaGpuPolicy",
    wgsl_name: "RilaPolicy",
    doc: "Compact RILA policy input for `rila_inner_loop.wgsl`",
    fields: &[
        GpuStructField::new("account_value", GpuFieldType::F32),
        GpuStructField::new("term_start_av", GpuFieldType::F32),
        GpuStructField::new("term_start_level", GpuFieldType::F32),
        GpuStructField::new("current_index_level", GpuFieldType::F32),
        GpuStructField::new("initial_beta", GpuFieldType::F32),
        GpuStructField::new("term_start_mvr", GpuFieldType::F32),
        GpuStructField::new("rop_base", GpuFieldType::F32),
        GpuStructField::new("mgsv", GpuFieldType::F32),
        GpuStructField::new("nonforfeiture_rate_monthly", GpuFieldType::F32),
        GpuStructField::new("free_wd_base", GpuFieldType::F32),
        GpuStructField::new("free_wd_remaining", GpuFieldType::F32),
        GpuStructField::new("free_withdrawal_pct", GpuFieldType::F32),
        GpuStructField::new("withdrawal_utilization", GpuFieldType::F32),
        GpuStructField::new("single_premium", GpuFieldType::F32),
        GpuStructField::new("weight", GpuFieldType::F32),
        GpuStructField::new("cap_or_step_or_edge", GpuFieldType::F32),
        GpuStructField::new("buffer_or_floor", GpuFieldType::F32),
        GpuStructField::new("ag54_vol", GpuFieldType::F32),
        GpuStructField::new("ag54_div_yield", GpuFieldType::F32),
        GpuStructField::new("ag54_mvr_default", GpuFieldType::F32),
        GpuStructField::new("ag54_kappa", GpuFieldType::F32),
        GpuStructField::new("_pad0", GpuFieldType::F32),
        GpuStructField::new("_pad1", GpuFieldType::F32),
        GpuStructField::new("_pad2", GpuFieldType::F32),
        GpuStructField::new("sc0", GpuFieldType::Vec4F32),
        GpuStructField::new("sc1", GpuFieldType::Vec4F32),
        GpuStructField::new("u0", GpuFieldType::Vec4U32),
        GpuStructField::new("u1", GpuFieldType::Vec4U32),
    ],
};

/// Authoritative layout for `RilaParams` (`rila_inner_loop.wgsl`).
pub const RILA_PARAMS_LAYOUT: GpuStructDef = GpuStructDef {
    rust_name: "RilaParams",
    wgsl_name: "RilaParams",
    doc: "Uniform dispatch parameters for `rila_inner_loop.wgsl`",
    fields: &[
        GpuStructField::new("num_policies", GpuFieldType::U32),
        GpuStructField::new("num_scenarios", GpuFieldType::U32),
        GpuStructField::new("max_months", GpuFieldType::U32),
        GpuStructField::new("num_tiles", GpuFieldType::U32),
        GpuStructField::new("policy_offset", GpuFieldType::U32),
        GpuStructField::new("lapse_len", GpuFieldType::U32),
        GpuStructField::new("mvr_len", GpuFieldType::U32),
        GpuStructField::new("mort_len", GpuFieldType::U32),
    ],
};

/// Authoritative layout for `IulGpuPolicy` (WGSL `IulPolicy` in `iul_inner_loop.wgsl`).
pub const IUL_GPU_POLICY_LAYOUT: GpuStructDef = GpuStructDef {
    rust_name: "IulGpuPolicy",
    wgsl_name: "IulPolicy",
    doc: "Compact IUL policy input for `iul_inner_loop.wgsl`",
    fields: &[
        GpuStructField::new("holding_av", GpuFieldType::F32),
        GpuStructField::new("face_amount", GpuFieldType::F32),
        GpuStructField::new("premium_monthly", GpuFieldType::F32),
        GpuStructField::new("weight", GpuFieldType::F32),
        GpuStructField::new("holding_rate_monthly", GpuFieldType::F32),
        GpuStructField::new("guaranteed_rate_monthly", GpuFieldType::F32),
        GpuStructField::new("expense_av_monthly", GpuFieldType::F32),
        GpuStructField::new("expense_per_policy_monthly", GpuFieldType::F32),
        GpuStructField::new("expense_per_unit_monthly", GpuFieldType::F32),
        GpuStructField::new("premium_load_pct", GpuFieldType::F32),
        GpuStructField::new("corridor_factor", GpuFieldType::F32),
        GpuStructField::new("coi_discount_rate_monthly", GpuFieldType::F32),
        GpuStructField::new("strat0_cap", GpuFieldType::F32),
        GpuStructField::new("strat0_par", GpuFieldType::F32),
        GpuStructField::new("strat0_floor", GpuFieldType::F32),
        GpuStructField::new("strat0_alloc", GpuFieldType::F32),
        GpuStructField::new("strat1_cap", GpuFieldType::F32),
        GpuStructField::new("strat1_par", GpuFieldType::F32),
        GpuStructField::new("strat1_floor", GpuFieldType::F32),
        GpuStructField::new("strat1_alloc", GpuFieldType::F32),
        GpuStructField::new("sc0", GpuFieldType::Vec4F32),
        GpuStructField::new("sc1", GpuFieldType::Vec4F32),
        GpuStructField::new("u0", GpuFieldType::Vec4U32),
        GpuStructField::new("u1", GpuFieldType::Vec4U32),
    ],
};

/// Authoritative layout for `IulParams` (`iul_inner_loop.wgsl`).
pub const IUL_PARAMS_LAYOUT: GpuStructDef = GpuStructDef {
    rust_name: "IulParams",
    wgsl_name: "IulParams",
    doc: "Uniform dispatch parameters for `iul_inner_loop.wgsl`",
    fields: &[
        GpuStructField::new("num_policies", GpuFieldType::U32),
        GpuStructField::new("num_scenarios", GpuFieldType::U32),
        GpuStructField::new("max_months", GpuFieldType::U32),
        GpuStructField::new("num_tiles", GpuFieldType::U32),
        GpuStructField::new("policy_offset", GpuFieldType::U32),
        GpuStructField::new("lapse_len", GpuFieldType::U32),
        GpuStructField::new("coi_len", GpuFieldType::U32),
        GpuStructField::new("mort_len", GpuFieldType::U32),
    ],
};

/// All non-UL-primal `#[repr(C)]` GPU struct layouts generated into
/// `generated_schema.rs` with compile-time size & field-offset assertions.
pub const ALL_GPU_STRUCT_LAYOUTS: &[&GpuStructDef] = &[
    &UL_GREEKS_UNIFORM_PARAMS_LAYOUT,
    &VA_PATH_STATE_LAYOUT,
    &VA_GPU_POLICY_LAYOUT,
    &VA_UNIFORM_PARAMS_LAYOUT,
    &VA_GREEKS_POLICY_META_LAYOUT,
    &VA_GREEKS_UNIFORM_PARAMS_LAYOUT,
    &RILA_GPU_POLICY_LAYOUT,
    &RILA_PARAMS_LAYOUT,
    &IUL_GPU_POLICY_LAYOUT,
    &IUL_PARAMS_LAYOUT,
];

/// Emit WGSL `struct PolicyInput`, `struct Params`, and `struct CellTables`
/// definitions from `schema` for `ul_greeks_inner_loop.wgsl` (`UlGreeksUniformParams`).
pub fn emit_wgsl_ul_greeks_structs(schema: &KernelSchema) -> String {
    let mut out = String::new();
    out.push_str("struct PolicyInput {\n");
    for f in &schema.policy_fields {
        writeln!(out, "{}: {},", f.name, f.ty.wgsl_type()).unwrap();
    }
    let policy_pad = pad_words_to_16(schema.policy_fields.len());
    for i in 0..policy_pad {
        writeln!(out, "_pad{i}: u32,").unwrap();
    }
    out.push_str("}\n\n");
    emit_wgsl_struct(&mut out, &UL_GREEKS_UNIFORM_PARAMS_LAYOUT);
    out.push_str("\nstruct CellTables {\n");
    for &(name, ty) in CELL_HEAD_FIELDS {
        writeln!(out, "{name}: {},", ty.wgsl_type()).unwrap();
    }
    for t in &schema.aux_tables {
        writeln!(out, "{}: u32,", t.wgsl_offset).unwrap();
        writeln!(out, "{}: u32,", t.wgsl_len).unwrap();
    }
    let cell_words = CELL_HEAD_FIELDS.len() + schema.aux_tables.len() * 2;
    let cell_pad = pad_words_to_16(cell_words);
    for i in 0..cell_pad {
        writeln!(out, "_pad{i}: u32,").unwrap();
    }
    out.push_str("}\n");
    out
}

/// Emit WGSL `struct PolicyInput`, `struct Params`, and `struct CellTables`
/// definitions from `schema`.
pub fn emit_wgsl_structs(schema: &KernelSchema) -> String {
    let mut out = String::new();
    out.push_str("struct PolicyInput {\n");
    for f in &schema.policy_fields {
        writeln!(out, "{}: {},", f.name, f.ty.wgsl_type()).unwrap();
    }
    let policy_pad = pad_words_to_16(schema.policy_fields.len());
    for i in 0..policy_pad {
        writeln!(out, "_pad{i}: u32,").unwrap();
    }
    out.push_str("}\n\nstruct Params {\n");
    for &(name, ty) in PARAMS_FIELDS {
        writeln!(out, "{name}: {},", ty.wgsl_type()).unwrap();
    }
    let params_pad = pad_words_to_16(PARAMS_FIELDS.len());
    for i in 0..params_pad {
        writeln!(out, "_pad{i}: u32,").unwrap();
    }
    out.push_str("}\n\nstruct CellTables {\n");
    for &(name, ty) in CELL_HEAD_FIELDS {
        writeln!(out, "{name}: {},", ty.wgsl_type()).unwrap();
    }
    for t in &schema.aux_tables {
        writeln!(out, "{}: u32,", t.wgsl_offset).unwrap();
        writeln!(out, "{}: u32,", t.wgsl_len).unwrap();
    }
    let cell_words = CELL_HEAD_FIELDS.len() + schema.aux_tables.len() * 2;
    let cell_pad = pad_words_to_16(cell_words);
    for i in 0..cell_pad {
        writeln!(out, "_pad{i}: u32,").unwrap();
    }
    out.push_str("}\n");
    out
}

/// Emit the complete checked-in Rust schema module (`generated_schema.rs`) from
/// `schema` and the corresponding emitted WGSL source.
pub fn emit_schema_rust(schema: &KernelSchema, wgsl_source: &str) -> String {
    let fingerprint = compute_schema_fingerprint(schema, wgsl_source);
    let policy_pad = pad_words_to_16(schema.policy_fields.len());
    let gpu_policy_bytes = (schema.policy_fields.len() + policy_pad) * 4;
    let params_pad = pad_words_to_16(PARAMS_FIELDS.len());
    let gpu_params_bytes = (PARAMS_FIELDS.len() + params_pad) * 4;
    let cell_words = CELL_HEAD_FIELDS.len() + schema.aux_tables.len() * 2;
    let cell_pad = pad_words_to_16(cell_words);
    let gpu_cell_bytes = (cell_words + cell_pad) * 4;
    let canonical_binary_bytes: usize = schema
        .policy_fields
        .iter()
        .map(|f| f.ty.canonical_byte_len())
        .sum();

    let mut out = String::new();
    writeln!(
        out,
        "// GENERATED BY actuarial-math/src/gpu/schema.rs — DO NOT EDIT BY HAND.\n\
         // Regenerate with:\n\
         //   cargo test -p actuarial-math --lib gpu::kernel_ir::tests::regenerate_gpu_kernel_files -- --ignored\n\
         \n\
         use serde::{{Deserialize, Serialize}};\n\
         use sha2::Digest;\n\
         \n\
         use super::schema::ScalarType;\n\
         \n\
         /// Deterministic 64-bit fingerprint of the `{}` kernel schema + emitted WGSL.\n\
         pub const UL_SCHEMA_FINGERPRINT: u64 = 0x{fingerprint:016x};\n",
        schema.name,
    )
    .unwrap();

    // Non-zero serde default helpers for canonical UlPolicyInputF64.
    let mut emitted_default_f64_one = false;
    let mut emitted_default_u32_one = false;
    for f in &schema.policy_fields {
        match f.default {
            DefaultValue::F64(v) if v == 1.0 && !emitted_default_f64_one => {
                out.push_str("fn default_f64_one() -> f64 {\n    1.0\n}\n\n");
                emitted_default_f64_one = true;
            }
            DefaultValue::U32(v) if v == 1 && !emitted_default_u32_one => {
                out.push_str("fn default_u32_one() -> u32 {\n    1\n}\n\n");
                emitted_default_u32_one = true;
            }
            DefaultValue::F64(v) if !f.default.is_zero() && v != 1.0 => {
                writeln!(
                    out,
                    "fn default_{}() -> f64 {{\n    {}\n}}\n",
                    f.name,
                    DefaultValue::fmt_f64(v)
                )
                .unwrap();
            }
            DefaultValue::U32(v) if !f.default.is_zero() && v != 1 => {
                writeln!(out, "fn default_{}() -> u32 {{\n    {v}\n}}\n", f.name).unwrap();
            }
            _ => {}
        }
    }

    // 1. GpuPolicyInput (f32 / u32, #[repr(C)], Pod/Zeroable, 16-byte aligned).
    writeln!(
        out,
        "/// Policy input for GPU inner-loop projection ({gpu_policy_bytes} bytes, 16-byte aligned).\n\
         ///\n\
         /// Generated from [`super::schema::ul_kernel_schema`]; matches WGSL `PolicyInput`.\n\
         #[repr(C)]\n\
         #[derive(Debug, Clone, Copy)]\n\
         #[cfg_attr(feature = \"gpu\", derive(bytemuck::Pod, bytemuck::Zeroable))]\n\
         pub struct GpuPolicyInput {{"
    )
    .unwrap();
    for f in &schema.policy_fields {
        writeln!(out, "    /// {}", f.doc).unwrap();
        writeln!(out, "    pub {}: {},", f.name, f.ty.gpu_rust_type()).unwrap();
    }
    for i in 0..policy_pad {
        writeln!(out, "    pub _pad{i}: u32,").unwrap();
    }
    writeln!(
        out,
        "}}\n\n\
         const _: () = assert!(std::mem::size_of::<GpuPolicyInput>() == {gpu_policy_bytes});\n\
         const _: () = assert!(std::mem::size_of::<GpuPolicyInput>().is_multiple_of(16));\n\n\
         impl Default for GpuPolicyInput {{\n\
             fn default() -> Self {{\n\
                 Self {{"
    )
    .unwrap();
    for f in &schema.policy_fields {
        writeln!(
            out,
            "            {}: {},",
            f.name,
            f.default.rust_gpu_expr()
        )
        .unwrap();
    }
    for i in 0..policy_pad {
        writeln!(out, "            _pad{i}: 0,").unwrap();
    }
    out.push_str("        }\n    }\n}\n\n");

    // 2. UlPolicyInputF64 (canonical f64 / u32 wire + CPU reference input).
    writeln!(
        out,
        "/// Canonical full-precision (`f64` / `u32`) policy input for wire transport and\n\
         /// CPU reference evaluation. Narrowed to [`GpuPolicyInput`] (`f32`) only at GPU\n\
         /// upload or when running the `f32` shader mirror.\n\
         #[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]\n\
         pub struct UlPolicyInputF64 {{"
    )
    .unwrap();
    for f in &schema.policy_fields {
        writeln!(out, "    /// {}", f.doc).unwrap();
        let default_attr = match f.default {
            DefaultValue::F64(0.0) => "default".to_string(),
            DefaultValue::U32(0) => "default".to_string(),
            DefaultValue::F64(1.0) => "default = \"default_f64_one\"".to_string(),
            DefaultValue::U32(1) => "default = \"default_u32_one\"".to_string(),
            _ => format!("default = \"default_{}\"", f.name),
        };
        if let Some(alias) = f.serde_alias {
            writeln!(out, "    #[serde({default_attr}, alias = \"{alias}\")]").unwrap();
        } else {
            writeln!(out, "    #[serde({default_attr})]").unwrap();
        }
        writeln!(out, "    pub {}: {},", f.name, f.ty.canonical_rust_type()).unwrap();
    }
    out.push_str(
        "}\n\nimpl Default for UlPolicyInputF64 {\n    fn default() -> Self {\n        Self {\n",
    );
    for f in &schema.policy_fields {
        writeln!(
            out,
            "            {}: {},",
            f.name,
            f.default.rust_canonical_expr()
        )
        .unwrap();
    }
    out.push_str("        }\n    }\n}\n\n");

    // UlPolicyInputF64 methods: BINARY_BYTE_LEN, to_gpu_f32, write_le, read_le.
    writeln!(
        out,
        "impl UlPolicyInputF64 {{\n\
             /// Exact little-endian binary byte length written by [`Self::write_le`].\n\
             pub const BINARY_BYTE_LEN: usize = {canonical_binary_bytes};\n\
             \n\
             /// Narrow canonical `f64` fields to `f32` for GPU buffer upload / `f32` mirror.\n\
             #[inline]\n\
             pub fn to_gpu_f32(&self) -> GpuPolicyInput {{\n\
                 GpuPolicyInput {{"
    )
    .unwrap();
    for f in &schema.policy_fields {
        match f.ty {
            ScalarType::Float => {
                writeln!(out, "            {}: self.{} as f32,", f.name, f.name).unwrap()
            }
            ScalarType::U32 => {
                if f.name == "premium_interval_months" {
                    writeln!(out, "            {}: self.{}.max(1),", f.name, f.name).unwrap();
                } else {
                    writeln!(out, "            {}: self.{},", f.name, f.name).unwrap();
                }
            }
        }
    }
    for i in 0..policy_pad {
        writeln!(out, "            _pad{i}: 0,").unwrap();
    }
    out.push_str(
        "        }\n    }\n\n    /// Encode all fields in canonical little-endian binary format.\n    pub fn write_le(&self, out: &mut Vec<u8>) {\n",
    );
    for f in &schema.policy_fields {
        writeln!(
            out,
            "        out.extend_from_slice(&self.{}.to_le_bytes());",
            f.name
        )
        .unwrap();
    }
    out.push_str(
        "    }\n\n    /// Decode all fields from canonical little-endian binary format.\n    pub fn read_le(bytes: &[u8], pos: &mut usize) -> Result<Self, String> {\n",
    );
    writeln!(
        out,
        "        if bytes.len().saturating_sub(*pos) < Self::BINARY_BYTE_LEN {{\n\
             return Err(format!(\n\
                 \"truncated UlPolicyInputF64: need {{}} bytes at offset {{}}, only {{}} remain\",\n\
                 Self::BINARY_BYTE_LEN,\n\
                 *pos,\n\
                 bytes.len().saturating_sub(*pos),\n\
             ));\n\
         }}"
    )
    .unwrap();
    for f in &schema.policy_fields {
        match f.ty {
            ScalarType::Float => {
                writeln!(
                    out,
                    "        let {} = f64::from_le_bytes(bytes[*pos..*pos + 8].try_into().expect(\"8 bytes\"));\n        *pos += 8;",
                    f.name
                )
                .unwrap();
            }
            ScalarType::U32 => {
                writeln!(
                    out,
                    "        let {} = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().expect(\"4 bytes\"));\n        *pos += 4;",
                    f.name
                )
                .unwrap();
            }
        }
    }
    out.push_str("        Ok(Self {\n");
    for f in &schema.policy_fields {
        writeln!(out, "            {},", f.name).unwrap();
    }
    out.push_str("        })\n    }\n}\n\n");

    // From<&GpuPolicyInput> and From<GpuPolicyInput> for UlPolicyInputF64.
    out.push_str(
        "impl From<&GpuPolicyInput> for UlPolicyInputF64 {\n    #[inline]\n    fn from(p: &GpuPolicyInput) -> Self {\n        Self {\n",
    );
    for f in &schema.policy_fields {
        match f.ty {
            ScalarType::Float => {
                writeln!(out, "            {}: p.{} as f64,", f.name, f.name).unwrap()
            }
            ScalarType::U32 => writeln!(out, "            {}: p.{},", f.name, f.name).unwrap(),
        }
    }
    out.push_str(
        "        }\n    }\n}\n\nimpl From<GpuPolicyInput> for UlPolicyInputF64 {\n    #[inline]\n    fn from(p: GpuPolicyInput) -> Self {\n        Self::from(&p)\n    }\n}\n\n/// Borrowed policy input convertible to canonical `f64` precision.\n///\n/// Implemented for both [`UlPolicyInputF64`] (zero-truncation) and\n/// [`GpuPolicyInput`] (widened from `f32` to `f64`).\npub trait PolicyInputRef {\n    fn to_ul_f64(&self) -> UlPolicyInputF64;\n}\n\nimpl PolicyInputRef for UlPolicyInputF64 {\n    #[inline]\n    fn to_ul_f64(&self) -> UlPolicyInputF64 {\n        *self\n    }\n}\n\nimpl PolicyInputRef for GpuPolicyInput {\n    #[inline]\n    fn to_ul_f64(&self) -> UlPolicyInputF64 {\n        UlPolicyInputF64::from(self)\n    }\n}\n\n",
    );

    // 3. AuxTableOffsets + GpuParams.
    out.push_str(
        "/// Offset and element count for each auxiliary lookup table packed into the GPU\n\
         /// `aux_tables` storage buffer.\n\
         #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]\n\
         pub struct AuxTableOffsets {\n",
    );
    for t in &schema.aux_tables {
        writeln!(out, "    pub {}: u32,", t.wgsl_offset).unwrap();
        writeln!(out, "    pub {}: u32,", t.wgsl_len).unwrap();
    }
    out.push_str("}\n\n");

    writeln!(
        out,
        "/// Uniform parameters for the GPU shader ({gpu_params_bytes} bytes, 16-byte aligned).\n\
         ///\n\
         /// Generated from [`super::schema::ul_kernel_schema`]; matches WGSL `Params`.\n\
         #[repr(C)]\n\
         #[derive(Debug, Clone, Copy)]\n\
         #[cfg_attr(feature = \"gpu\", derive(bytemuck::Pod, bytemuck::Zeroable))]\n\
         pub struct GpuParams {{"
    )
    .unwrap();
    for &(name, ty) in PARAMS_FIELDS {
        writeln!(out, "    pub {name}: {},", ty.gpu_rust_type()).unwrap();
    }
    for i in 0..params_pad {
        writeln!(out, "    pub _pad{i}: u32,").unwrap();
    }
    writeln!(
        out,
        "}}\n\n\
         const _: () = assert!(std::mem::size_of::<GpuParams>() == {gpu_params_bytes});\n\
         const _: () = assert!(std::mem::size_of::<GpuParams>().is_multiple_of(16));\n\n\
         impl GpuParams {{\n\
             /// Construct dispatch-wide uniform parameters.\n\
             #[allow(clippy::too_many_arguments)]\n\
             pub fn new(\n\
                 num_policies: u32,\n\
                 num_scenarios: u32,\n\
                 max_months: u32,\n\
                 corridor_factor: f32,\n\
                 num_tiles: u32,\n\
                 policy_offset: u32,\n\
                 num_cells: u32,\n\
             ) -> Self {{\n\
                 Self {{"
    )
    .unwrap();
    for &(name, _) in PARAMS_FIELDS {
        writeln!(out, "            {name},").unwrap();
    }
    for i in 0..params_pad {
        writeln!(out, "            _pad{i}: 0,").unwrap();
    }
    out.push_str("        }\n    }\n}\n\n");

    writeln!(
        out,
        "/// Per-assumption-cell table offsets and cell-level scalar rates ({gpu_cell_bytes} bytes, 16-byte aligned).\n\
         ///\n\
         /// Generated from [`super::schema::ul_kernel_schema`]; matches WGSL `CellTables`.\n\
         #[repr(C)]\n\
         #[derive(Debug, Clone, Copy)]\n\
         #[cfg_attr(feature = \"gpu\", derive(bytemuck::Pod, bytemuck::Zeroable))]\n\
         pub struct GpuCellTables {{"
    )
    .unwrap();
    for &(name, ty) in CELL_HEAD_FIELDS {
        writeln!(out, "    pub {name}: {},", ty.gpu_rust_type()).unwrap();
    }
    for t in &schema.aux_tables {
        writeln!(out, "    pub {}: u32,", t.wgsl_offset).unwrap();
        writeln!(out, "    pub {}: u32,", t.wgsl_len).unwrap();
    }
    for i in 0..cell_pad {
        writeln!(out, "    pub _pad{i}: u32,").unwrap();
    }
    writeln!(
        out,
        "}}\n\n\
         const _: () = assert!(std::mem::size_of::<GpuCellTables>() == {gpu_cell_bytes});\n\
         const _: () = assert!(std::mem::size_of::<GpuCellTables>().is_multiple_of(16));\n\n\
         impl GpuCellTables {{\n\
             /// Construct one cell directory entry from mortality offsets, cell scalar rates,\n\
             /// and packed [`AuxTableOffsets`].\n\
             pub fn from_parts(\n\
                 mortality_offset: u32,\n\
                 mortality_len: u32,\n\
                 coi_discount_rate_monthly: f32,\n\
                 expense_rate_monthly: f32,\n\
                 offsets: AuxTableOffsets,\n\
             ) -> Self {{\n\
                 Self {{"
    )
    .unwrap();
    for &(name, _) in CELL_HEAD_FIELDS {
        writeln!(out, "            {name},").unwrap();
    }
    for t in &schema.aux_tables {
        writeln!(
            out,
            "            {}: offsets.{},",
            t.wgsl_offset, t.wgsl_offset
        )
        .unwrap();
        writeln!(out, "            {}: offsets.{},", t.wgsl_len, t.wgsl_len).unwrap();
    }
    for i in 0..cell_pad {
        writeln!(out, "            _pad{i}: 0,").unwrap();
    }
    out.push_str("        }\n    }\n}\n\n");

    // 4. AuxTableSet (owned) + AuxTableRefs<'a> (borrowed).
    out.push_str(
        "/// Owned auxiliary lookup tables for one assumption cell or batch.\n\
         ///\n\
         /// Generated from [`super::schema::ul_kernel_schema`]: adding a new auxiliary\n\
         /// table updates GPU buffer packing, binary wire serialization, content hashing,\n\
         /// and borrowed CPU reference views automatically.\n\
         #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]\n\
         pub struct AuxTableSet {\n",
    );
    for t in &schema.aux_tables {
        writeln!(out, "    /// {}", t.doc).unwrap();
        out.push_str("    #[serde(default, skip_serializing_if = \"Vec::is_empty\")]\n");
        writeln!(out, "    pub {}: Vec<f32>,", t.name).unwrap();
    }
    out.push_str("}\n\n");

    out.push_str(
        "/// Borrowed read-only slices over all auxiliary lookup tables.\n\
         #[derive(Debug, Clone, Copy, Default)]\n\
         pub struct AuxTableRefs<'a> {\n",
    );
    for t in &schema.aux_tables {
        writeln!(out, "    /// {}", t.doc).unwrap();
        writeln!(out, "    pub {}: &'a [f32],", t.name).unwrap();
    }
    out.push_str(
        "}\n\nimpl<'a> AuxTableRefs<'a> {\n    /// Override the `lapse_table` slice (used when callers pass lapse separately).\n    #[inline]\n    pub fn with_lapse(mut self, lapse_table: &'a [f32]) -> Self {\n        self.lapse_table = lapse_table;\n        self\n    }\n\n    /// Clone every borrowed slice into an owned [`AuxTableSet`].\n    pub fn to_owned_set(&self) -> AuxTableSet {\n        AuxTableSet {\n",
    );
    for t in &schema.aux_tables {
        writeln!(out, "            {}: self.{}.to_vec(),", t.name, t.name).unwrap();
    }
    out.push_str("        }\n    }\n}\n\n");

    writeln!(
        out,
        "impl AuxTableSet {{\n\
             /// Number of auxiliary `f32` lookup tables in this schema.\n\
             pub const TABLE_COUNT: usize = {};\n\
             /// Minimum binary byte length of an encoded `AuxTableSet` (`TABLE_COUNT` length prefixes).\n\
             pub const MIN_BINARY_BYTES: usize = Self::TABLE_COUNT * 4;\n\
             \n\
             /// Borrow all tables as zero-copy slices.\n\
             #[inline]\n\
             pub fn as_refs(&self) -> AuxTableRefs<'_> {{\n\
                 AuxTableRefs {{",
        schema.aux_tables.len()
    )
    .unwrap();
    for t in &schema.aux_tables {
        writeln!(out, "            {}: &self.{},", t.name, t.name).unwrap();
    }
    out.push_str(
        "        }\n    }\n\n    /// Total number of `f32` elements across all auxiliary tables.\n    pub fn total_f32_len(&self) -> usize {\n        ",
    );
    if schema.aux_tables.is_empty() {
        out.push('0');
    } else {
        for (idx, t) in schema.aux_tables.iter().enumerate() {
            if idx > 0 {
                out.push_str(" + ");
            }
            write!(out, "self.{}.len()", t.name).unwrap();
        }
    }
    out.push_str(
        "\n    }\n\n    /// Populate any empty auxiliary tables from `fallback` (leaving caller-supplied\n    /// overrides untouched).\n    pub fn fill_empty_from(&mut self, fallback: &Self) {\n",
    );
    for t in &schema.aux_tables {
        writeln!(
            out,
            "        if self.{name}.is_empty() && !fallback.{name}.is_empty() {{\n            self.{name} = fallback.{name}.clone();\n        }}",
            name = t.name
        )
        .unwrap();
    }
    out.push_str(
        "    }\n\n    /// Pack all auxiliary tables into one contiguous `Vec<f32>` for the GPU\n    /// `aux_tables` storage binding, using `lapse_override` as the lapse table.\n    /// Ensures at least 1 dummy `0.0` element so wgpu never sees a zero-byte buffer.\n    pub fn pack_for_gpu_with_lapse(&self, lapse_override: &[f32]) -> (Vec<f32>, AuxTableOffsets) {\n        let mut buf: Vec<f32> = Vec::with_capacity(self.total_f32_len() + lapse_override.len() + 1);\n        let mut push = |slice: &[f32]| -> (u32, u32) {\n            let offset = buf.len() as u32;\n            buf.extend_from_slice(slice);\n            (offset, slice.len() as u32)\n        };\n",
    );
    for t in &schema.aux_tables {
        let src = if t.name == "lapse_table" {
            "lapse_override".to_string()
        } else {
            format!("&self.{}", t.name)
        };
        writeln!(
            out,
            "        let ({}, {}) = push({src});",
            t.wgsl_offset, t.wgsl_len
        )
        .unwrap();
    }
    out.push_str(
        "        if buf.is_empty() {\n            buf.push(0.0);\n        }\n        (buf, AuxTableOffsets {\n",
    );
    for t in &schema.aux_tables {
        writeln!(out, "            {},", t.wgsl_offset).unwrap();
        writeln!(out, "            {},", t.wgsl_len).unwrap();
    }
    out.push_str(
        "        })\n    }\n\n    /// Encode all auxiliary tables in little-endian binary format (`u32` count + `f32`s).\n    pub fn write_le(&self, out: &mut Vec<u8>) {\n        fn write_vec(out: &mut Vec<u8>, slice: &[f32]) {\n            out.extend_from_slice(&(slice.len() as u32).to_le_bytes());\n            for &v in slice {\n                out.extend_from_slice(&v.to_le_bytes());\n            }\n        }\n",
    );
    for t in &schema.aux_tables {
        writeln!(out, "        write_vec(out, &self.{});", t.name).unwrap();
    }
    out.push_str(
        "    }\n\n    /// Decode all auxiliary tables from little-endian binary format.\n    pub fn read_le(bytes: &[u8], pos: &mut usize) -> Result<Self, String> {\n        fn read_vec(bytes: &[u8], pos: &mut usize) -> Result<Vec<f32>, String> {\n            let rem = bytes.len().saturating_sub(*pos);\n            if rem < 4 {\n                return Err(format!(\"truncated aux table length at offset {}\", *pos));\n            }\n            let count = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().expect(\"4 bytes\")) as usize;\n            *pos += 4;\n            let byte_len = count\n                .checked_mul(4)\n                .ok_or_else(|| \"aux table length overflow\".to_string())?;\n            if byte_len > bytes.len().saturating_sub(*pos) {\n                return Err(format!(\n                    \"aux table length {count} ({byte_len} bytes) exceeds remaining {} bytes\",\n                    bytes.len().saturating_sub(*pos),\n                ));\n            }\n            let mut v = Vec::with_capacity(count);\n            for _ in 0..count {\n                v.push(f32::from_le_bytes(bytes[*pos..*pos + 4].try_into().expect(\"4 bytes\")));\n                *pos += 4;\n            }\n            Ok(v)\n        }\n",
    );
    for t in &schema.aux_tables {
        writeln!(out, "        let {} = read_vec(bytes, pos)?;", t.name).unwrap();
    }
    out.push_str("        Ok(Self {\n");
    for t in &schema.aux_tables {
        writeln!(out, "            {},", t.name).unwrap();
    }
    out.push_str(
        "        })\n    }\n\n    /// Feed all auxiliary table contents into a SHA-256 content hasher.\n    pub fn hash_into(&self, hasher: &mut sha2::Sha256) {\n        fn hash_vec(h: &mut sha2::Sha256, slice: &[f32]) {\n            h.update((slice.len() as u32).to_le_bytes());\n            for &v in slice {\n                h.update(v.to_le_bytes());\n            }\n        }\n",
    );
    for t in &schema.aux_tables {
        writeln!(out, "        hash_vec(hasher, &self.{});", t.name).unwrap();
    }
    out.push_str(
        "    }\n}\n\n\
         /// Borrowed per-assumption-cell lookup tables and cell-level scalar rates\n\
         /// for single-dispatch multi-cell GPU projection (`#431`).\n\
         #[derive(Debug, Clone, Copy)]\n\
         pub struct GpuCellTableInput<'a> {\n\
             pub mortality_table: &'a [f32],\n\
             pub aux: AuxTableRefs<'a>,\n\
             pub coi_discount_rate_monthly: f64,\n\
             pub expense_rate_monthly: f64,\n\
         }\n\n\
         /// Pack one or more assumption cells into contiguous GPU `mortality_table`,\n\
         /// `aux_tables`, and `cell_tables` buffers, deduplicating bit-identical table\n\
         /// slices across cells. Always emits at least 1 dummy `0.0` element per float\n\
         /// buffer so wgpu never receives a zero-byte storage binding.\n\
         pub fn pack_multi_cell_tables(\n\
             cells: &[GpuCellTableInput<'_>],\n\
         ) -> (Vec<f32>, Vec<f32>, Vec<GpuCellTables>) {\n\
             use std::collections::HashMap;\n\n\
             fn hash_f32_slice(slice: &[f32]) -> u64 {\n\
                 let mut h: u64 = 0xcbf29ce484222325;\n\
                 for &v in slice {\n\
                     h ^= v.to_bits() as u64;\n\
                     h = h.wrapping_mul(0x100000001b3);\n\
                 }\n\
                 h\n\
             }\n\n\
             fn intern(\n\
                 buf: &mut Vec<f32>,\n\
                 index: &mut HashMap<(usize, u64), Vec<(u32, u32)>>,\n\
                 slice: &[f32],\n\
             ) -> (u32, u32) {\n\
                 if slice.is_empty() {\n\
                     return (0, 0);\n\
                 }\n\
                 let key = (slice.len(), hash_f32_slice(slice));\n\
                 let bucket = index.entry(key).or_default();\n\
                 for &(off, len) in bucket.iter() {\n\
                     let existing = &buf[off as usize..(off + len) as usize];\n\
                     if existing\n\
                         .iter()\n\
                         .zip(slice.iter())\n\
                         .all(|(a, b)| a.to_bits() == b.to_bits())\n\
                     {\n\
                         return (off, len);\n\
                     }\n\
                 }\n\
                 let off = buf.len() as u32;\n\
                 let len = slice.len() as u32;\n\
                 buf.extend_from_slice(slice);\n\
                 bucket.push((off, len));\n\
                 (off, len)\n\
             }\n\n\
             let mut mort_buf: Vec<f32> = Vec::new();\n\
             let mut mort_idx: HashMap<(usize, u64), Vec<(u32, u32)>> = HashMap::new();\n\
             let mut aux_buf: Vec<f32> = Vec::new();\n\
             let mut aux_idx: HashMap<(usize, u64), Vec<(u32, u32)>> = HashMap::new();\n\
             let mut entries: Vec<GpuCellTables> = Vec::with_capacity(cells.len());\n\n\
             for cell in cells {\n\
                 let (mortality_offset, mortality_len) =\n\
                     intern(&mut mort_buf, &mut mort_idx, cell.mortality_table);\n",
    );
    for t in &schema.aux_tables {
        writeln!(
            out,
            "        let ({}, {}) = intern(&mut aux_buf, &mut aux_idx, cell.aux.{});",
            t.wgsl_offset, t.wgsl_len, t.name
        )
        .unwrap();
    }
    out.push_str("        let offsets = AuxTableOffsets {\n");
    for t in &schema.aux_tables {
        writeln!(out, "            {},", t.wgsl_offset).unwrap();
        writeln!(out, "            {},", t.wgsl_len).unwrap();
    }
    out.push_str(
        "        };\n\
                 entries.push(GpuCellTables::from_parts(\n\
                     mortality_offset,\n\
                     mortality_len,\n\
                     cell.coi_discount_rate_monthly as f32,\n\
                     cell.expense_rate_monthly as f32,\n\
                     offsets,\n\
                 ));\n\
             }\n\
             if mort_buf.is_empty() {\n\
                 mort_buf.push(0.0);\n\
             }\n\
             if aux_buf.is_empty() {\n\
                 aux_buf.push(0.0);\n\
             }\n\
             if entries.is_empty() {\n\
                 entries.push(GpuCellTables::from_parts(0, 0, 0.0, 0.0, AuxTableOffsets::default()));\n\
             }\n\
             (mort_buf, aux_buf, entries)\n\
         }\n\n",
    );

    // 5. Typed field & table enums for compile-time-checked IR references (Phase 2).
    out.push_str(
        "/// Typed handle for a UL policy input field.\n\
         #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]\n\
         pub enum UlPolicyField {\n",
    );
    for f in &schema.policy_fields {
        writeln!(out, "    {},", to_pascal_case(f.name)).unwrap();
    }
    out.push_str(
        "}\n\nimpl UlPolicyField {\n    pub const fn name(self) -> &'static str {\n        match self {\n",
    );
    for f in &schema.policy_fields {
        writeln!(
            out,
            "            Self::{} => \"{}\",",
            to_pascal_case(f.name),
            f.name
        )
        .unwrap();
    }
    out.push_str(
        "        }\n    }\n\n    pub const fn scalar_type(self) -> ScalarType {\n        match self {\n",
    );
    for f in &schema.policy_fields {
        let variant = match f.ty {
            ScalarType::Float => "ScalarType::Float",
            ScalarType::U32 => "ScalarType::U32",
        };
        writeln!(
            out,
            "            Self::{} => {variant},",
            to_pascal_case(f.name)
        )
        .unwrap();
    }
    out.push_str("        }\n    }\n}\n\n");

    out.push_str(
        "/// Typed handle for an auxiliary lookup table in the UL kernel.\n\
         #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]\n\
         pub enum UlAuxTable {\n",
    );
    for t in &schema.aux_tables {
        writeln!(out, "    {},", to_pascal_case(t.name)).unwrap();
    }
    out.push_str(
        "}\n\nimpl UlAuxTable {\n    pub const fn name(self) -> &'static str {\n        match self {\n",
    );
    for t in &schema.aux_tables {
        writeln!(
            out,
            "            Self::{} => \"{}\",",
            to_pascal_case(t.name),
            t.name
        )
        .unwrap();
    }
    out.push_str(
        "        }\n    }\n\n    pub const fn wgsl_offset(self) -> &'static str {\n        match self {\n",
    );
    for t in &schema.aux_tables {
        writeln!(
            out,
            "            Self::{} => \"{}\",",
            to_pascal_case(t.name),
            t.wgsl_offset
        )
        .unwrap();
    }
    out.push_str(
        "        }\n    }\n\n    pub const fn wgsl_len(self) -> &'static str {\n        match self {\n",
    );
    for t in &schema.aux_tables {
        writeln!(
            out,
            "            Self::{} => \"{}\",",
            to_pascal_case(t.name),
            t.wgsl_len
        )
        .unwrap();
    }
    out.push_str("        }\n    }\n}\n\n");

    // 7. Single-source #[repr(C)] GPU struct layouts for UL Greeks, VA, VA Greeks, RILA, and IUL.
    for def in ALL_GPU_STRUCT_LAYOUTS {
        emit_rust_gpu_struct(&mut out, def);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::generated_schema::{AuxTableSet, GpuPolicyInput, UlPolicyInputF64};
    use crate::gpu::kernel_ir::{emit_wgsl, ul_kernel_spec};

    /// CI drift gate: checked-in `generated_schema.rs` must match `emit_schema_rust`.
    #[test]
    fn generated_schema_matches_definition() {
        let schema = ul_kernel_schema();
        let wgsl = emit_wgsl(&ul_kernel_spec());
        let expected = emit_schema_rust(&schema, &wgsl);
        let actual = include_str!("generated_schema.rs");
        assert_eq!(
            actual, expected,
            "generated_schema.rs drifted from schema.rs; run \
             `cargo test -p actuarial-math --lib gpu::kernel_ir::tests::regenerate_gpu_kernel_files -- --ignored`"
        );
    }

    #[test]
    fn ul_policy_input_f64_binary_round_trip_preserves_full_64bit_precision() {
        let orig = UlPolicyInputF64 {
            account_value: 123_456.789_012_345,
            face_amount: 1_000_000.123_456_789,
            premium_monthly: 416.666_666_666_666_7,
            attained_age_months: 540,
            remaining_months: 480,
            policy_month: 60,
            weight: 0.987_654_321_098_765,
            table_cell_index: 3,
            shadow_av: 98_765.432_109_876,
            shadow_rate_monthly: 0.003_273_739_782_198_864,
            has_nlg: 2,
            loan_balance: 15_000.123_456_789,
            loan_rate_monthly: 0.004_867_550_565_343_048,
            db_option: 1,
            expense_per_policy_monthly: 10.0,
            expense_per_unit_monthly: 0.25,
            premium_load_pct: 0.05,
            guaranteed_rate_monthly: 0.001_651_581_301_920_174,
            crediting_spread_monthly: 0.001_241_487_721_845_93,
            premium_interval_months: 12,
            basic_nlg_period_months: 60,
            basic_nlg_mmp: 150.0,
            basic_nlg_credited: 9_000.0,
            basic_nlg_required: 9_000.0,
            nlg_accum_value: 25_000.555_555_555,
            nlg_accum_rate_monthly: 0.002_466_269_772_303_686,
            nlg_guarantee_months: 240,
            nlg_flags: 0b1101,
            loan_accrued_interest: 321.123_456_789,
            loaned_av: 15_000.123_456_789,
            loan_credited_rate_monthly: 0.003_273_739_782_198_864,
            loan_mode: 2,
            loan_utilization_rate: 0.25,
            preferred_loan_after_year: 10,
            preferred_loan_rate_monthly: 0.003_273_739_782_198_864,
            preferred_loan_credited_rate_monthly: 0.003_273_739_782_198_864,
        };

        let mut buf = Vec::new();
        orig.write_le(&mut buf);
        assert_eq!(buf.len(), UlPolicyInputF64::BINARY_BYTE_LEN);

        let mut pos = 0;
        let decoded = UlPolicyInputF64::read_le(&buf, &mut pos).expect("decode");
        assert_eq!(pos, buf.len());
        assert_eq!(decoded, orig);

        // Truncated buffer fails cleanly without panicking.
        let mut trunc_pos = 0;
        assert!(UlPolicyInputF64::read_le(&buf[..buf.len() - 1], &mut trunc_pos).is_err());

        // Narrowing to GPU f32 preserves f32 values and clamps premium_interval_months >= 1.
        let gpu: GpuPolicyInput = orig.to_gpu_f32();
        assert_eq!(gpu.account_value, orig.account_value as f32);
        assert_eq!(gpu.has_nlg, 2);
        assert_eq!(gpu.loan_mode, 2);

        let mut zero_interval = orig;
        zero_interval.premium_interval_months = 0;
        assert_eq!(zero_interval.to_gpu_f32().premium_interval_months, 1);
    }

    #[test]
    fn aux_table_set_binary_and_gpu_pack_round_trip() {
        let aux = AuxTableSet {
            lapse_table: vec![0.005, 0.004],
            surrender_charge_table: vec![0.10, 0.08, 0.0],
            corridor_table: vec![2.5, 2.0, 1.05],
            coi_table: vec![0.001, 0.002],
            charge_per_policy_table: vec![10.0; 12],
            charge_per_unit_table: vec![0.25; 12],
            premium_load_table: vec![0.05; 12],
            expense_rate_av_table: vec![0.001; 12],
            banded_coi_table: vec![100_000.0, 1.0, 0.0, 0.85],
            nlg_schedule_table: vec![1_000.0, 2_000.0],
        };

        let mut buf = Vec::new();
        aux.write_le(&mut buf);
        let mut pos = 0;
        let decoded = AuxTableSet::read_le(&buf, &mut pos).expect("decode aux");
        assert_eq!(pos, buf.len());
        assert_eq!(decoded, aux);

        let (packed, offsets) = aux.pack_for_gpu_with_lapse(&[0.01, 0.02, 0.03]);
        assert_eq!(offsets.lapse_offset, 0);
        assert_eq!(offsets.lapse_table_size, 3);
        assert_eq!(
            &packed[offsets.banded_coi_offset as usize
                ..(offsets.banded_coi_offset + offsets.banded_coi_size) as usize],
            aux.banded_coi_table.as_slice()
        );
        assert_eq!(
            &packed[offsets.nlg_schedule_offset as usize
                ..(offsets.nlg_schedule_offset + offsets.nlg_schedule_size) as usize],
            aux.nlg_schedule_table.as_slice()
        );
    }

    #[test]
    fn schema_fingerprint_changes_when_field_or_wgsl_changes() {
        let base = ul_kernel_schema();
        let wgsl = emit_wgsl(&ul_kernel_spec());
        let fp_base = compute_schema_fingerprint(&base, &wgsl);

        let mut modified = base.clone();
        modified.policy_fields.push(PolicyFieldDef {
            name: "extra_field",
            ty: ScalarType::Float,
            default: DefaultValue::F64(0.0),
            serde_alias: None,
            doc: "test",
        });
        assert_ne!(fp_base, compute_schema_fingerprint(&modified, &wgsl));
        assert_ne!(
            fp_base,
            compute_schema_fingerprint(&base, &format!("{wgsl}\n// changed"))
        );
    }

    #[test]
    fn pack_multi_cell_tables_deduplicates_identical_slices() {
        use crate::gpu::generated_schema::{
            AuxTableRefs, GpuCellTableInput, pack_multi_cell_tables,
        };

        let mort_a = vec![0.001_f32; 1440];
        let mort_b = vec![0.002_f32; 1440];
        let lapse_shared = vec![0.005_f32; 120];
        let coi_a = vec![0.003_f32; 1440];
        let coi_b = vec![0.004_f32; 1440];

        let cells = [
            GpuCellTableInput {
                mortality_table: &mort_a,
                aux: AuxTableRefs {
                    lapse_table: &lapse_shared,
                    coi_table: &coi_a,
                    ..Default::default()
                },
                coi_discount_rate_monthly: 0.002,
                expense_rate_monthly: 0.0005,
            },
            GpuCellTableInput {
                mortality_table: &mort_a, // identical to cell 0
                aux: AuxTableRefs {
                    lapse_table: &lapse_shared, // identical to cell 0
                    coi_table: &coi_b,          // distinct
                    ..Default::default()
                },
                coi_discount_rate_monthly: 0.003,
                expense_rate_monthly: 0.0006,
            },
            GpuCellTableInput {
                mortality_table: &mort_b, // distinct
                aux: AuxTableRefs {
                    lapse_table: &lapse_shared, // identical to cell 0
                    coi_table: &coi_a,          // identical to cell 0
                    ..Default::default()
                },
                coi_discount_rate_monthly: 0.004,
                expense_rate_monthly: 0.0007,
            },
        ];

        let (packed_mort, packed_aux, entries) = pack_multi_cell_tables(&cells);
        assert_eq!(entries.len(), 3);
        // Only 2 unique mortality tables packed (not 3).
        assert_eq!(packed_mort.len(), 2 * 1440);
        assert_eq!(entries[0].mortality_offset, 0);
        assert_eq!(entries[1].mortality_offset, 0);
        assert_eq!(entries[2].mortality_offset, 1440);
        // Shared lapse packed once; 2 unique COI tables packed once each.
        assert_eq!(packed_aux.len(), 120 + 2 * 1440);
        assert_eq!(entries[0].lapse_offset, entries[1].lapse_offset);
        assert_eq!(entries[0].lapse_offset, entries[2].lapse_offset);
        assert_eq!(entries[0].coi_offset, entries[2].coi_offset);
        assert_ne!(entries[0].coi_offset, entries[1].coi_offset);
        assert_eq!(entries[1].coi_discount_rate_monthly, 0.003_f32);
        assert_eq!(entries[2].expense_rate_monthly, 0.0007_f32);
    }

    #[test]
    fn all_gpu_struct_layouts_are_16_byte_aligned_with_no_implicit_padding() {
        for def in ALL_GPU_STRUCT_LAYOUTS {
            let (offsets, total) = def.checked_layout();
            assert!(!offsets.is_empty(), "{} must have fields", def.rust_name);
            assert!(total >= 16 && total % 16 == 0);
        }
        assert_eq!(
            fmt_wgsl_f32_const(crate::policy_month::conventions::INFORCE_FLOOR),
            "1e-12"
        );
        assert_eq!(
            fmt_wgsl_f32_const(crate::policy_month::deferred_annuity::AV_DEPLETION_THRESHOLD),
            "0.005"
        );
        assert_eq!(fmt_wgsl_f32_const(-2.0), "-2.0");
        assert_eq!(fmt_wgsl_f32_const(0.0), "0.0");
    }
}
