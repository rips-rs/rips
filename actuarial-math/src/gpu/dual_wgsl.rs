//! Shared minimal WGSL `vec4<f32>` forward-mode dual-number helpers
//! (`spec/ad-chunking-and-ul-greeks` REQ-003).
//!
//! Each `vec4<f32>` packs `[primal, t₀, t₁, t₂]` (`GPU_DUAL_LANES = 3`).
//! Addition, subtraction, and scalar multiplication use native WGSL `vec4<f32>`
//! operators directly; this module provides the five shared helpers required by
//! VA and UL dual shaders (`d_const`, `d_mul`, `d_div`, `d_max`, `d_min`).

/// Minimal WGSL `vec4<f32>` dual-number helper preamble shared across all
/// dual GPU shaders (`va_greeks_inner_loop.wgsl`, future `ul_greeks_inner_loop.wgsl`).
pub const WGSL_DUAL_VEC4_PREAMBLE: &str = "\
fn d_const(v: f32) -> vec4<f32> {
    return vec4<f32>(v, 0.0, 0.0, 0.0);
}

fn d_mul(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(a.x * b.x, a.x * b.yzw + a.yzw * b.x);
}

fn d_div(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    let q = a.x / b.x;
    let inv = 1.0 / b.x;
    return vec4<f32>(q, (a.yzw - q * b.yzw) * inv);
}

fn d_max(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    return select(b, a, a.x >= b.x);
}

fn d_min(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    return select(b, a, a.x <= b.x);
}";

/// Append the shared `vec4<f32>` dual-number helper functions to `out`.
pub fn emit_wgsl_dual_vec4_preamble(out: &mut String) {
    out.push_str(WGSL_DUAL_VEC4_PREAMBLE);
}
