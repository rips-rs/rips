//! **aggregate-gpvad-reserve PR-2** — the aggregate kernel contract, host
//! side, shared by the wgpu path and the CPU reference.
//!
//! The kernel no longer produces reserves. Each (policy, scenario) pair
//! contributes its **signed monthly net cash flow** — inflow-positive,
//! `premium − death_claims − surrender_payouts (− maturity)`, times the
//! policy's inforce weight — into the block's aggregate matrix
//! `ncf[month][scenario]`. The reserve is then host-side math on that
//! matrix (`crate::gpvad`): per-scenario greatest present value of
//! accumulated deficiency, one CTE over scenarios, and an AV pro-rata
//! allocation back to policies.
//!
//! On the device the accumulation uses zero-atomic 256-lane `f32` workgroup
//! shared-memory tree reduction plus per-tile Neumaier compensation, folded
//! into `f64` on host readback (`AccumulationMode::GpuWorkgroupF32Neumaier`).
//! Because `f32` addition is not strictly associative, results across policy
//! orderings, chunk boundaries, and tile counts are numerically invariant
//! within [`GPU_F32_BATCHING_REL_TOL`] (and [`GPU_F32_BATCHING_ABS_FLOOR`]),
//! verified by [`simulate_device_accumulation_f32`], while the CPU reference
//! ([`run_aggregate_reserve_cpu`]) accumulates in compensated `f64`
//! (`AccumulationMode::ExactCpuF64`).
//!
//! Layouts are **month-major** throughout (`index = month · num_scenarios +
//! scenario`, design §2.3): a workgroup's lanes share a policy tile and hold
//! consecutive policies for one scenario, so reductions happen inside
//! `var<workgroup>` with zero global atomics.

use std::ops::Range;

use rayon::prelude::*;

use super::{
    GpuInnerLoopConfig, GpuPolicyInput, GpuReserveResult, PairProjectionParams, UlPolicyInputF64,
};
use crate::gpvad::{
    AccumulationMode, AggregateCashFlows, DiscountPathSource, ScenarioReserve,
    ScenarioReserveInputs, StartingAssets, aggregate_cte, deterministic_reserve_pv,
    gpvad_scenario_reserve,
};
use crate::scenario::GeneratedScenario;

/// Threads per workgroup in `inner_loop.wgsl` (256-wide zero-atomic tree reduction, #446 D5).
pub const WORKGROUP_SIZE: u32 = 256;
/// Default accumulator tile count: `0` means auto-select via
/// [`choose_num_tiles_and_plan`].
///
/// When `0` (the default), stochastic runs with `num_scenarios >= 64` use
/// `1` tile (minimizing VRAM and readback size), while small scenario counts
/// fan out up to 32 tiles to keep the GPU saturated. Explicit values `>= 1` on
/// `GpuInnerLoopConfig::num_tiles` are honored (clamped to policy workgroups).
pub const DEFAULT_NUM_TILES: u32 = 0;
/// Stated relative tolerance for GPU `f32` workgroup tree-reduction + Neumaier
/// accumulation invariance across policy orderings, chunk boundaries, and tile
/// counts (AGENTS.md §4 execution-path invariance, E1).
///
/// # Error derivation & cancelling-cell analysis (Higham pairwise/tree bound)
///
/// Each 256-lane workgroup reduces policies in `var<workgroup>` via a balanced
/// binary tree of depth $d = \log_2(256) = 8$ in IEEE-754 `f32` (unit roundoff
/// $u_{32} = 2^{-24} \approx 5.96 \times 10^{-8}$), then folds workgroup sums
/// per tile with Neumaier compensation before host-side `f64` tile summation.
///
/// - **Absolute error per `(month, scenario)` cell**: by Higham's tree-summation
///   bound, $|\hat{S} - S| \le \gamma_8 \sum_i |x_i| + O(u_{32}^2)$, where
///   $\gamma_8 = \frac{8 u_{32}}{1 - 8 u_{32}} \approx 4.77 \times 10^{-7}$.
/// - **Condition number & cancelling cells**: letting
///   $\kappa = \frac{\sum_i |x_i|}{|\sum_i x_i|} \ge 1$ be the summation
///   condition number, the cell's **relative** error satisfies
///   $\frac{|\hat{S} - S|}{|S|} \le \gamma_8 \kappa$. For well-conditioned cells
///   ($\kappa \lesssim 20$), this stays below `1e-5`. In strongly cancelling
///   cells where opposing inflows and outflows nearly net to zero ($\kappa \gg 20$),
///   cell-level relative drift can exceed `1e-5`, while the **absolute** error
///   remains bounded by $\gamma_8 \sum_i |x_i|$ (negligible relative to gross
///   cash-flow magnitude and absorbed below [`GPU_F32_BATCHING_ABS_FLOOR`] for
///   near-zero cells). When summed/discounted across months into block PV or
///   GPVAD reserves, the aggregate reserve relative error stays bounded by
///   `GPU_F32_BATCHING_REL_TOL` (`1e-5`, ~100× tighter than statutory materiality).
pub const GPU_F32_BATCHING_REL_TOL: f64 = 1e-5;
/// Absolute dollar floor paired with [`GPU_F32_BATCHING_REL_TOL`] for
/// near-zero net cash-flow cells where inflows and outflows cancel closely.
pub const GPU_F32_BATCHING_ABS_FLOOR: f64 = 1e-2;
/// VM-20 §7.H.4: the SR discount path is the one-year Treasury rate at the
/// beginning of each projection year times this factor.
pub const VM20_SR_DISCOUNT_FACTOR: f64 = 1.05;

// ────────────────────────────────────────────────────────────────────────
// Paths
// ────────────────────────────────────────────────────────────────────────

/// The rate and discount paths the aggregate reserve needs, month-major.
///
/// - `credited_rates[m·S + s]`: monthly credited rate the liability
///   projection applies (the kernel's only rate input).
/// - `earned_rates[m·S + s]`: monthly net earned rate the block's assets
///   roll forward at in the deficiency calculation (design §1.3).
/// - `discount_rates_annual[y·S + s]`: the **prescribed** annual discount
///   rate for projection year `y` (VM-20: one-year Treasury at the beginning
///   of the year × 1.05), independent of the earned rate (REQ-103).
#[derive(Debug, Clone, PartialEq)]
pub struct AggregateReservePaths {
    pub num_scenarios: u32,
    pub max_months: u32,
    pub credited_rates: Vec<f32>,
    pub earned_rates: Vec<f32>,
    pub discount_rates_annual: Vec<f64>,
    /// Which prescribed path `discount_rates_annual` was derived from
    /// (REQ-302): the DR seed refuses a table built for the SR.
    pub discount_source: DiscountPathSource,
}

impl AggregateReservePaths {
    /// Projection years covered: `ceil(max_months / 12)`.
    pub fn num_years(max_months: u32) -> usize {
        (max_months as usize).div_ceil(12)
    }

    /// Flat paths from **scenario-major** credited rates (the layout the
    /// rate-path generator and the older callers produce): every scenario
    /// earns `earned_annual` and discounts at `discount_annual`. For
    /// self-tests and demos; a production run derives all three from its
    /// scenarios ([`Self::from_scenario_major`]).
    pub fn flat(
        credited_scenario_major: &[f32],
        num_scenarios: u32,
        max_months: u32,
        earned_annual: f64,
        discount_annual: f64,
    ) -> Self {
        let s = num_scenarios as usize;
        let m = max_months as usize;
        let earned_monthly = crate::interest::monthly_equivalent(earned_annual) as f32;
        Self {
            num_scenarios,
            max_months,
            credited_rates: transpose_to_month_major(credited_scenario_major, s, m),
            earned_rates: vec![earned_monthly; s * m],
            discount_rates_annual: vec![discount_annual; s * Self::num_years(max_months)],
            discount_source: DiscountPathSource::Flat,
        }
    }

    /// Paths from scenario-major credited and earned rates plus a
    /// `[year][scenario]` discount table (already month-major by year) and
    /// the prescription it was built from.
    pub fn from_scenario_major(
        credited_scenario_major: &[f32],
        earned_scenario_major: &[f32],
        discount_rates_annual: Vec<f64>,
        discount_source: DiscountPathSource,
        num_scenarios: u32,
        max_months: u32,
    ) -> Self {
        let s = num_scenarios as usize;
        let m = max_months as usize;
        assert_eq!(
            discount_rates_annual.len(),
            s * Self::num_years(max_months),
            "discount table must be [years × scenarios]"
        );
        Self {
            num_scenarios,
            max_months,
            credited_rates: transpose_to_month_major(credited_scenario_major, s, m),
            earned_rates: transpose_to_month_major(earned_scenario_major, s, m),
            discount_rates_annual,
            discount_source,
        }
    }

    /// Paths from already month-major `[month][scenario]` credited and earned
    /// rates plus a `[year][scenario]` discount table (zero transpose copies).
    pub fn from_month_major(
        credited_month_major: Vec<f32>,
        earned_month_major: Vec<f32>,
        discount_rates_annual: Vec<f64>,
        discount_source: DiscountPathSource,
        num_scenarios: u32,
        max_months: u32,
    ) -> Self {
        let s = num_scenarios as usize;
        let m = max_months as usize;
        assert_eq!(
            credited_month_major.len(),
            s * m,
            "credited table must be [months × scenarios]"
        );
        assert_eq!(
            earned_month_major.len(),
            s * m,
            "earned table must be [months × scenarios]"
        );
        assert_eq!(
            discount_rates_annual.len(),
            s * Self::num_years(max_months),
            "discount table must be [years × scenarios]"
        );
        Self {
            num_scenarios,
            max_months,
            credited_rates: credited_month_major,
            earned_rates: earned_month_major,
            discount_rates_annual,
            discount_source,
        }
    }

    /// The same paths with the discount table replaced by the net asset
    /// earned rate per projection year (VM-20 §7.H.3) — the
    /// deterministic-reserve prescription (REQ-302).
    pub fn with_naer_discount(&self) -> Self {
        Self {
            discount_rates_annual: naer_discount_table(
                &self.earned_rates,
                self.num_scenarios,
                self.max_months,
            ),
            discount_source: DiscountPathSource::NetAssetEarnedRate,
            ..self.clone()
        }
    }

    /// One scenario's paths as a single-scenario set (the DR seed's input).
    pub fn scenario(&self, scenario: usize) -> Self {
        let years = Self::num_years(self.max_months);
        let s = self.num_scenarios as usize;
        Self {
            num_scenarios: 1,
            max_months: self.max_months,
            credited_rates: self.credited_for(scenario),
            earned_rates: (0..self.max_months as usize)
                .map(|m| self.earned_rates[m * s + scenario])
                .collect(),
            discount_rates_annual: (0..years)
                .map(|y| self.discount_rates_annual[y * s + scenario])
                .collect(),
            discount_source: self.discount_source,
        }
    }

    /// One scenario's monthly credited rates (a strided column).
    pub fn credited_for(&self, scenario: usize) -> Vec<f32> {
        let s = self.num_scenarios as usize;
        (0..self.max_months as usize)
            .map(|m| self.credited_rates[m * s + scenario])
            .collect()
    }

    /// One scenario's monthly earned rates, widened to f64, reusing `out`.
    pub fn earned_for_into(&self, scenario: usize, out: &mut Vec<f64>) {
        let s = self.num_scenarios as usize;
        let m_max = self.max_months as usize;
        out.clear();
        out.reserve(m_max);
        for m in 0..m_max {
            out.push(self.earned_rates[m * s + scenario] as f64);
        }
    }

    /// One scenario's monthly earned rates, widened to f64.
    pub fn earned_for(&self, scenario: usize) -> Vec<f64> {
        let mut out = Vec::with_capacity(self.max_months as usize);
        self.earned_for_into(scenario, &mut out);
        out
    }

    /// One scenario's annual discount path, reusing `out`.
    pub fn discount_for_into(&self, scenario: usize, out: &mut Vec<f64>) {
        let s = self.num_scenarios as usize;
        let years = Self::num_years(self.max_months);
        out.clear();
        out.reserve(years);
        for y in 0..years {
            out.push(self.discount_rates_annual[y * s + scenario]);
        }
    }

    /// One scenario's annual discount path.
    pub fn discount_for(&self, scenario: usize) -> Vec<f64> {
        let mut out = Vec::with_capacity(Self::num_years(self.max_months));
        self.discount_for_into(scenario, &mut out);
        out
    }
}

/// The net asset earned rate per projection year, `[year][scenario]`, from
/// month-major monthly earned rates: the NAER compounds the year's twelve
/// monthly rates (a trailing partial year compounds what it has). This is the
/// VM-20 §7.H.3 deterministic-reserve discount prescription.
pub fn naer_discount_table(
    earned_month_major: &[f32],
    num_scenarios: u32,
    max_months: u32,
) -> Vec<f64> {
    let s = num_scenarios as usize;
    let m_max = max_months as usize;
    let years = AggregateReservePaths::num_years(max_months);
    if s == 0 || years == 0 {
        return Vec::new();
    }
    let mut table = vec![1.0_f64; years * s];
    for y in 0..years {
        let m_start = y * 12;
        let m_end = ((y + 1) * 12).min(m_max);
        let row = &mut table[y * s..(y + 1) * s];
        for m in m_start..m_end {
            let earned_row = &earned_month_major[m * s..(m + 1) * s];
            for (acc, &e) in row.iter_mut().zip(earned_row) {
                *acc *= 1.0 + e as f64;
            }
        }
        for acc in row.iter_mut() {
            *acc -= 1.0;
        }
    }
    table
}

/// `[scenario][month]` → `[month][scenario]`.
pub fn transpose_to_month_major<T: Copy + Default>(
    scenario_major: &[T],
    num_scenarios: usize,
    max_months: usize,
) -> Vec<T> {
    let mut out = vec![T::default(); num_scenarios * max_months];
    for s in 0..num_scenarios {
        for m in 0..max_months {
            if let Some(&v) = scenario_major.get(s * max_months + m) {
                out[m * num_scenarios + s] = v;
            }
        }
    }
    out
}

/// `[month][scenario]` → `[scenario][month]`.
pub fn transpose_to_scenario_major<T: Copy + Default>(
    month_major: &[T],
    num_scenarios: usize,
    max_months: usize,
) -> Vec<T> {
    let mut out = vec![T::default(); num_scenarios * max_months];
    for m in 0..max_months {
        for s in 0..num_scenarios {
            if let Some(&v) = month_major.get(m * num_scenarios + s) {
                out[s * max_months + m] = v;
            }
        }
    }
    out
}

/// The VM-20 §7.H.4 scenario-reserve discount table from generated
/// scenarios: for each projection year, the one-year point of the scenario's
/// yield curve at the **beginning** of the year, times
/// [`VM20_SR_DISCOUNT_FACTOR`]. `[year][scenario]`, months beyond the
/// scenario horizon hold the last curve.
pub fn vm20_sr_discount_table(scenarios: &[GeneratedScenario], max_months: u32) -> Vec<f64> {
    let refs: Vec<&GeneratedScenario> = scenarios.iter().collect();
    vm20_sr_discount_table_from_refs(&refs, max_months)
}

/// [`vm20_sr_discount_table`] over borrowed scenarios (a registry hands out
/// references; recipe-path-gpvad PR-2).
pub fn vm20_sr_discount_table_from_refs(
    scenarios: &[&GeneratedScenario],
    max_months: u32,
) -> Vec<f64> {
    let years = AggregateReservePaths::num_years(max_months);
    let s_count = scenarios.len();
    let mut table = vec![0.0; years * s_count];
    for (s, scenario) in scenarios.iter().enumerate() {
        for y in 0..years {
            let month = (y * 12).min(scenario.months.len().saturating_sub(1));
            let one_year = scenario
                .months
                .get(month)
                .map(|mo| one_year_yield(&mo.yield_curve, mo.risk_free_rate))
                .unwrap_or(0.0);
            table[y * s_count + s] = one_year * VM20_SR_DISCOUNT_FACTOR;
        }
    }
    table
}

/// The one-year (12-month) point of a `(tenor_months, rate)` curve,
/// linearly interpolated, falling back to the short rate on an empty curve.
fn one_year_yield(curve: &[(u32, f64)], short_rate: f64) -> f64 {
    if curve.is_empty() {
        return short_rate;
    }
    let t = 12.0;
    if t <= curve[0].0 as f64 {
        return curve[0].1;
    }
    for w in curve.windows(2) {
        let (t0, r0) = (w[0].0 as f64, w[0].1);
        let (t1, r1) = (w[1].0 as f64, w[1].1);
        if t <= t1 {
            return if t1 > t0 {
                r0 + (r1 - r0) * (t - t0) / (t1 - t0)
            } else {
                r1
            };
        }
    }
    curve[curve.len() - 1].1
}

// ────────────────────────────────────────────────────────────────────────
// Per-pair cash flows (f64 reference and f32 shader mirror — IR-generated)
// ────────────────────────────────────────────────────────────────────────

/// One (policy, scenario) pair's monthly net cash flow, inflow-positive and
/// inforce-weighted, plus the undiscounted gross benefits the equivalence
/// tolerance scales against.
#[derive(Debug, Clone)]
pub struct PairCashFlows<T> {
    /// `ncf[m]` for `m` in `0..months_projected`; nothing after termination.
    pub ncf: Vec<T>,
    /// Σ (death claims + surrender payouts + maturity), undiscounted.
    pub gross_benefits: T,
}

pub use super::generated_kernel::project_pair_ncf_f32_shader_mirror;

/// Canonical `f64` per-pair net cash flow projection.
///
/// Accepts either full-precision [`UlPolicyInputF64`] (zero truncation) or
/// [`GpuPolicyInput`] (widened to `f64`).
#[inline]
pub fn project_pair_ncf_f64(
    policy: &impl super::PolicyInputRef,
    credited_rates: &[f32],
    params: &PairProjectionParams<'_>,
) -> PairCashFlows<f64> {
    let policy_f64 = policy.to_ul_f64();
    super::generated_kernel::project_pair_ncf_f64(&policy_f64, credited_rates, params)
}

/// Zero-allocation canonical `f64` per-pair accumulator.
#[inline]
pub fn project_pair_ncf_f64_into(
    policy: &impl super::PolicyInputRef,
    credited_rates: &[f32],
    params: &PairProjectionParams<'_>,
    out_ncf: &mut [f64],
) -> f64 {
    let policy_f64 = policy.to_ul_f64();
    super::generated_kernel::project_pair_ncf_f64_into(&policy_f64, credited_rates, params, out_ncf)
}

// ────────────────────────────────────────────────────────────────────────
// Accumulator tiles and chunks
// ────────────────────────────────────────────────────────────────────────

/// Bytes of the device accumulator for a `(months, scenarios, tiles)` shape —
/// independent of policy count (REQ-202).
pub fn accumulator_bytes(max_months: u32, num_scenarios: u32, num_tiles: u32) -> u64 {
    max_months as u64 * num_scenarios as u64 * num_tiles as u64 * 4
}

/// How a policy set is split into dispatches (REQ-203, REQ-205).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkPlan {
    pub chunks: Vec<Range<usize>>,
}

/// Choose the tile count (`num_tiles` in `GpuParams`) and policy [`ChunkPlan`]
/// for the zero-atomic 256-wide workgroup tree-reduction `UlStandard` kernel
/// (`#446` D5).
///
/// Unlike the legacy `i32` fixed-point atomic kernel (which needed 16–32 banks
/// to avoid `i32` overflow and global atomic contention), `UlStandard` now
/// reduces 256 policies per workgroup in `var<workgroup>` shared memory and
/// accumulates across policy tiles in `f32` + VRAM-only Neumaier compensation
/// with **zero** global atomics:
/// - When `requested_tiles == 0` (auto), every stochastic run with
///   `num_scenarios >= 64` uses `num_tiles = 1` (eliminating the 16×–32×
///   accumulator VRAM and PCIe staging readback inflation) and runs in a single
///   chunk up to the device policy-buffer storage limit.
/// - For small scenario counts (`1..64`, e.g., deterministic reserves), auto
///   selects up to `min(ceil(64 / num_scenarios), ceil(num_policies / 256), 32)`
///   tiles so the GPU stays saturated while readback remains tiny.
/// - Explicit `requested_tiles >= 1` is honored (clamped to `num_p_groups`).
pub fn choose_num_tiles_and_plan(
    num_policies: usize,
    num_scenarios: u32,
    max_months: u32,
    max_workgroups_per_dimension: u32,
    max_storage_buffer_binding_size: u64,
    requested_tiles: u32,
) -> Result<(u32, ChunkPlan), String> {
    choose_num_tiles_and_plan_for_stride(
        num_policies,
        std::mem::size_of::<GpuPolicyInput>() as u64,
        num_scenarios,
        max_months,
        max_workgroups_per_dimension,
        max_storage_buffer_binding_size,
        requested_tiles,
    )
}

/// Parameterized variant of [`choose_num_tiles_and_plan`] for kernels whose
/// per-policy GPU struct may have a stride different from `GpuPolicyInput`
/// (e.g. `RilaGpuPolicy` at 160 B vs `GpuPolicyInput`/`IulGpuPolicy` at
/// 144 B; #478).
pub fn choose_num_tiles_and_plan_for_stride(
    num_policies: usize,
    policy_stride_bytes: u64,
    num_scenarios: u32,
    max_months: u32,
    max_workgroups_per_dimension: u32,
    max_storage_buffer_binding_size: u64,
    requested_tiles: u32,
) -> Result<(u32, ChunkPlan), String> {
    if num_scenarios > max_workgroups_per_dimension {
        return Err(format!(
            "num_scenarios ({num_scenarios}) exceeds max_workgroups_per_dimension \
             ({max_workgroups_per_dimension})"
        ));
    }
    if policy_stride_bytes == 0 {
        return Err("policy_stride_bytes must be > 0".to_string());
    }
    if num_policies == 0 {
        return Ok((1, ChunkPlan { chunks: Vec::new() }));
    }
    if policy_stride_bytes > max_storage_buffer_binding_size {
        return Err(format!(
            "single policy struct ({policy_stride_bytes} bytes) exceeds \
             max_storage_buffer_binding_size ({max_storage_buffer_binding_size})"
        ));
    }

    let max_policies_per_chunk =
        (max_storage_buffer_binding_size / policy_stride_bytes).min(usize::MAX as u64) as usize;

    let mut chunks = Vec::new();
    let mut start = 0;
    while start < num_policies {
        let end = (start + max_policies_per_chunk).min(num_policies);
        chunks.push(start..end);
        start = end;
    }

    let max_chunk_policies = chunks.iter().map(|r| r.len()).max().unwrap_or(0);
    let max_p_groups = (max_chunk_policies as u32).div_ceil(WORKGROUP_SIZE).max(1);

    let single_tile_bytes = accumulator_bytes(max_months, num_scenarios, 1);
    if single_tile_bytes > max_storage_buffer_binding_size {
        return Err(format!(
            "aggregate accumulator ({single_tile_bytes} bytes for {max_months} months × \
             {num_scenarios} scenarios × 1 tile) exceeds the device's storage binding limit \
             ({max_storage_buffer_binding_size}); reduce scenarios or horizon"
        ));
    }

    let tiles = if requested_tiles >= 1 {
        let clamped = requested_tiles
            .min(max_p_groups)
            .min(max_workgroups_per_dimension)
            .max(1);
        let bytes = accumulator_bytes(max_months, num_scenarios, clamped);
        if bytes > max_storage_buffer_binding_size {
            return Err(format!(
                "aggregate accumulator ({bytes} bytes for {max_months} months × \
                 {num_scenarios} scenarios × {clamped} tiles) exceeds the device's \
                 storage binding limit ({max_storage_buffer_binding_size}); reduce tiles or scenarios"
            ));
        }
        clamped
    } else {
        let desired = 64u32
            .div_ceil(num_scenarios.max(1))
            .min(32)
            .min(max_p_groups)
            .min(max_workgroups_per_dimension)
            .max(1);
        let mut t = desired;
        while t > 1
            && accumulator_bytes(max_months, num_scenarios, t) > max_storage_buffer_binding_size
        {
            t /= 2;
        }
        t.max(1)
    };

    Ok((tiles, ChunkPlan { chunks }))
}

/// Emit a 256-lane `var<workgroup>` shared-memory binary-tree reduction in WGSL.
///
/// Writes `shared_var[li] = value_expr`, performs the 7 tree-reduction halving
/// steps (`128u` down to `2u`) separated by `workgroupBarrier()`, executes
/// `lane0_body` guarded by `lane0_cond` (which reads `shared_var[0u] + shared_var[1u]`),
/// and — when `trailing_barrier` is true (mandatory inside any loop that reuses
/// `shared_var` on the next iteration) — emits a trailing `workgroupBarrier()`
/// so no lane can overwrite `shared_var[li]` before lane 0 finishes reading
/// `shared_var[0u..=1u]` (#478 / H2).
pub(crate) fn emit_wgsl_workgroup_reduce_256(
    out: &mut String,
    indent: &str,
    shared_var: &str,
    value_expr: &str,
    lane0_cond: &str,
    lane0_body: &[&str],
    trailing_barrier: bool,
) {
    use std::fmt::Write;
    let _ = writeln!(out, "{indent}{shared_var}[li] = {value_expr};");
    let _ = writeln!(out, "{indent}workgroupBarrier();");
    for stride in [128u32, 64, 32, 16, 8, 4, 2] {
        let _ = writeln!(
            out,
            "{indent}if (li < {stride}u) {{ {shared_var}[li] = {shared_var}[li] + {shared_var}[li + {stride}u]; }}"
        );
        let _ = writeln!(out, "{indent}workgroupBarrier();");
    }
    let _ = writeln!(out, "{indent}if ({lane0_cond}) {{");
    for line in lane0_body {
        let _ = writeln!(out, "{indent}{line}");
    }
    let _ = writeln!(out, "{indent}}}");
    if trailing_barrier {
        let _ = writeln!(out, "{indent}workgroupBarrier();");
    }
}

/// Emit the standard 256-lane `shared_ncf` workgroup tree reduction + VRAM-only
/// Neumaier tile accumulation used by the UL, RILA, and IUL WGSL inner-loop
/// shaders (including the mandatory trailing `workgroupBarrier()`).
pub(crate) fn emit_wgsl_workgroup_neumaier_reduce_256(
    out: &mut String,
    indent: &str,
    body_indent: &str,
) {
    let b1 = body_indent;
    let b2 = format!("{body_indent}{body_indent}");
    let b3 = format!("{b2}{body_indent}");
    let lines = [
        format!("{b1}let wg_sum = shared_ncf[0u] + shared_ncf[1u];"),
        format!("{b1}if (wg_sum != 0.0) {{"),
        format!(
            "{b2}let cell = (m * params.num_tiles + tile_idx) * params.num_scenarios + scenario_idx;"
        ),
        format!("{b2}let prev = agg_ncf[cell];"),
        format!("{b2}let t = prev + wg_sum;"),
        format!("{b2}var c = agg_comp[cell];"),
        format!("{b2}if (abs(prev) >= abs(wg_sum)) {{"),
        format!("{b3}c = c + ((prev - t) + wg_sum);"),
        format!("{b2}}} else {{"),
        format!("{b3}c = c + ((wg_sum - t) + prev);"),
        format!("{b2}}}"),
        format!("{b2}agg_ncf[cell] = t;"),
        format!("{b2}agg_comp[cell] = c;"),
        format!("{b1}}}"),
    ];
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    emit_wgsl_workgroup_reduce_256(
        out,
        indent,
        "shared_ncf",
        "month_ncf",
        "li == 0u",
        &refs,
        true,
    );
}

/// Emit the 256-lane `vec4<f32>` `shared_ncf` workgroup tree reduction +
/// VRAM-only Neumaier tile accumulation used by forward-mode AD (`ArithMode::Dual`)
/// WGSL inner-loop shaders (including the mandatory trailing `workgroupBarrier()`).
pub(crate) fn emit_wgsl_workgroup_neumaier_reduce_256_vec4(
    out: &mut String,
    indent: &str,
    body_indent: &str,
) {
    let b1 = body_indent;
    let b2 = format!("{body_indent}{body_indent}");
    let lines = [
        format!("{b1}let wg_sum = shared_ncf[0u] + shared_ncf[1u];"),
        format!("{b1}if (any(wg_sum != vec4<f32>(0.0))) {{"),
        format!(
            "{b2}let cell = (m * params.num_tiles + tile_idx) * params.num_scenarios + scenario_idx;"
        ),
        format!("{b2}let prev = agg_ncf[cell];"),
        format!("{b2}let t = prev + wg_sum;"),
        format!("{b2}let c = agg_comp[cell];"),
        format!(
            "{b2}let c_next = select(c + ((wg_sum - t) + prev), c + ((prev - t) + wg_sum), abs(prev) >= abs(wg_sum));"
        ),
        format!("{b2}agg_ncf[cell] = t;"),
        format!("{b2}agg_comp[cell] = c_next;"),
        format!("{b1}}}"),
    ];
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    emit_wgsl_workgroup_reduce_256(
        out,
        indent,
        "shared_ncf",
        "month_ncf",
        "li == 0u",
        &refs,
        true,
    );
}

/// Configuration for [`emit_wgsl_tiled_main_256`], shared across UL, UL Greeks,
/// RILA, and IUL 256-wide workgroup inner-loop WGSL shaders (#618).
pub(crate) struct WgslTiledMainConfig<'a> {
    /// `false` for primal `f32` NCF accumulation; `true` for forward-mode AD `vec4<f32>`.
    pub is_vec4: bool,
    /// Indentation step for the outer `main` shell (`"    "` for RILA/IUL, `""` for UL).
    pub shell_indent: &'a str,
    /// Indentation prefix for the 256-wide Neumaier reduction block.
    pub reduce_indent: &'a str,
    /// Indentation step inside the `if (li == 0u)` Neumaier body.
    pub reduce_body_indent: &'a str,
    /// Indentation prefix for the closing `}` of the `for (var m ...)` loop.
    pub month_loop_close_indent: &'a str,
    /// Extra declarations emitted immediately after `let stride_policies = ...;`.
    pub post_stride_decls: &'a [&'a str],
    /// Extra declarations emitted immediately after `var pol_active: bool = ...;`.
    pub post_pol_active_decls: &'a [&'a str],
    /// Optional comment emitted immediately above the trailing Neumaier fold loop.
    pub fold_comment: Option<&'a str>,
}

impl<'a> WgslTiledMainConfig<'a> {
    /// Standard 4-space-indented primal `f32` shell used by RILA and IUL.
    pub(crate) const fn standard_f32() -> Self {
        Self {
            is_vec4: false,
            shell_indent: "    ",
            reduce_indent: "            ",
            reduce_body_indent: "    ",
            month_loop_close_indent: "        ",
            post_stride_decls: &[],
            post_pol_active_decls: &[],
            fold_comment: None,
        }
    }
}

/// Emit the shared `@compute @workgroup_size(256, 1, 1) fn main(...)` tiled
/// workgroup loop, per-month 256-lane Neumaier reduction, and trailing 256-way
/// compensation fold used by UL, UL Greeks, RILA, and IUL WGSL shaders (#618).
pub(crate) fn emit_wgsl_tiled_main_256(
    out: &mut String,
    cfg: &WgslTiledMainConfig<'_>,
    policy_init: &str,
    month_body: &str,
    post_month_loop: &str,
    post_tile_loop: &str,
) {
    use std::fmt::Write as _;

    let s1 = cfg.shell_indent;
    let s2 = format!("{s1}{s1}");
    let s3 = format!("{s2}{s1}");
    let s4 = format!("{s3}{s1}");

    writeln!(out, "@compute @workgroup_size(256, 1, 1)").unwrap();
    writeln!(out, "fn main(").unwrap();
    writeln!(out, "{s1}@builtin(local_invocation_id) lid: vec3<u32>,").unwrap();
    writeln!(out, "{s1}@builtin(workgroup_id) wg_id: vec3<u32>,").unwrap();
    writeln!(out, ") {{").unwrap();
    writeln!(out, "{s1}let li = lid.x;").unwrap();
    writeln!(out, "{s1}let tile_idx = wg_id.x;").unwrap();
    writeln!(out, "{s1}let scenario_idx = wg_id.y;").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "{s1}if (scenario_idx >= params.num_scenarios || tile_idx >= params.num_tiles) {{"
    )
    .unwrap();
    writeln!(out, "{s2}return;").unwrap();
    writeln!(out, "{s1}}}").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "{s1}let stride_policies = params.num_tiles * 256u;").unwrap();
    for decl in cfg.post_stride_decls {
        writeln!(out, "{s1}{decl}").unwrap();
    }
    writeln!(out).unwrap();
    writeln!(
        out,
        "{s1}for (var base: u32 = tile_idx * 256u; base < params.num_policies; base = base + stride_policies) {{"
    )
    .unwrap();
    writeln!(out, "{s2}let policy_idx = base + li;").unwrap();
    writeln!(
        out,
        "{s2}var pol_active: bool = (policy_idx < params.num_policies);"
    )
    .unwrap();
    for decl in cfg.post_pol_active_decls {
        writeln!(out, "{s2}{decl}").unwrap();
    }
    writeln!(
        out,
        "{s2}let safe_idx = min(policy_idx, params.num_policies - 1u);"
    )
    .unwrap();
    writeln!(
        out,
        "{s2}let policy = policies[params.policy_offset + safe_idx];"
    )
    .unwrap();

    out.push_str(policy_init);

    writeln!(
        out,
        "{s2}for (var m: u32 = 0u; m < params.max_months; m = m + 1u) {{"
    )
    .unwrap();
    if cfg.is_vec4 {
        writeln!(out, "{s3}var month_ncf: vec4<f32> = vec4<f32>(0.0);").unwrap();
    } else {
        writeln!(out, "{s3}var month_ncf: f32 = 0.0;").unwrap();
    }
    writeln!(out, "{s3}if (pol_active && m < max_months) {{").unwrap();
    writeln!(out, "{s4}loop {{").unwrap();

    out.push_str(month_body);

    writeln!(out, "                    break;").unwrap();
    writeln!(out, "{s4}}}").unwrap();
    writeln!(out, "{s3}}}").unwrap();
    if cfg.is_vec4 {
        emit_wgsl_workgroup_neumaier_reduce_256_vec4(
            out,
            cfg.reduce_indent,
            cfg.reduce_body_indent,
        );
    } else {
        emit_wgsl_workgroup_neumaier_reduce_256(out, cfg.reduce_indent, cfg.reduce_body_indent);
    }
    writeln!(out, "{}}}", cfg.month_loop_close_indent).unwrap();
    out.push_str(post_month_loop);
    writeln!(out, "{s1}}}").unwrap();
    writeln!(out).unwrap();
    out.push_str(post_tile_loop);
    if let Some(comment) = cfg.fold_comment {
        writeln!(out, "{s1}{comment}").unwrap();
    }
    writeln!(
        out,
        "{s1}for (var m: u32 = li; m < params.max_months; m = m + 256u) {{"
    )
    .unwrap();
    writeln!(
        out,
        "{s2}let cell = (m * params.num_tiles + tile_idx) * params.num_scenarios + scenario_idx;"
    )
    .unwrap();
    writeln!(out, "{s2}agg_ncf[cell] = agg_ncf[cell] + agg_comp[cell];").unwrap();
    writeln!(out, "{s1}}}").unwrap();
    writeln!(out, "}}").unwrap();
}

/// Fold one chunk's `[month][tile][scenario]` `f32` device readback into an
/// [`AggregateCashFlows`] matrix in `f64` (with Neumaier compensation).
///
/// Validates both buffer shape and strict finiteness (`!v.is_finite()` fails
/// loudly with exact `(month, tile, scenario)` coordinates instead of silently
/// propagating `NaN` or `±Inf` into GPVAD/CTE).
pub fn accumulate_device_readback_f32(
    agg: &mut AggregateCashFlows,
    values: &[f32],
    num_tiles: u32,
    num_scenarios: u32,
) -> Result<(), String> {
    let tiles = num_tiles as usize;
    let s = num_scenarios as usize;
    if s == 0 || values.is_empty() {
        return Ok(());
    }
    if tiles == 0 {
        return Err("f32 readback num_tiles must be >= 1".to_string());
    }
    let month_stride = tiles * s;
    if !values.len().is_multiple_of(month_stride) {
        return Err(format!(
            "f32 readback length ({}) is not a multiple of [tiles ({tiles}) × scenarios ({s})]",
            values.len()
        ));
    }
    for (m, month_block) in values.chunks_exact(month_stride).enumerate() {
        for (tile, tile_row) in month_block.chunks_exact(s).enumerate() {
            for (sc, &v) in tile_row.iter().enumerate() {
                if !v.is_finite() {
                    return Err(format!(
                        "non-finite f32 value ({v}) in GPU device readback at month {m}, tile {tile}, scenario {sc}"
                    ));
                }
                if v != 0.0 {
                    agg.add(m, sc, v as f64);
                }
            }
        }
    }
    Ok(())
}

/// Host simulation of the production zero-atomic `f32` device accumulation in
/// `inner_loop.wgsl`:
/// - per-pair `f32` shader mirror (`project_pair_ncf_f32_shader_mirror`),
/// - 256-lane `f32` shared-memory binary tree reduction (`stride = 128..=1`),
/// - per-tile `f32` Neumaier compensation (`agg_ncf` + `agg_comp`) across
///   `stride_policies = num_tiles * 256`,
/// - final `agg_ncf + agg_comp` fold before host readback via
///   [`accumulate_device_readback_f32`].
///
/// The chunk size and tile count are arguments so CI can verify batching,
/// tiling, and policy-order invariance against [`GPU_F32_BATCHING_REL_TOL`]
/// without requiring GPU hardware.
pub fn simulate_device_accumulation_f32(
    policies: &[GpuPolicyInput],
    paths: &AggregateReservePaths,
    params: &PairProjectionParams<'_>,
    chunk_size: usize,
    num_tiles: u32,
) -> Result<AggregateCashFlows, String> {
    let s = paths.num_scenarios as usize;
    let m_max = paths.max_months as usize;
    let tiles = num_tiles.max(1) as usize;
    let chunk_size = chunk_size.max(1);
    let wg = WORKGROUP_SIZE as usize;
    let mut agg = AggregateCashFlows::new(m_max, s);
    if policies.is_empty() || s == 0 || m_max == 0 {
        return Ok(agg);
    }

    let credited_scen_major = transpose_to_scenario_major(&paths.credited_rates, s, m_max);
    let stride_policies = tiles * wg;

    for chunk_start in (0..policies.len()).step_by(chunk_size) {
        let chunk = &policies[chunk_start..(chunk_start + chunk_size).min(policies.len())];
        let mut agg_ncf = vec![0.0_f32; m_max * tiles * s];
        let mut agg_comp = vec![0.0_f32; m_max * tiles * s];

        for scen in 0..s {
            let credited = &credited_scen_major[scen * m_max..(scen + 1) * m_max];
            // Precompute per-policy monthly f32 NCFs for this chunk & scenario.
            let mut pair_ncfs: Vec<Vec<f32>> = Vec::with_capacity(chunk.len());
            for policy in chunk {
                pair_ncfs.push(project_pair_ncf_f32_shader_mirror(policy, credited, params).ncf);
            }

            for tile_idx in 0..tiles {
                let mut base = tile_idx * wg;
                while base < chunk.len() {
                    let active_end = (base + wg).min(chunk.len());
                    for m in 0..m_max {
                        let mut shared = [0.0_f32; 256];
                        for (li, ncf_vec) in pair_ncfs[base..active_end].iter().enumerate() {
                            if m < ncf_vec.len() {
                                shared[li] = ncf_vec[m];
                            }
                        }
                        // Exact binary tree reduction matching `inner_loop.wgsl` lines 365-380.
                        let mut stride = 128usize;
                        while stride >= 1 {
                            for li in 0..stride {
                                shared[li] += shared[li + stride];
                            }
                            stride >>= 1;
                        }
                        let wg_sum = shared[0];
                        if wg_sum != 0.0 {
                            let cell = (m * tiles + tile_idx) * s + scen;
                            let prev = agg_ncf[cell];
                            let t = prev + wg_sum;
                            let c = agg_comp[cell];
                            let next_c = if prev.abs() >= wg_sum.abs() {
                                c + ((prev - t) + wg_sum)
                            } else {
                                c + ((wg_sum - t) + prev)
                            };
                            agg_ncf[cell] = t;
                            agg_comp[cell] = next_c;
                        }
                    }
                    base += stride_policies;
                }
            }
        }

        // Fold Neumaier compensation into agg_ncf before readback (`inner_loop.wgsl` lines 400-403).
        for (dst, &comp) in agg_ncf.iter_mut().zip(&agg_comp) {
            *dst += comp;
        }
        accumulate_device_readback_f32(&mut agg, &agg_ncf, tiles as u32, s as u32)?;
    }

    Ok(agg)
}

// ────────────────────────────────────────────────────────────────────────
// Reserve from the aggregate matrix, allocation, CPU path
// ────────────────────────────────────────────────────────────────────────

/// The reserve statistic on an aggregate matrix.
#[derive(Debug, Clone)]
pub struct AggregateReserveOutcome {
    /// `Resv[s]` per scenario, in scenario order.
    pub scenario_reserves: Vec<f64>,
    /// The per-scenario detail (binding point, GPVAD, floor).
    pub scenario_details: Vec<ScenarioReserve>,
    /// Mean of the worst `(1 − cte_level)` fraction.
    pub stochastic_reserve: f64,
    /// The biting scenarios (ascending by reserve).
    pub biting_scenarios: Vec<usize>,
}

/// GPVAD per scenario and the aggregate CTE (design §1.3–1.4).
pub fn aggregate_reserve_from_ncf(
    ncf: &AggregateCashFlows,
    paths: &AggregateReservePaths,
    config: &GpuInnerLoopConfig,
) -> AggregateReserveOutcome {
    let s_count = ncf.num_scenarios();
    let max_m = ncf.max_months();
    let years = AggregateReservePaths::num_years(paths.max_months);
    let scenario_details: Vec<ScenarioReserve> = (0..s_count)
        .into_par_iter()
        .map_init(
            || {
                (
                    Vec::with_capacity(max_m),
                    Vec::with_capacity(max_m),
                    Vec::with_capacity(years),
                )
            },
            |(series, earned, discount), s| {
                ncf.scenario_series(s, series);
                paths.earned_for_into(s, earned);
                paths.discount_for_into(s, discount);
                let inputs = ScenarioReserveInputs {
                    basis: config.basis,
                    timing: config.timing,
                    starting_assets: config.starting_assets.amount,
                    allocated_pimr: config.allocated_pimr,
                    cash_surrender_value: config.cash_surrender_value,
                    earned_rate_monthly: earned,
                    discount_rate_annual: discount,
                };
                gpvad_scenario_reserve(series, &inputs)
            },
        )
        .collect();
    let scenario_reserves: Vec<f64> = scenario_details.iter().map(|r| r.reserve).collect();
    let cte = aggregate_cte(&scenario_reserves, config.cte_level);
    AggregateReserveOutcome {
        scenario_reserves,
        scenario_details,
        stochastic_reserve: cte.cte,
        biting_scenarios: cte.tail_indices,
    }
}

/// The `AllocationBasis::AccountValue` weights: inforce-weighted account
/// value, floored at zero (design §1.5).
pub fn account_value_weights(policies: &[GpuPolicyInput]) -> Vec<f64> {
    policies
        .iter()
        .map(|p| (p.account_value.max(0.0) * p.weight) as f64)
        .collect()
}

/// Allocate an aggregate amount to policies pro rata to weighted account
/// value (design §1.5) — `AllocationBasis::AccountValue`. Additive by
/// construction; a block with no positive account value splits equally.
pub fn allocate_by_account_value(total: f64, policies: &[GpuPolicyInput]) -> Vec<f64> {
    crate::gpvad::AllocationBasis::AccountValue
        .allocate(total, &account_value_weights(policies))
        .expect("account_value is the v1 allocation basis")
}

/// Project one `(policy_chunk, scenario_chunk)` tile into a contiguous
/// scenario-major buffer `[local_s][month]`. Policies are accumulated in exact
/// slice order so per-(month, scenario) floating-point rounding is invariant to
/// scenario tiling.
fn project_tile_sm<P: super::PolicyInputRef>(
    policies: &[P],
    credited_scen_major: &[f32],
    s_start: usize,
    s_end: usize,
    m_max: usize,
    cell_params: &[PairProjectionParams<'_>],
) -> Vec<f64> {
    let s_len = s_end - s_start;
    let mut tile_sm = vec![0.0f64; s_len * m_max];
    let single_cell = cell_params.len() == 1;
    let last_cell = cell_params.len() - 1;
    for (local_s, scen) in (s_start..s_end).enumerate() {
        let credited = &credited_scen_major[scen * m_max..(scen + 1) * m_max];
        let col = &mut tile_sm[local_s * m_max..(local_s + 1) * m_max];
        if single_cell {
            let params = &cell_params[0];
            for policy in policies {
                let _ = project_pair_ncf_f64_into(policy, credited, params, col);
            }
        } else {
            for policy in policies {
                let p_f64 = policy.to_ul_f64();
                let params = &cell_params[(p_f64.table_cell_index as usize).min(last_cell)];
                let _ = project_pair_ncf_f64_into(&p_f64, credited, params, col);
            }
        }
    }
    tile_sm
}

fn aggregate_ncf_cpu<P: super::PolicyInputRef + Sync>(
    policies: &[P],
    paths: &AggregateReservePaths,
    mortality_table: &[f32],
    lapse_table: &[f32],
    config: &GpuInnerLoopConfig,
) -> (AggregateCashFlows, usize) {
    let single_cell = [super::GpuCellTableInput {
        mortality_table,
        aux: config.aux.as_refs().with_lapse(lapse_table),
        coi_discount_rate_monthly: config.coi_discount_rate_monthly,
        expense_rate_monthly: config.expense_rate_monthly,
    }];
    aggregate_ncf_cpu_multi_cell(policies, paths, &single_cell, config)
}

fn aggregate_ncf_cpu_multi_cell<P: super::PolicyInputRef + Sync>(
    policies: &[P],
    paths: &AggregateReservePaths,
    cells: &[super::GpuCellTableInput<'_>],
    config: &GpuInnerLoopConfig,
) -> (AggregateCashFlows, usize) {
    let cell_params: Vec<PairProjectionParams<'_>> = cells
        .iter()
        .map(|cell| PairProjectionParams {
            mortality_table: cell.mortality_table,
            aux: cell.aux,
            corridor_factor: config.corridor_factor,
            coi_discount_rate_monthly: cell.coi_discount_rate_monthly,
            expense_rate_monthly: cell.expense_rate_monthly,
        })
        .collect();
    let s = paths.num_scenarios as usize;
    let m_max = paths.max_months as usize;
    const POLICY_CHUNK: usize = 256;
    const WAVE_POLICY_CHUNKS: usize = 64;

    if policies.is_empty() || cell_params.is_empty() {
        return (AggregateCashFlows::new(m_max, s), 0);
    }
    let num_policy_chunks = policies.len().div_ceil(POLICY_CHUNK);
    if s == 0 || m_max == 0 {
        return (AggregateCashFlows::new(m_max, s), num_policy_chunks);
    }

    let credited_scen_major = transpose_to_scenario_major(&paths.credited_rates, s, m_max);
    let num_threads = rayon::current_num_threads().max(1);
    let target_tasks = num_threads * 4;

    // Fast path for a single policy chunk (e.g. policies.len() <= 256):
    // each scenario cell receives a single policy-chunk sum, so no inter-chunk
    // Neumaier fold is needed; normalizing `-0.0` via `+ 0.0` matches
    // `neumaier_add(0.0, 0.0, v)` bit-for-bit.
    if num_policy_chunks == 1 {
        let desired_scen_chunks = target_tasks.min(s).max(1);
        let scen_chunk_size = s.div_ceil(desired_scen_chunks).max(1);
        let num_scen_chunks = s.div_ceil(scen_chunk_size);

        let tiles: Vec<Vec<f64>> = (0..num_scen_chunks)
            .into_par_iter()
            .map(|s_idx| {
                let s_start = s_idx * scen_chunk_size;
                let s_end = (s_start + scen_chunk_size).min(s);
                project_tile_sm(
                    policies,
                    &credited_scen_major,
                    s_start,
                    s_end,
                    m_max,
                    &cell_params,
                )
            })
            .collect();

        let mut ncf_mm = vec![0.0f64; m_max * s];
        ncf_mm.par_chunks_mut(s).enumerate().for_each(|(m, row)| {
            for (s_idx, tile) in tiles.iter().enumerate() {
                let s_start = s_idx * scen_chunk_size;
                let s_end = (s_start + scen_chunk_size).min(s);
                let s_len = s_end - s_start;
                for local_s in 0..s_len {
                    row[s_start + local_s] = tile[local_s * m_max + m] + 0.0;
                }
            }
        });
        let comp_mm = vec![0.0f64; m_max * s];
        return (AggregateCashFlows::from_raw(m_max, s, ncf_mm, comp_mm), 1);
    }

    // Multi-policy-chunk path: process waves of policy chunks, accumulating each
    // wave into scenario-major (sum_sm, comp_sm) buffers in ascending policy-chunk
    // order (parallelized across scenarios), then transpose once to month-major.
    let mut sum_sm = vec![0.0f64; s * m_max];
    let mut comp_sm = vec![0.0f64; s * m_max];

    for wave_start_chunk in (0..num_policy_chunks).step_by(WAVE_POLICY_CHUNKS) {
        let wave_end_chunk = (wave_start_chunk + WAVE_POLICY_CHUNKS).min(num_policy_chunks);
        let wave_p_chunks = wave_end_chunk - wave_start_chunk;
        let desired_scen_chunks = target_tasks.div_ceil(wave_p_chunks).min(s).max(1);
        let scen_chunk_size = s.div_ceil(desired_scen_chunks).max(1);
        let num_scen_chunks = s.div_ceil(scen_chunk_size);
        let total_tiles = wave_p_chunks * num_scen_chunks;

        let tiles: Vec<Vec<f64>> = (0..total_tiles)
            .into_par_iter()
            .map(|tile_idx| {
                let local_p_idx = tile_idx / num_scen_chunks;
                let s_idx = tile_idx % num_scen_chunks;
                let p_idx = wave_start_chunk + local_p_idx;
                let p_start = p_idx * POLICY_CHUNK;
                let p_end = (p_start + POLICY_CHUNK).min(policies.len());
                let s_start = s_idx * scen_chunk_size;
                let s_end = (s_start + scen_chunk_size).min(s);
                project_tile_sm(
                    &policies[p_start..p_end],
                    &credited_scen_major,
                    s_start,
                    s_end,
                    m_max,
                    &cell_params,
                )
            })
            .collect();

        sum_sm
            .par_chunks_mut(m_max)
            .zip(comp_sm.par_chunks_mut(m_max))
            .enumerate()
            .for_each(|(scen, (sum_col, comp_col))| {
                let s_idx = scen / scen_chunk_size;
                let s_start = s_idx * scen_chunk_size;
                let local_s = scen - s_start;
                let col_offset = local_s * m_max;
                for local_p_idx in 0..wave_p_chunks {
                    let tile = &tiles[local_p_idx * num_scen_chunks + s_idx];
                    let src_col = &tile[col_offset..col_offset + m_max];
                    for ((sum, comp), &v) in
                        sum_col.iter_mut().zip(comp_col.iter_mut()).zip(src_col)
                    {
                        crate::gpvad::neumaier_add(sum, comp, v);
                    }
                }
            });
    }

    let mut ncf_mm = vec![0.0f64; m_max * s];
    let mut comp_mm = vec![0.0f64; m_max * s];
    ncf_mm
        .par_chunks_mut(s)
        .zip(comp_mm.par_chunks_mut(s))
        .enumerate()
        .for_each(|(m, (ncf_row, comp_row))| {
            for scen in 0..s {
                ncf_row[scen] = sum_sm[scen * m_max + m];
                comp_row[scen] = comp_sm[scen * m_max + m];
            }
        });
    (
        AggregateCashFlows::from_raw(m_max, s, ncf_mm, comp_mm),
        num_policy_chunks,
    )
}

/// Intermediate aggregate net cash-flow matrix produced by the GPU or CPU
/// liability phase before GPVAD/CTE aggregation and policy allocation.
///
/// Heterogeneous multi-cell dispatch uses this directly so GPVAD + CTE +
/// allocation run once for the whole block instead of once per cell.
#[derive(Debug, Clone)]
pub struct GpuNcfResult {
    pub aggregate_ncf: AggregateCashFlows,
    pub provenance: crate::gpvad::AggregateReserveProvenance,
    pub num_policies: usize,
    pub num_scenarios: u32,
    pub gpu_elapsed: std::time::Duration,
    pub used_gpu: bool,
    pub chunks: usize,
    pub num_tiles: u32,
}

/// CPU reference liability phase returning only the aggregate net cash-flow
/// matrix (skipping per-scenario GPVAD, CTE, and AV allocation).
pub fn run_aggregate_ncf_cpu(
    policies: &[GpuPolicyInput],
    paths: &AggregateReservePaths,
    mortality_table: &[f32],
    lapse_table: &[f32],
    config: &GpuInnerLoopConfig,
) -> Result<GpuNcfResult, String> {
    config.validate()?;
    let start = std::time::Instant::now();
    let (agg, chunks) = aggregate_ncf_cpu(policies, paths, mortality_table, lapse_table, config);
    Ok(GpuNcfResult {
        aggregate_ncf: agg,
        provenance: config.provenance(paths.discount_source, 1, AccumulationMode::ExactCpuF64),
        num_policies: policies.len(),
        num_scenarios: paths.num_scenarios,
        gpu_elapsed: start.elapsed(),
        used_gpu: false,
        chunks,
        num_tiles: 1,
    })
}

/// Full-precision (`UlPolicyInputF64`) CPU reference liability phase returning
/// only the aggregate net cash-flow matrix (zero `f32` input narrowing).
pub fn run_aggregate_ncf_cpu_f64(
    policies: &[UlPolicyInputF64],
    paths: &AggregateReservePaths,
    mortality_table: &[f32],
    lapse_table: &[f32],
    config: &GpuInnerLoopConfig,
) -> Result<GpuNcfResult, String> {
    config.validate()?;
    let start = std::time::Instant::now();
    let (agg, chunks) = aggregate_ncf_cpu(policies, paths, mortality_table, lapse_table, config);
    Ok(GpuNcfResult {
        aggregate_ncf: agg,
        provenance: config.provenance(paths.discount_source, 1, AccumulationMode::ExactCpuF64),
        num_policies: policies.len(),
        num_scenarios: paths.num_scenarios,
        gpu_elapsed: start.elapsed(),
        used_gpu: false,
        chunks,
        num_tiles: 1,
    })
}

/// Multi-cell CPU reference liability phase (`GpuPolicyInput`, `#431`).
pub fn run_aggregate_ncf_cpu_multi_cell(
    policies: &[GpuPolicyInput],
    paths: &AggregateReservePaths,
    cells: &[super::GpuCellTableInput<'_>],
    config: &GpuInnerLoopConfig,
) -> Result<GpuNcfResult, String> {
    config.validate()?;
    for (idx, cell) in cells.iter().enumerate() {
        super::validate_banded_coi_table(cell.aux.banded_coi_table)
            .map_err(|e| format!("cell {idx}: {e}"))?;
    }
    let start = std::time::Instant::now();
    let (agg, chunks) = aggregate_ncf_cpu_multi_cell(policies, paths, cells, config);
    Ok(GpuNcfResult {
        aggregate_ncf: agg,
        provenance: config.provenance(paths.discount_source, 1, AccumulationMode::ExactCpuF64),
        num_policies: policies.len(),
        num_scenarios: paths.num_scenarios,
        gpu_elapsed: start.elapsed(),
        used_gpu: false,
        chunks,
        num_tiles: 1,
    })
}

/// Full-precision (`UlPolicyInputF64`) multi-cell CPU reference liability phase (`#431`).
pub fn run_aggregate_ncf_cpu_f64_multi_cell(
    policies: &[UlPolicyInputF64],
    paths: &AggregateReservePaths,
    cells: &[super::GpuCellTableInput<'_>],
    config: &GpuInnerLoopConfig,
) -> Result<GpuNcfResult, String> {
    config.validate()?;
    for (idx, cell) in cells.iter().enumerate() {
        super::validate_banded_coi_table(cell.aux.banded_coi_table)
            .map_err(|e| format!("cell {idx}: {e}"))?;
    }
    let start = std::time::Instant::now();
    let (agg, chunks) = aggregate_ncf_cpu_multi_cell(policies, paths, cells, config);
    Ok(GpuNcfResult {
        aggregate_ncf: agg,
        provenance: config.provenance(paths.discount_source, 1, AccumulationMode::ExactCpuF64),
        num_policies: policies.len(),
        num_scenarios: paths.num_scenarios,
        gpu_elapsed: start.elapsed(),
        used_gpu: false,
        chunks,
        num_tiles: 1,
    })
}

/// The f64 reference on the aggregate contract (REQ-208): the aggregate
/// matrix from [`aggregate_ncf_cpu`], then the GPVAD reserve per scenario,
/// the CTE and the allocations. The aggregation is exact on this path; only
/// the per-pair trajectory differs from the device. Fails only at the
/// config-time gates ([`GpuInnerLoopConfig::validate`]).
pub fn run_aggregate_reserve_cpu(
    policies: &[GpuPolicyInput],
    paths: &AggregateReservePaths,
    mortality_table: &[f32],
    lapse_table: &[f32],
    config: &GpuInnerLoopConfig,
) -> Result<GpuReserveResult, String> {
    let start = std::time::Instant::now();
    let ncf = run_aggregate_ncf_cpu(policies, paths, mortality_table, lapse_table, config)?;
    let outcome = aggregate_reserve_from_ncf(&ncf.aggregate_ncf, paths, config);
    let weights = account_value_weights(policies);
    let allocated = config
        .allocation_basis
        .allocate(outcome.stochastic_reserve, &weights)?;
    let allocated_starting_assets = config
        .allocation_basis
        .allocate(config.starting_assets.amount, &weights)?;
    Ok(GpuReserveResult {
        aggregate_ncf: ncf.aggregate_ncf,
        scenario_reserves: outcome.scenario_reserves,
        stochastic_reserve: outcome.stochastic_reserve,
        biting_scenarios: outcome.biting_scenarios,
        allocated_policy_reserves: allocated,
        allocated_starting_assets,
        provenance: ncf.provenance,
        num_policies: ncf.num_policies,
        num_scenarios: ncf.num_scenarios,
        gpu_elapsed: start.elapsed(),
        used_gpu: false,
        chunks: ncf.chunks,
        num_tiles: 1,
        model_tier: crate::gpvad::ReserveModelTier::SimplifiedKernel,
    })
}

/// Full-precision (`UlPolicyInputF64`) CPU reference on the aggregate contract.
pub fn run_aggregate_reserve_cpu_f64(
    policies: &[UlPolicyInputF64],
    paths: &AggregateReservePaths,
    mortality_table: &[f32],
    lapse_table: &[f32],
    config: &GpuInnerLoopConfig,
) -> Result<GpuReserveResult, String> {
    let start = std::time::Instant::now();
    let ncf = run_aggregate_ncf_cpu_f64(policies, paths, mortality_table, lapse_table, config)?;
    let outcome = aggregate_reserve_from_ncf(&ncf.aggregate_ncf, paths, config);
    let weights: Vec<f64> = policies
        .iter()
        .map(|p| (p.account_value * p.weight).max(0.0))
        .collect();
    let allocated = config
        .allocation_basis
        .allocate(outcome.stochastic_reserve, &weights)?;
    let allocated_starting_assets = config
        .allocation_basis
        .allocate(config.starting_assets.amount, &weights)?;
    Ok(GpuReserveResult {
        aggregate_ncf: ncf.aggregate_ncf,
        scenario_reserves: outcome.scenario_reserves,
        stochastic_reserve: outcome.stochastic_reserve,
        biting_scenarios: outcome.biting_scenarios,
        allocated_policy_reserves: allocated,
        allocated_starting_assets,
        provenance: ncf.provenance,
        num_policies: ncf.num_policies,
        num_scenarios: ncf.num_scenarios,
        gpu_elapsed: start.elapsed(),
        used_gpu: false,
        chunks: ncf.chunks,
        num_tiles: 1,
        model_tier: crate::gpvad::ReserveModelTier::SimplifiedKernel,
    })
}

/// The VM-20 §4 deterministic reserve as a starting-asset seed (REQ-301,
/// REQ-302): the **same projection** as the stochastic run — same kernel
/// contract, same tables, same config — on the prescribed deterministic
/// scenario alone, with the statistic present-valued at the net asset earned
/// rate ([`deterministic_reserve_pv`]) rather than the stochastic reserve's
/// Treasury × 1.05 path. `dr_paths` must be that one scenario, marked
/// [`DiscountPathSource::NetAssetEarnedRate`] (build it with
/// [`AggregateReservePaths::scenario`] and [`AggregateReservePaths::with_naer_discount`]);
/// a table built for the SR is refused rather than silently reused. Less the
/// allocated PIMR (§4.A).
pub fn deterministic_reserve_seed(
    policies: &[GpuPolicyInput],
    dr_paths: &AggregateReservePaths,
    mortality_table: &[f32],
    lapse_table: &[f32],
    config: &GpuInnerLoopConfig,
) -> Result<StartingAssets, String> {
    config.validate()?;
    if dr_paths.num_scenarios != 1 {
        return Err(format!(
            "deterministic reserve seed needs the single prescribed scenario, got {} scenarios",
            dr_paths.num_scenarios
        ));
    }
    if dr_paths.discount_source != DiscountPathSource::NetAssetEarnedRate {
        return Err(format!(
            "deterministic reserve seed discounts at the net asset earned rate (VM-20 §7.H.3); \
             the supplied paths carry the {} table (REQ-302)",
            dr_paths.discount_source.as_str()
        ));
    }
    let (agg, _) = aggregate_ncf_cpu(policies, dr_paths, mortality_table, lapse_table, config);
    let mut series = Vec::with_capacity(agg.max_months());
    agg.scenario_series(0, &mut series);
    let dr = deterministic_reserve_pv(&series, &dr_paths.earned_for(0), config.timing)
        - config.allocated_pimr;
    Ok(StartingAssets::deterministic_reserve(dr))
}

#[cfg(test)]
mod tests {
    use super::super::AuxTableRefs;
    use super::*;
    use crate::gpvad::RegulatoryBasis;

    fn mortality() -> Vec<f32> {
        (0..1440u32)
            .map(|am| {
                let annual = 0.0005 * 1.1_f64.powf(am as f64 / 120.0);
                (1.0 - (1.0 - annual).powf(1.0 / 12.0)) as f32
            })
            .collect()
    }

    fn lapse() -> Vec<f32> {
        vec![(1.0 - (1.0 - 0.05_f64).powf(1.0 / 12.0)) as f32; 720]
    }

    /// Deterministic scenario-major credited paths, oscillating around 4%.
    fn credited(num_scenarios: u32, months: u32) -> Vec<f32> {
        (0..num_scenarios)
            .flat_map(|s| {
                (0..months).map(move |m| {
                    (0.04 / 12.0 + 0.02 / 12.0 * ((m as f64 * 0.13 + s as f64 * 0.71).sin())) as f32
                })
            })
            .collect()
    }

    fn policy(face: f32, months: u32, age: u32, weight: f32) -> GpuPolicyInput {
        GpuPolicyInput {
            account_value: face * 0.10,
            face_amount: face,
            premium_monthly: face * 0.008 / 12.0,
            attained_age_months: age * 12,
            remaining_months: months,
            policy_month: 1,
            weight,
            ..Default::default()
        }
    }

    fn block(n: usize, months: u32) -> Vec<GpuPolicyInput> {
        (0..n)
            .map(|p| {
                policy(
                    20_000.0 + 15_000.0 * (p % 9) as f32,
                    months,
                    35 + (p % 30) as u32,
                    1.0,
                )
            })
            .collect()
    }

    fn params<'a>(mort: &'a [f32], lapse: &'a [f32]) -> PairProjectionParams<'a> {
        PairProjectionParams {
            mortality_table: mort,
            aux: AuxTableRefs {
                lapse_table: lapse,
                ..Default::default()
            },
            corridor_factor: 1.0,
            expense_rate_monthly: 0.001,
            ..Default::default()
        }
    }

    fn config(num_scenarios: u32, months: u32) -> GpuInnerLoopConfig {
        GpuInnerLoopConfig {
            num_scenarios,
            max_months: months,
            starting_assets: StartingAssets::explicit(250_000.0),
            ..Default::default()
        }
    }

    /// Stated-tolerance batching, tiling, and permutation invariance for the
    /// production `f32` 256-lane workgroup tree-reduction + Neumaier kernel
    /// (AGENTS.md §4 execution-path invariance).
    ///
    /// Uses 300 heterogeneous policies (crossing the 256-lane workgroup boundary
    /// with mixed large/small face amounts to exercise `f32` non-associativity)
    /// across chunk boundaries, tile counts, and reversed/shuffled policy orders,
    /// asserting both cell-level NCF and final GPVAD/CTE reserves stay within
    /// `GPU_F32_BATCHING_REL_TOL` (and `GPU_F32_BATCHING_ABS_FLOOR`).
    #[test]
    fn device_accumulation_is_invariant_to_chunking_tiling_and_policy_order() {
        let months = 120u32;
        let s = 16u32;
        let mort = mortality();
        let lapse = lapse();
        let params = params(&mort, &lapse);
        let paths = AggregateReservePaths::flat(&credited(s, months), s, months, 0.045, 0.04);
        let cfg = config(s, months);

        // 300 heterogeneous policies (> 256 WG_SIZE) with wide face-amount spread
        // ($50k .. $2.5M) so tree-sum reordering genuinely perturbs f32 rounding.
        let mut policies = block(300, months);
        for (i, p) in policies.iter_mut().enumerate() {
            let mult = match i % 5 {
                0 => 10.0,
                1 => 0.25,
                2 => 3.5,
                3 => 0.5,
                _ => 1.0,
            };
            p.face_amount *= mult;
            p.account_value *= mult;
            p.premium_monthly *= mult;
        }

        let baseline =
            simulate_device_accumulation_f32(&policies, &paths, &params, usize::MAX, 1).unwrap();
        let base_vec = baseline.to_vec();
        assert!(
            base_vec.iter().any(|&v| v != 0.0),
            "fixture must post cash flows"
        );
        let base_res = aggregate_reserve_from_ncf(&baseline, &paths, &cfg);

        // 1. Chunking + tile-count sweep (crossing 256-lane boundaries).
        for &(chunk_size, tiles, label) in &[
            (257usize, 2u32, "chunk=257,tiles=2"),
            (100, 3, "chunk=100,tiles=3"),
            (37, 4, "chunk=37,tiles=4"),
        ] {
            let variant =
                simulate_device_accumulation_f32(&policies, &paths, &params, chunk_size, tiles)
                    .unwrap();
            let var_vec = variant.to_vec();
            for (idx, (&a, &b)) in base_vec.iter().zip(&var_vec).enumerate() {
                let scale = a.abs().max(b.abs());
                let tol = (GPU_F32_BATCHING_REL_TOL * scale).max(GPU_F32_BATCHING_ABS_FLOOR);
                assert!(
                    (a - b).abs() <= tol,
                    "{label} cell {idx}: {a} vs {b} (|diff|={:.4e} > tol={tol:.4e})",
                    (a - b).abs()
                );
            }
            let var_res = aggregate_reserve_from_ncf(&variant, &paths, &cfg);
            let cte_scale = base_res
                .stochastic_reserve
                .abs()
                .max(var_res.stochastic_reserve.abs());
            let cte_tol = (GPU_F32_BATCHING_REL_TOL * cte_scale).max(GPU_F32_BATCHING_ABS_FLOOR);
            assert!(
                (base_res.stochastic_reserve - var_res.stochastic_reserve).abs() <= cte_tol,
                "{label} CTE: {} vs {}",
                base_res.stochastic_reserve,
                var_res.stochastic_reserve
            );
        }

        // 2. Policy-order permutations (reversed + deterministic stride shuffle).
        let mut reversed = policies.clone();
        reversed.reverse();
        let mut shuffled = Vec::with_capacity(policies.len());
        for k in 0..policies.len() {
            shuffled.push(policies[(k * 73 + 19) % policies.len()]);
        }
        for (perm, label) in [(&reversed, "reversed"), (&shuffled, "shuffled")] {
            let variant = simulate_device_accumulation_f32(perm, &paths, &params, 130, 2).unwrap();
            let var_vec = variant.to_vec();
            for (idx, (&a, &b)) in base_vec.iter().zip(&var_vec).enumerate() {
                let scale = a.abs().max(b.abs());
                let tol = (GPU_F32_BATCHING_REL_TOL * scale).max(GPU_F32_BATCHING_ABS_FLOOR);
                assert!(
                    (a - b).abs() <= tol,
                    "permutation {label} cell {idx}: {a} vs {b} (|diff|={:.4e} > tol={tol:.4e})",
                    (a - b).abs()
                );
            }
            let var_res = aggregate_reserve_from_ncf(&variant, &paths, &cfg);
            let cte_scale = base_res
                .stochastic_reserve
                .abs()
                .max(var_res.stochastic_reserve.abs());
            let cte_tol = (GPU_F32_BATCHING_REL_TOL * cte_scale).max(GPU_F32_BATCHING_ABS_FLOOR);
            assert!(
                (base_res.stochastic_reserve - var_res.stochastic_reserve).abs() <= cte_tol,
                "permutation {label} CTE: {} vs {}",
                base_res.stochastic_reserve,
                var_res.stochastic_reserve
            );
        }
    }

    /// Aggregation additivity on the `f32` device mirror: two policies together
    /// equal the sum of the two run separately within `GPU_F32_BATCHING_REL_TOL`.
    #[test]
    fn device_accumulation_is_linear_in_policies() {
        let months = 120u32;
        let s = 4u32;
        let mort = mortality();
        let lapse = lapse();
        let params = params(&mort, &lapse);
        let paths = AggregateReservePaths::flat(&credited(s, months), s, months, 0.045, 0.04);
        let a = policy(100_000.0, months, 40, 1.0);
        let b = policy(250_000.0, months, 55, 0.6);
        let together =
            simulate_device_accumulation_f32(&[a, b], &paths, &params, usize::MAX, 2).unwrap();
        let alone_a =
            simulate_device_accumulation_f32(&[a], &paths, &params, usize::MAX, 2).unwrap();
        let alone_b =
            simulate_device_accumulation_f32(&[b], &paths, &params, usize::MAX, 2).unwrap();
        for (idx, (&t, (&va, &vb))) in together
            .to_vec()
            .iter()
            .zip(alone_a.to_vec().iter().zip(alone_b.to_vec().iter()))
            .enumerate()
        {
            let summed = va + vb;
            let tol = (GPU_F32_BATCHING_REL_TOL * t.abs().max(summed.abs()))
                .max(GPU_F32_BATCHING_ABS_FLOOR);
            assert!(
                (t - summed).abs() <= tol,
                "cell {idx}: together={t} vs summed={summed}"
            );
        }
    }

    /// REQ-202: accumulator memory depends on `(months, scenarios, tiles)` only,
    /// and `choose_num_tiles_and_plan` splits chunks cleanly when policy storage
    /// exceeds the device's binding limit.
    #[test]
    fn accumulator_is_policy_independent_and_chunks_fit_the_dispatch_limit() {
        assert_eq!(accumulator_bytes(840, 1000, 1), 840 * 1000 * 4);
        let ten = accumulator_bytes(600, 200, 1);
        assert_eq!(ten, accumulator_bytes(600, 200, 1));
        assert!(ten < 128 << 20, "inside the default storage binding limit");

        // Tight 4 MiB storage binding limit forces 100,000 × 128B (~12.8 MB) policies
        // into multiple chunks while keeping accumulator (600 * 1000 * 1 * 4 = 2.4 MB) legal.
        let (tiles, plan) =
            choose_num_tiles_and_plan(100_000, 1_000, 600, 65_535, 4 * 1024 * 1024, 0)
                .expect("plan");
        assert_eq!(tiles, 1);
        let mut covered = 0;
        for c in &plan.chunks {
            assert!(
                (c.len() * std::mem::size_of::<GpuPolicyInput>()) as u64 <= 4 * 1024 * 1024,
                "chunk {c:?} exceeds storage binding limit"
            );
            assert_eq!(c.start, covered);
            covered = c.end;
        }
        assert_eq!(covered, 100_000, "every policy is dispatched exactly once");
        assert!(
            plan.chunks.len() >= 4,
            "100k policies (~12.8 MB) needs >= 4 chunks under a 4 MiB binding limit"
        );
    }

    #[test]
    fn accumulate_device_readback_f32_rejects_nan_infinity_and_bad_shape() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut agg = AggregateCashFlows::new(2, 2);
            let vals = vec![1.0_f32, 2.0, bad, 4.0];
            let err = accumulate_device_readback_f32(&mut agg, &vals, 1, 2)
                .expect_err("non-finite GPU readback must fail");
            assert!(
                err.contains("non-finite f32 value"),
                "unexpected error message: {err}"
            );
        }
        let mut agg = AggregateCashFlows::new(2, 2);
        let err_shape = accumulate_device_readback_f32(&mut agg, &[1.0, 2.0, 3.0], 1, 2)
            .expect_err("misaligned readback slice must fail");
        assert!(err_shape.contains("not a multiple"), "{err_shape}");

        let err_tiles = accumulate_device_readback_f32(&mut agg, &[1.0, 2.0], 0, 2)
            .expect_err("zero tiles must fail");
        assert!(err_tiles.contains("num_tiles"), "{err_tiles}");
    }

    /// REQ-208: the CPU reference is deterministic across runs (fixed chunk
    /// order fold), and its aggregate equals a sequential f64 sum.
    #[test]
    fn cpu_path_is_deterministic_and_matches_a_sequential_fold() {
        let months = 120u32;
        let s = 8u32;
        let mort = mortality();
        let lapse = lapse();
        let paths = AggregateReservePaths::flat(&credited(s, months), s, months, 0.045, 0.04);
        let policies = block(600, months); // > 2 Rayon chunks of 256
        let cfg = config(s, months);
        let a = run_aggregate_reserve_cpu(&policies, &paths, &mort, &lapse, &cfg).unwrap();
        let b = run_aggregate_reserve_cpu(&policies, &paths, &mort, &lapse, &cfg).unwrap();
        assert_eq!(a.aggregate_ncf, b.aggregate_ncf);
        assert_eq!(
            a.stochastic_reserve.to_bits(),
            b.stochastic_reserve.to_bits()
        );
        assert_eq!(a.chunks, 3);
        assert!(!a.used_gpu);

        // Sequential f64 sum of the same pairs (no chunking) agrees to
        // rounding — the chunk fold is compensated, the plain sum is not.
        let params = params(&mort, &lapse);
        let mut plain = vec![0.0f64; months as usize * s as usize];
        for p in &policies {
            for scen in 0..s as usize {
                let pair = project_pair_ncf_f64(p, &paths.credited_for(scen), &params);
                for (m, v) in pair.ncf.iter().enumerate() {
                    plain[m * s as usize + scen] += v;
                }
            }
        }
        for (x, y) in a.aggregate_ncf.to_vec().iter().zip(&plain) {
            assert!((x - y).abs() <= 1e-9 * y.abs().max(1.0), "{x} vs {y}");
        }
    }

    /// REQ-209, CPU-simulated f32 leg: the device simulation (f32 mirror +
    /// fixed point + integer banks) agrees with the f64 reference on every
    /// scenario reserve and on the CTE within the tolerance rescaled to the
    /// aggregate gross benefits, plus the fixed-point rounding term.
    ///
    /// Tolerance derivation: the per-pair `numerical-hardening` hybrid
    /// (2e-5 × gross benefit PV, floor $0.05) becomes, on the aggregate,
    /// 2e-5 × Σ_p gross benefits under that scenario (undiscounted — a
    /// scale, not a statistic; discounting only makes it smaller), and the
    /// fixed-point conversion adds at most half a unit per (pair, month):
    /// `0.5 / scale × policies × months`. The CTE arm uses 1e-5 against the
    /// largest scenario's gross benefits.
    #[test]
    fn simulated_device_matches_f64_reference_within_aggregate_tolerance() {
        let months = 600u32;
        let s = 32u32;
        let mort = mortality();
        let lapse = lapse();
        let params = params(&mort, &lapse);
        let paths = AggregateReservePaths::flat(&credited(s, months), s, months, 0.045, 0.04);
        let policies = block(48, months);
        let cfg = config(s, months);

        let reference = run_aggregate_reserve_cpu(&policies, &paths, &mort, &lapse, &cfg).unwrap();
        let agg = simulate_device_accumulation_f32(&policies, &paths, &params, 16, 4).unwrap();
        let device = aggregate_reserve_from_ncf(&agg, &paths, &cfg);

        let mut worst_gross = 0.0f64;
        for scen in 0..s as usize {
            let gross: f64 = policies
                .iter()
                .map(|p| project_pair_ncf_f64(p, &paths.credited_for(scen), &params).gross_benefits)
                .sum();
            worst_gross = worst_gross.max(gross);
            let tol = (2e-5 * gross).max(0.05);
            let err = (device.scenario_reserves[scen] - reference.scenario_reserves[scen]).abs();
            assert!(
                err <= tol,
                "scenario {scen}: simulated {} vs reference {} — |err| {err:.4} > tol {tol:.4}",
                device.scenario_reserves[scen],
                reference.scenario_reserves[scen]
            );
        }
        let cte_tol = (1e-5 * worst_gross).max(0.01);
        let cte_err = (device.stochastic_reserve - reference.stochastic_reserve).abs();
        assert!(
            cte_err <= cte_tol,
            "CTE |err| {cte_err:.4} > tol {cte_tol:.4}"
        );
        assert!(reference.stochastic_reserve > 0.0);
    }

    /// The inforce weight scales a policy's contribution linearly, in the
    /// reference and the mirror alike.
    #[test]
    fn weight_scales_the_pair_cash_flows() {
        let mort = mortality();
        let lapse = lapse();
        let params = params(&mort, &lapse);
        let rates = vec![0.003f32; 120];
        let full = policy(100_000.0, 120, 45, 1.0);
        let half = policy(100_000.0, 120, 45, 0.5);
        let f = project_pair_ncf_f64(&full, &rates, &params);
        let h = project_pair_ncf_f64(&half, &rates, &params);
        assert_eq!(f.ncf.len(), h.ncf.len());
        for (a, b) in f.ncf.iter().zip(&h.ncf) {
            assert!((a * 0.5 - b).abs() <= 1e-12 * a.abs().max(1.0));
        }
        assert!((f.gross_benefits * 0.5 - h.gross_benefits).abs() < 1e-9);
        let f32m = project_pair_ncf_f32_shader_mirror(&full, &rates, &params);
        assert_eq!(f32m.ncf.len(), f.ncf.len());
    }

    /// Sign convention through the pipeline (REQ-108 shape): a paid-up block
    /// posts outflows (negative), a heavily premium-paying one inflows early.
    #[test]
    fn pipeline_sign_convention_is_inflow_positive() {
        let mort = mortality();
        let lapse = lapse();
        let params = params(&mort, &lapse);
        let rates = vec![0.003f32; 60];
        let mut paid_up = policy(100_000.0, 60, 45, 1.0);
        paid_up.premium_monthly = 0.0;
        let out = project_pair_ncf_f64(&paid_up, &rates, &params);
        assert!(
            out.ncf.iter().all(|v| *v <= 0.0),
            "paid-up: every month is an outflow"
        );
        let mut payer = policy(100_000.0, 60, 45, 1.0);
        payer.premium_monthly = 2_000.0;
        let inn = project_pair_ncf_f64(&payer, &rates, &params);
        assert!(inn.ncf[0] > 0.0, "premium exceeds month-1 benefits: inflow");
    }

    /// Paths: `flat` transposes to month-major and the per-scenario accessors
    /// invert it; the VM-20 discount table reads the one-year point × 1.05 at
    /// each year's first month.
    #[test]
    fn paths_transpose_and_vm20_table() {
        let s = 3u32;
        let months = 25u32;
        let cr: Vec<f32> = (0..s * months).map(|i| i as f32 * 0.001).collect();
        let paths = AggregateReservePaths::flat(&cr, s, months, 0.05, 0.03);
        for scen in 0..s as usize {
            let col = paths.credited_for(scen);
            let expected: Vec<f32> = (0..months as usize)
                .map(|m| cr[scen * months as usize + m])
                .collect();
            assert_eq!(col, expected);
            assert_eq!(paths.discount_for(scen), vec![0.03; 3]);
            let em = paths.earned_for(scen)[0];
            assert!((em - ((1.05f64).powf(1.0 / 12.0) - 1.0)).abs() < 1e-7);
        }
        assert_eq!(AggregateReservePaths::num_years(25), 3);

        use crate::scenario::generator::{GeneratedMonth, GeneratedScenario};
        let scenario = |base: f64| GeneratedScenario {
            scenario_index: 0,
            months: (0..30)
                .map(|m| GeneratedMonth {
                    month: m,
                    risk_free_rate: base,
                    credit_spread: 0.01,
                    yield_curve: vec![
                        (6, base + 0.001 * m as f64),
                        (24, base + 0.01 + 0.001 * m as f64),
                    ],
                    equity_return: None,
                    asset_class_returns: None,
                    factor_values: [0.0; 3],
                    derived: Vec::new(),
                })
                .collect(),
        };
        let table = vm20_sr_discount_table(&[scenario(0.03), scenario(0.05)], 30);
        assert_eq!(table.len(), 3 * 2);
        // Year 0 month 0: one-year point interpolates 6mo→24mo at 12mo:
        // base + 0.01 × (12−6)/(24−6) = base + 0.00333…, × 1.05.
        let expect0 = (0.03 + 0.01 * 6.0 / 18.0) * 1.05;
        assert!((table[0] - expect0).abs() < 1e-12);
        // Year 1 uses month 12; year 2 uses month 24.
        let expect1 = (0.03 + 0.012 + (0.01 + 0.012 - 0.012) * 6.0 / 18.0) * 1.05;
        assert!(
            (table[2] - expect1).abs() < 1e-12,
            "{} vs {expect1}",
            table[2]
        );
        assert!(table[1] > table[0], "the 5% scenario discounts higher");
    }

    /// Allocation: AV pro rata (weighted), additive, with the zero-AV fallback.
    #[test]
    fn allocation_is_av_pro_rata_and_additive() {
        let mut a = policy(1.0, 12, 40, 1.0);
        a.account_value = 300.0;
        let mut b = policy(1.0, 12, 40, 0.5);
        b.account_value = 200.0; // weighted 100
        let alloc = allocate_by_account_value(1_000.0, &[a, b]);
        assert!((alloc[0] - 750.0).abs() < 1e-9 && (alloc[1] - 250.0).abs() < 1e-9);
        assert!((alloc.iter().sum::<f64>() - 1_000.0).abs() < 1e-9);
        let mut z = a;
        z.account_value = 0.0;
        assert_eq!(allocate_by_account_value(90.0, &[z, z, z]), vec![30.0; 3]);
        assert!(allocate_by_account_value(1.0, &[]).is_empty());
    }

    /// The config's basis and timing reach the scenario reserve: VM-21 floors
    /// at CSV where VM-20 does not.
    #[test]
    fn reserve_from_ncf_honours_the_basis() {
        let s = 2u32;
        let months = 24u32;
        let paths = AggregateReservePaths::flat(
            &vec![0.003f32; (s * months) as usize],
            s,
            months,
            0.04,
            0.04,
        );
        let mut agg = AggregateCashFlows::new(months as usize, s as usize);
        for m in 0..months as usize {
            agg.add(m, 0, 1_000.0); // over-funded scenario
            agg.add(m, 1, -15_000.0); // deficient scenario: −360k against 250k of assets
        }
        let vm20 = aggregate_reserve_from_ncf(&agg, &paths, &config(s, months));
        let mut c21 = config(s, months);
        c21.basis = RegulatoryBasis::Vm21;
        c21.cash_surrender_value = 240_000.0;
        let vm21 = aggregate_reserve_from_ncf(&agg, &paths, &c21);
        assert!(
            vm20.scenario_reserves[0] < 250_000.0,
            "over-funded reserves below A0 under VM-20"
        );
        assert_eq!(vm21.scenario_reserves[0], 240_000.0, "VM-21 floors at CSV");
        assert!(vm21.scenario_details[0].floored_at_csv);
        assert!(vm20.scenario_reserves[1] > 250_000.0);
        assert_eq!(vm20.biting_scenarios, vec![1]);
    }

    // ── PR-3 ──────────────────────────────────────────────────────────

    /// The NAER table compounds each year's monthly earned rates; a trailing
    /// partial year compounds what it has.
    #[test]
    fn naer_table_compounds_the_monthly_earned_path() {
        let s = 2u32;
        let months = 30u32;
        let earned: Vec<f32> = (0..s * months)
            .map(|i| 0.002 + 0.0001 * (i % s) as f32)
            .collect();
        let table = naer_discount_table(&earned, s, months);
        assert_eq!(table.len(), 3 * 2);
        assert!((table[0] - (1.002f64.powi(12) - 1.0)).abs() < 1e-6);
        assert!((table[1] - (1.0021f64.powi(12) - 1.0)).abs() < 1e-6);
        assert!((table[2 * 2] - (1.002f64.powi(6) - 1.0)).abs() < 1e-6);
    }

    /// REQ-302: the DR and SR discount paths differ by prescription. From
    /// the same scenario-major inputs, the SR paths carry the Treasury × 1.05
    /// table and the DR paths the NAER table; the seed refuses anything but
    /// the single prescribed scenario on the NAER table; and the DR run is
    /// the same projection as the SR run's first scenario — identical
    /// aggregate cash flows — differing only in the statistic's discount path.
    #[test]
    fn dr_seed_discounts_at_naer_while_sr_discounts_at_prescribed_path() {
        let s = 4u32;
        let months = 120u32;
        let mort = mortality();
        let lapse = lapse();
        let cr = credited(s, months);
        let earned: Vec<f32> = cr.iter().map(|r| r + 0.0005).collect();
        let sr_table: Vec<f64> = (0..AggregateReservePaths::num_years(months) * s as usize)
            .map(|i| 0.04 + 0.001 * i as f64)
            .collect();
        let sr = AggregateReservePaths::from_scenario_major(
            &cr,
            &earned,
            sr_table,
            DiscountPathSource::Vm20Treasury105,
            s,
            months,
        );
        let policies = block(48, months);
        let cfg = config(s, months);

        // The DR paths: scenario 0 alone, discounted at its NAER.
        let dr = sr.scenario(0).with_naer_discount();
        assert_eq!(dr.num_scenarios, 1);
        assert_eq!(dr.discount_source, DiscountPathSource::NetAssetEarnedRate);
        assert_eq!(dr.credited_rates, sr.credited_for(0));
        assert_eq!(
            dr.discount_rates_annual,
            naer_discount_table(&dr.earned_rates, 1, months)
        );
        assert_ne!(dr.discount_for(0), sr.discount_for(0));

        // Gates: scenario count, then the table's prescription.
        let err = deterministic_reserve_seed(&policies, &sr, &mort, &lapse, &cfg).unwrap_err();
        assert!(err.contains("single prescribed scenario"), "{err}");
        let err = deterministic_reserve_seed(&policies, &sr.scenario(0), &mort, &lapse, &cfg)
            .unwrap_err();
        assert!(err.contains("net asset earned rate"), "{err}");
        let seed = deterministic_reserve_seed(&policies, &dr, &mort, &lapse, &cfg).unwrap();
        assert_eq!(
            seed.basis,
            crate::gpvad::StartingAssetBasis::DeterministicReserve
        );
        assert!(seed.amount.is_finite());

        // Same projection code: the SR run's scenario-0 column is the DR
        // run's only column, bit for bit.
        let sr_run = run_aggregate_reserve_cpu(&policies, &sr, &mort, &lapse, &cfg).unwrap();
        let dr_cfg = GpuInnerLoopConfig {
            num_scenarios: 1,
            starting_assets: seed,
            ..cfg.clone()
        };
        let dr_run = run_aggregate_reserve_cpu(&policies, &dr, &mort, &lapse, &dr_cfg).unwrap();
        let mut sr_col = Vec::new();
        sr_run.aggregate_ncf.scenario_series(0, &mut sr_col);
        assert_eq!(sr_col, dr_run.aggregate_ncf.to_vec());
        // The seed is the DR of that column at the NAER, and seeding with it
        // defeases at the horizon: the reserve at the NAER path is at least
        // the seed (the terminal deficiency is zero; interim points can only
        // add).
        let dr_pv = deterministic_reserve_pv(&sr_col, &dr.earned_for(0), cfg.timing);
        assert!((dr_pv - seed.amount).abs() < 1e-9);
        assert!(dr_run.stochastic_reserve >= seed.amount - 1e-6);

        // Provenance records which path each run used.
        assert_eq!(
            sr_run.provenance.discount_path_source,
            "vm20_treasury_x1.05"
        );
        assert_eq!(sr_run.provenance.starting_asset_basis, "explicit");
        assert_eq!(
            dr_run.provenance.discount_path_source,
            "net_asset_earned_rate"
        );
        assert_eq!(
            dr_run.provenance.starting_asset_basis,
            "deterministic_reserve"
        );
        assert_eq!(dr_run.provenance.starting_assets, seed.amount);
        assert_eq!(dr_run.provenance.num_scenarios, 1);
    }

    /// REQ-303: starting assets allocate like the reserve — same basis, same
    /// shares, each summing to its total.
    #[test]
    fn starting_assets_allocate_on_the_reserve_basis_and_sum_back() {
        let months = 120u32;
        let s = 8u32;
        let mort = mortality();
        let lapse = lapse();
        let paths = AggregateReservePaths::flat(&credited(s, months), s, months, 0.045, 0.04);
        let mut policies = block(40, months);
        policies[3].account_value = 0.0; // one policy with no AV
        let cfg = GpuInnerLoopConfig {
            starting_assets: StartingAssets::npr(1_234_567.89),
            ..config(s, months)
        };
        let r = run_aggregate_reserve_cpu(&policies, &paths, &mort, &lapse, &cfg).unwrap();
        assert_eq!(r.allocated_starting_assets.len(), policies.len());
        let sum_sa: f64 = r.allocated_starting_assets.iter().sum();
        assert!((sum_sa - 1_234_567.89).abs() < 1e-6, "{sum_sa}");
        let sum_r: f64 = r.allocated_policy_reserves.iter().sum();
        assert!((sum_r - r.stochastic_reserve).abs() < 1e-6 * r.stochastic_reserve.abs().max(1.0));
        assert_eq!(r.allocated_starting_assets[3], 0.0);
        for (sa, res) in r
            .allocated_starting_assets
            .iter()
            .zip(&r.allocated_policy_reserves)
        {
            let share_sa = sa / 1_234_567.89;
            let share_r = res / r.stochastic_reserve;
            assert!(
                (share_sa - share_r).abs() < 1e-12,
                "{share_sa} vs {share_r}"
            );
        }
        assert_eq!(r.provenance.starting_asset_basis, "npr");
        assert_eq!(r.provenance.allocation_basis, "account_value");
        assert_eq!(r.provenance.discount_path_source, "flat");
        assert_eq!(r.provenance.cash_flow_timing, "beginning_of_month");
        assert_eq!(r.provenance.num_tiles, 1);
        assert_eq!(
            r.provenance.accumulation_mode,
            AccumulationMode::ExactCpuF64
        );
        assert_eq!(r.provenance.post_cte_adjustment, 0.0);

        // The reserved allocation basis fails at the gate, before projecting.
        let bad = GpuInnerLoopConfig {
            allocation_basis: crate::gpvad::AllocationBasis::TailContribution,
            ..cfg
        };
        let err = run_aggregate_reserve_cpu(&policies, &paths, &mort, &lapse, &bad).unwrap_err();
        assert!(err.contains("reserved"), "{err}");
    }

    /// Single-scenario-chunk sequential reference for `aggregate_ncf_cpu`,
    /// preserving the pre-tiling 256-policy-chunk accumulation order.
    fn aggregate_ncf_cpu_sequential_reference(
        policies: &[GpuPolicyInput],
        paths: &AggregateReservePaths,
        mortality_table: &[f32],
        lapse_table: &[f32],
        config: &GpuInnerLoopConfig,
    ) -> (AggregateCashFlows, usize) {
        let params = PairProjectionParams {
            mortality_table,
            aux: config.aux.as_refs().with_lapse(lapse_table),
            corridor_factor: config.corridor_factor,
            coi_discount_rate_monthly: config.coi_discount_rate_monthly,
            expense_rate_monthly: config.expense_rate_monthly,
        };
        let s = paths.num_scenarios as usize;
        let m_max = paths.max_months as usize;
        const CHUNK: usize = 256;
        let credited_scen_major = transpose_to_scenario_major(&paths.credited_rates, s, m_max);
        let chunk_matrices: Vec<Vec<f64>> = policies
            .chunks(CHUNK)
            .map(|chunk| {
                let mut matrix = vec![0.0f64; m_max * s];
                for policy in chunk {
                    for scen in 0..s {
                        let credited = &credited_scen_major[scen * m_max..(scen + 1) * m_max];
                        let pair = project_pair_ncf_f64(policy, credited, &params);
                        for (m, v) in pair.ncf.iter().enumerate() {
                            matrix[m * s + scen] += v;
                        }
                    }
                }
                matrix
            })
            .collect();
        let mut agg = AggregateCashFlows::new(m_max, s);
        for matrix in &chunk_matrices {
            agg.accumulate_chunk(matrix);
        }
        (agg, chunk_matrices.len())
    }

    #[test]
    fn small_and_boundary_blocks_are_bit_identical_to_sequential_reference() {
        let months = 120u32;
        let mort = mortality();
        let lapse = lapse();

        for &n_pol in &[10usize, 100, 256, 300] {
            let mut policies = block(n_pol, months);
            // Exercise early terminations, loans, NLG, and varying weights.
            for (i, p) in policies.iter_mut().enumerate() {
                if i % 3 == 0 {
                    p.remaining_months = 36;
                }
                if i % 5 == 0 {
                    p.weight = 0.75;
                    p.has_nlg = 1;
                    p.shadow_av = p.account_value * 1.1;
                    p.shadow_rate_monthly = 0.0025;
                }
                if i % 7 == 0 {
                    p.loan_balance = p.account_value * 0.2;
                    p.loan_rate_monthly = 0.004;
                }
            }

            let mut scenario0_cols: Vec<Vec<f64>> = Vec::new();
            for &n_scen in &[1u32, 16, 200] {
                let paths = AggregateReservePaths::flat(
                    &credited(n_scen, months),
                    n_scen,
                    months,
                    0.045,
                    0.04,
                );
                let cfg = config(n_scen, months);

                let (ref_agg, ref_chunks) =
                    aggregate_ncf_cpu_sequential_reference(&policies, &paths, &mort, &lapse, &cfg);
                let (par_a, par_chunks_a) =
                    aggregate_ncf_cpu(&policies, &paths, &mort, &lapse, &cfg);
                let (par_b, par_chunks_b) =
                    aggregate_ncf_cpu(&policies, &paths, &mort, &lapse, &cfg);

                assert_eq!(par_chunks_a, ref_chunks, "n_pol={n_pol} n_scen={n_scen}");
                assert_eq!(par_chunks_b, ref_chunks, "n_pol={n_pol} n_scen={n_scen}");

                let ref_vec = ref_agg.to_vec();
                let par_a_vec = par_a.to_vec();
                let par_b_vec = par_b.to_vec();
                assert_eq!(ref_vec.len(), par_a_vec.len());
                for (idx, ((&r, &a), &b)) in
                    ref_vec.iter().zip(&par_a_vec).zip(&par_b_vec).enumerate()
                {
                    assert_eq!(
                        a.to_bits(),
                        r.to_bits(),
                        "bit mismatch vs sequential reference at cell {idx} (n_pol={n_pol}, n_scen={n_scen}): {a} vs {r}"
                    );
                    assert_eq!(
                        b.to_bits(),
                        r.to_bits(),
                        "bit mismatch across runs at cell {idx} (n_pol={n_pol}, n_scen={n_scen}): {b} vs {r}"
                    );
                }

                // Also verify full reserve run & scenario-0 consistency with s == 1.
                let res_a = run_aggregate_reserve_cpu(&policies, &paths, &mort, &lapse, &cfg)
                    .expect("reserve run a");
                let res_b = run_aggregate_reserve_cpu(&policies, &paths, &mort, &lapse, &cfg)
                    .expect("reserve run b");
                assert_eq!(
                    res_a.stochastic_reserve.to_bits(),
                    res_b.stochastic_reserve.to_bits()
                );

                let mut col0 = Vec::new();
                par_a.scenario_series(0, &mut col0);
                scenario0_cols.push(col0);
            }

            // Scenario 0 of s=1, s=16, s=200 must agree bit-for-bit (REQ-302).
            for (idx, col) in scenario0_cols.iter().enumerate().skip(1) {
                assert_eq!(
                    col.len(),
                    scenario0_cols[0].len(),
                    "scenario 0 length mismatch for n_pol={n_pol} idx={idx}"
                );
                for (m, (&a, &b)) in scenario0_cols[0].iter().zip(col).enumerate() {
                    assert_eq!(
                        a.to_bits(),
                        b.to_bits(),
                        "scenario 0 bit mismatch vs s=1 at month {m} (n_pol={n_pol}, idx={idx})"
                    );
                }
            }
        }

        // Empty / degenerate shapes match sequential reference too.
        let paths = AggregateReservePaths::flat(&credited(4, months), 4, months, 0.045, 0.04);
        let cfg = config(4, months);
        let (empty_agg, empty_chunks) =
            aggregate_ncf_cpu::<GpuPolicyInput>(&[], &paths, &mort, &lapse, &cfg);
        assert_eq!(empty_chunks, 0);
        assert_eq!(empty_agg.to_vec().len(), months as usize * 4);
    }

    #[test]
    fn d5_tile_planner_uses_single_tile_for_stochastic_and_folds_f32_readback() {
        // 10,000 policies × 1,000 scenarios × 600 months -> 1 tile (2.4 MB vs 38.4–76.8 MB), 1 chunk.
        let (tiles, plan) =
            choose_num_tiles_and_plan(10_000, 1_000, 600, 65_535, 128 * 1024 * 1024, 0)
                .expect("stochastic tile plan");
        assert_eq!(tiles, 1);
        assert_eq!(plan.chunks, vec![0..10_000]);
        assert_eq!(accumulator_bytes(600, 1_000, tiles), 2_400_000);

        // Small scenario count (S=1 deterministic) fans out tiles for GPU occupancy.
        let (det_tiles, det_plan) =
            choose_num_tiles_and_plan(10_000, 1, 600, 65_535, 128 * 1024 * 1024, 0)
                .expect("deterministic tile plan");
        assert_eq!(det_tiles, 32);
        assert_eq!(det_plan.chunks, vec![0..10_000]);

        // Explicit tile count respected (clamped to num_p_groups).
        let (explicit, _) =
            choose_num_tiles_and_plan(1_024, 200, 600, 65_535, 128 * 1024 * 1024, 8)
                .expect("explicit tile plan");
        assert_eq!(explicit, 4); // 1024 / 256 = 4 p_groups

        // Storage binding limit exceeded fails cleanly.
        assert!(choose_num_tiles_and_plan(1_000, 1_000, 600, 65_535, 1_000_000, 0).is_err());

        // f32 readback folding across 2 tiles × 3 scenarios × 2 months.
        let mut agg = AggregateCashFlows::new(2, 3);
        let vals: Vec<f32> = vec![
            // month 0: tile 0 [1, 2, 3], tile 1 [10, 20, 30]
            1.0, 2.0, 3.0, 10.0, 20.0, 30.0,
            // month 1: tile 0 [-5, 0, 7.5], tile 1 [2.5, 4, -1.5]
            -5.0, 0.0, 7.5, 2.5, 4.0, -1.5,
        ];
        accumulate_device_readback_f32(&mut agg, &vals, 2, 3).expect("finite readback");
        assert_eq!(agg.get(0, 0), 11.0);
        assert_eq!(agg.get(0, 1), 22.0);
        assert_eq!(agg.get(0, 2), 33.0);
        assert_eq!(agg.get(1, 0), -2.5);
        assert_eq!(agg.get(1, 1), 4.0);
        assert_eq!(agg.get(1, 2), 6.0);
    }

    /// E1: Verify the Higham tree-reduction error bound `|err| <= gamma_8 * sum(|x_i|)`
    /// for strongly cancelling cells (large opposing inflows and outflows netting
    /// near zero, condition number `kappa ~ 1e4`) across permutations and tile counts.
    #[test]
    fn cancelling_cells_respect_higham_condition_number_bound() {
        let n_policies = 512usize;
        // Build 512 signed f32 contributions: 256 inflows around +$10,000 and
        // 256 outflows around -$10,000 with a small ~$500 net residual (kappa ~ 10,000).
        let base_terms: Vec<f32> = (0..n_policies)
            .map(|i| {
                let mag = 10_000.0_f32 + ((i % 17) as f32) * 37.125;
                if i % 2 == 0 { mag + 1.95 } else { -mag }
            })
            .collect();
        let exact_sum: f64 = base_terms.iter().map(|&x| f64::from(x)).sum();
        let abs_sum: f64 = base_terms.iter().map(|&x| f64::from(x).abs()).sum();
        let kappa = abs_sum / exact_sum.abs();
        assert!(
            kappa > 5_000.0,
            "fixture must exercise severe cancellation (got kappa={kappa:.1})"
        );

        let u32_roundoff = 2.0_f64.powi(-24);
        let gamma_8 = (8.0 * u32_roundoff) / (1.0 - 8.0 * u32_roundoff);
        // Simulate 256-lane workgroup tree reduction + Neumaier tile folding for
        // several policy permutations and tile counts (1, 2, 4).
        let simulate_tree_tiles = |terms: &[f32], num_tiles: usize| -> f64 {
            let mut tile_sum = vec![0.0_f32; num_tiles];
            let mut tile_comp = vec![0.0_f32; num_tiles];
            for (wg_idx, chunk) in terms.chunks(256).enumerate() {
                let mut lane = [0.0_f32; 256];
                for (j, &v) in chunk.iter().enumerate() {
                    lane[j] = v;
                }
                let mut stride = 128usize;
                while stride >= 1 {
                    for j in 0..stride {
                        lane[j] += lane[j + stride];
                    }
                    stride /= 2;
                }
                let wg_sum = lane[0];
                let tile = wg_idx % num_tiles;
                let prev = tile_sum[tile];
                let t = prev + wg_sum;
                let c = if prev.abs() >= wg_sum.abs() {
                    (prev - t) + wg_sum
                } else {
                    (wg_sum - t) + prev
                };
                tile_sum[tile] = t;
                tile_comp[tile] += c;
            }
            tile_sum
                .iter()
                .zip(tile_comp.iter())
                .map(|(&s, &c)| f64::from(s + c))
                .sum()
        };

        let mut reversed = base_terms.clone();
        reversed.reverse();
        let mut grouped = base_terms.clone();
        grouped.sort_by(|a, b| a.total_cmp(b)); // worst-case sign clustering: all negatives then all positives

        for (label, order) in [
            ("interleaved", &base_terms),
            ("reversed", &reversed),
            ("sign_clustered", &grouped),
        ] {
            for tiles in [1usize, 2, 4] {
                let approx = simulate_tree_tiles(order, tiles);
                let abs_err = (approx - exact_sum).abs();
                // Account for 1 extra f32 Neumaier/tile rounding step (gamma_9).
                let bound = (gamma_8 + u32_roundoff) * abs_sum;
                assert!(
                    abs_err <= bound,
                    "{label} tiles={tiles}: abs_err={abs_err:.4e} exceeded Higham bound {bound:.4e} \
                     (kappa={kappa:.1}, exact={exact_sum:.4}, approx={approx:.4})"
                );
            }
        }
    }

    /// Verify that every WGSL `for` loop touching a `var<workgroup>` shared array
    /// places a `workgroupBarrier();` after the final shared-memory access before
    /// the loop wraps to the next iteration (#478 / H2).
    fn check_wgsl_loop_trailing_barriers(shader_name: &str, wgsl: &str) -> Result<usize, String> {
        let mut shared_vars: Vec<String> = Vec::new();
        for line in wgsl.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("var<workgroup>")
                && let Some(name) = rest.split(':').next().map(str::trim)
                && !name.is_empty()
            {
                shared_vars.push(name.to_string());
            }
        }
        if shared_vars.is_empty() {
            return Ok(0);
        }

        let lines: Vec<&str> = wgsl.lines().collect();
        let mut checked_loops = 0usize;
        for (start_idx, line) in lines.iter().enumerate() {
            let trimmed = line.trim();
            let is_loop = trimmed.ends_with('{')
                && (trimmed.starts_with("for (")
                    || trimmed.starts_with("for(")
                    || trimmed.starts_with("while (")
                    || trimmed.starts_with("while(")
                    || trimmed == "loop {");
            if !is_loop {
                continue;
            }
            // Match balanced braces for this loop body.
            let mut depth = 0i32;
            let mut end_idx = None;
            for (i, l) in lines.iter().enumerate().skip(start_idx) {
                for ch in l.chars() {
                    match ch {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        _ => {}
                    }
                }
                if depth == 0 {
                    end_idx = Some(i);
                    break;
                }
            }
            let Some(end_idx) = end_idx else {
                return Err(format!("{shader_name}:{}: unclosed loop", start_idx + 1));
            };
            let body = &lines[start_idx + 1..end_idx];
            for sv in &shared_vars {
                let needle = format!("{sv}[");
                let last_access = body.iter().rposition(|l| l.contains(&needle));
                let Some(last_access) = last_access else {
                    continue;
                };
                checked_loops += 1;
                // Every shared-memory halving stage must be immediately followed by a barrier.
                for (offset, b_line) in body.iter().enumerate() {
                    if b_line.contains(&needle) && b_line.trim().starts_with("if (li < ") {
                        let next_is_barrier = body
                            .get(offset + 1)
                            .is_some_and(|n| n.trim() == "workgroupBarrier();");
                        if !next_is_barrier {
                            return Err(format!(
                                "{shader_name}:{}: reduction stage on `{sv}` is not immediately followed by `workgroupBarrier();`",
                                start_idx + 2 + offset
                            ));
                        }
                    }
                }
                let last_barrier = body.iter().rposition(|l| l.trim() == "workgroupBarrier();");
                match last_barrier {
                    Some(b_idx) if b_idx > last_access => {}
                    _ => {
                        return Err(format!(
                            "{shader_name}: loop at line {} accesses `{sv}` up to line {} \
                             without a trailing `workgroupBarrier();` before loop end at line {}",
                            start_idx + 1,
                            start_idx + 2 + last_access,
                            end_idx + 1
                        ));
                    }
                }
            }
        }
        Ok(checked_loops)
    }

    #[test]
    fn all_wgsl_workgroup_reduction_loops_have_trailing_barrier() {
        let all = super::super::registry::KernelRegistry::all();
        assert!(
            all.len() >= 6,
            "expected all registered GPU kernels (including VariableAnnuityGreeks and UlStandardGreeks)"
        );
        for desc in all {
            let count = check_wgsl_loop_trailing_barriers(desc.name, desc.wgsl_source)
                .unwrap_or_else(|e| panic!("WGSL barrier invariant violated: {e}"));
            assert!(
                count >= 1,
                "{} must have at least one shared-memory reduction loop checked",
                desc.name
            );
        }

        // Negative self-check: removing the trailing barrier from a loop must fail.
        let racy_wgsl = r#"
var<workgroup> shared_pv: array<f32, 256>;
fn main() {
    for (var t: u32 = 0u; t < 12u; t = t + 1u) {
        shared_pv[li] = 1.0;
        workgroupBarrier();
        if (li == 0u) {
            out[t] = shared_pv[0u] + shared_pv[1u];
        }
    }
}
"#;
        let err = check_wgsl_loop_trailing_barriers("racy.wgsl", racy_wgsl)
            .expect_err("loop missing trailing workgroupBarrier() must be rejected");
        assert!(err.contains("without a trailing `workgroupBarrier();`"));
    }

    #[test]
    fn choose_num_tiles_and_plan_for_stride_respects_rila_and_iul_policy_sizes() {
        let ul_stride = std::mem::size_of::<GpuPolicyInput>() as u64;
        let rila_stride = std::mem::size_of::<crate::gpu::RilaGpuPolicy>() as u64;
        let iul_stride = std::mem::size_of::<crate::gpu::IulGpuPolicy>() as u64;
        assert!(
            rila_stride > ul_stride,
            "regression fixture expects RilaGpuPolicy ({rila_stride} B) > GpuPolicyInput ({ul_stride} B)"
        );

        // 1) Under a binding limit equal to 10 × UL stride (1440 B), UL & IUL
        //    fit in 1 chunk while RILA (160 B) MUST split into 2 chunks ([0..9, 9..10]).
        let ul_boundary = 10 * ul_stride;
        let (_, ul_plan) =
            choose_num_tiles_and_plan_for_stride(10, ul_stride, 4, 12, 65_535, ul_boundary, 0)
                .expect("UL plan");
        assert_eq!(ul_plan.chunks, vec![0..10]);
        let (_, rila_plan) =
            choose_num_tiles_and_plan_for_stride(10, rila_stride, 4, 12, 65_535, ul_boundary, 0)
                .expect("RILA plan");
        assert!(
            rila_plan.chunks.len() >= 2,
            "RILA (stride={rila_stride} B) must chunk 10 policies under {ul_boundary} B, got {:?}",
            rila_plan.chunks
        );

        // 2) Under a smaller limit (5 × IUL stride = 720 B), BOTH RILA and IUL
        //    chunk cleanly without any chunk exceeding the binding limit.
        let small_limit = 5 * iul_stride;
        for (name, stride) in [("Rila", rila_stride), ("Iul", iul_stride)] {
            let (_, plan) =
                choose_num_tiles_and_plan_for_stride(10, stride, 4, 12, 65_535, small_limit, 0)
                    .unwrap_or_else(|e| panic!("{name} plan failed: {e}"));
            assert!(
                plan.chunks.len() >= 2,
                "{name} (stride={stride} B) must chunk 10 policies under {small_limit} B, got {:?}",
                plan.chunks
            );
            let mut covered = 0usize;
            for c in &plan.chunks {
                assert_eq!(c.start, covered);
                assert!(
                    (c.len() as u64) * stride <= small_limit,
                    "{name} chunk {:?} ({} B) exceeds binding limit ({small_limit} B)",
                    c,
                    (c.len() as u64) * stride
                );
                covered = c.end;
            }
            assert_eq!(covered, 10);
        }

        // Stride larger than binding limit must fail loudly rather than returning a 1-policy overflow chunk.
        assert!(
            choose_num_tiles_and_plan_for_stride(1, rila_stride, 4, 12, 65_535, rila_stride - 1, 0)
                .is_err()
        );
        assert!(choose_num_tiles_and_plan_for_stride(1, 0, 4, 12, 65_535, 1024, 0).is_err());
    }
}
