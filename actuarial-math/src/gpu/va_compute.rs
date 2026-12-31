//! `wgpu` compute pipeline for the monthly nested-stochastic Variable Annuity
//! kernel (`spec/va-nested-stochastic`, `KernelId::VariableAnnuity`).
//!
//! Uses the shared process-wide [`super::compute::GpuContext`] (`Device` /
//! `Queue`), compiling `va_backbone` and `va_inner_sp` once on first use:
//! - Policies are sorted descending by `horizon_months` to minimize warp
//!   divergence across each 256-thread workgroup.
//! - Policies are chunked so the snapshot buffer (`num_sp * chunk * 80` B)
//!   stays strictly below `max_storage_buffer_binding_size`.
//! - Switch points are batched along `workgroup_id.z` so all 361 monthly
//!   switch points execute in a handful of GPU dispatches with zero atomics
//!   and `f64` host reduction into `pv[sp][n]`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use bytemuck::Zeroable;

use super::VaPolicyGroup;
use super::compute::{GpuErrorScopes, check_storage_binding_size, gpu_context_ref};
use super::va_greeks::{
    RateRhoMode, VA_LANE_NONE, VA_LANE_VEGA, VaGreeksPolicyGroup, VaGreeksPolicyMeta,
    VaGreeksResult, VaGreeksRunConfig, VaGreeksUniformParams, VaSensitivity, VegaVolTarget,
    assemble_va_switch_point_from_chunks, compute_group_delta_and_class_bases,
    compute_va_vega_return_tangents, run_va_nested_greeks_cpu_f64,
};
use super::va_nested::{
    VA_WORKGROUP_SIZE, VaGpuPolicy, VaNestedConfig, VaNestedResult, VaPathState, VaPathStateF64,
    VaPolicyF64, VaUniformParams, VaValuationMetric, run_va_nested_cpu_f64,
    summarize_switch_point_pvs, va_scenario_content_hash,
};
use super::wgpu_helpers::{
    PendingStagingRead, create_bind_group, create_compute_pipeline, create_staging_read_buffer,
    create_storage_init, create_storage_rw, create_uniform_buffer, dispatch_compute, storage_entry,
    uniform_entry,
};
use crate::ad::Dual;

/// Persistent GPU-resident risk-neutral scenario buffer (`rn_returns` in VRAM
/// plus pre-converted `f32` cumulative discount factors).
///
/// Created once per `(alm_month, seed, outer_factors)` via
/// [`upload_va_scenario_buffer_gpu`] and reused across all VA blocks and outer
/// scenarios without repeating `f64 → f32` packing or PCIe uploads.
///
/// Carries a 64-bit content fingerprint (`content_hash`) plus slice lengths so
/// public callers of [`run_va_nested_gpu_grouped`] can never silently reuse a
/// stale same-dimension buffer against different scenario data, while immutable
/// caches (e.g. `CachedVaScenarioBatch`) can validate reuse in O(1) via
/// [`Self::matches_digest`] without re-hashing ~20 MB on every dispatch (#478).
pub struct GpuVaScenarioBuffer {
    pub(super) rn_buf: wgpu::Buffer,
    pub(super) rn_disc_f32: Vec<f32>,
    pub(super) num_scenarios: usize,
    pub(super) max_inner_months: u32,
    pub(super) rn_returns_len: usize,
    pub(super) rn_disc_len: usize,
    pub(super) content_hash: u64,
}

impl GpuVaScenarioBuffer {
    /// Cached 64-bit content fingerprint computed over `(rn_returns, rn_disc)`.
    pub fn content_hash(&self) -> u64 {
        self.content_hash
    }

    /// O(1) validation against a precomputed scenario digest and slice lengths.
    pub fn matches_digest(
        &self,
        content_hash: u64,
        rn_returns_len: usize,
        rn_disc_len: usize,
        num_scenarios: usize,
        max_inner_months: u32,
    ) -> bool {
        self.content_hash == content_hash
            && self.rn_returns_len == rn_returns_len
            && self.rn_disc_len == rn_disc_len
            && self.num_scenarios == num_scenarios
            && self.max_inner_months == max_inner_months
    }

    /// Returns `true` iff this GPU buffer matches the given dimensions AND
    /// scenario return/discount content digest.
    pub fn matches_inputs(
        &self,
        rn_returns: &[[f64; 8]],
        rn_disc: &[f64],
        num_scenarios: usize,
        max_inner_months: u32,
    ) -> bool {
        if self.num_scenarios != num_scenarios
            || self.max_inner_months != max_inner_months
            || self.rn_returns_len != rn_returns.len()
            || self.rn_disc_len != rn_disc.len()
        {
            return false;
        }
        self.content_hash == va_scenario_content_hash(rn_returns, rn_disc)
    }
}

fn pack_va_returns_f32(src: &[[f64; 8]]) -> Vec<[f32; 4]> {
    if src.is_empty() {
        return vec![[0.0_f32; 4]; 2];
    }
    let mut out = Vec::with_capacity(src.len() * 2);
    for row in src {
        out.push([row[0] as f32, row[1] as f32, row[2] as f32, row[3] as f32]);
        out.push([row[4] as f32, row[5] as f32, row[6] as f32, 0.0]);
    }
    out
}

/// Upload inner risk-neutral return vectors and pre-cast cumulative discount
/// factors onto the shared [`super::compute::GpuContext`] once for reuse across
/// multiple VA block dispatches. Returns `None` when no GPU adapter is present,
/// the device is lost, or `rn_returns` exceeds `max_storage_buffer_binding_size`.
pub fn upload_va_scenario_buffer_gpu(
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    num_scenarios: usize,
    max_inner_months: u32,
) -> Option<Arc<GpuVaScenarioBuffer>> {
    upload_va_scenario_buffer_gpu_with_digest(
        rn_returns,
        rn_disc,
        num_scenarios,
        max_inner_months,
        None,
    )
}

/// Variant of [`upload_va_scenario_buffer_gpu`] accepting a precomputed
/// [`va_scenario_content_hash`] digest so immutable callers avoid hashing twice.
pub fn upload_va_scenario_buffer_gpu_with_digest(
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    num_scenarios: usize,
    max_inner_months: u32,
    precomputed_digest: Option<u64>,
) -> Option<Arc<GpuVaScenarioBuffer>> {
    let ctx = gpu_context_ref()?;
    if ctx.check_device_ready().is_err() {
        return None;
    }
    let rn_vec4 = pack_va_returns_f32(rn_returns);
    let rn_bytes = std::mem::size_of_val(rn_vec4.as_slice()) as u64;
    if check_storage_binding_size(
        "VA rn_returns (cached)",
        rn_bytes,
        ctx.max_storage_buffer_binding_size,
    )
    .is_err()
    {
        return None;
    }
    let err_scopes = GpuErrorScopes::push(&ctx.device);
    let rn_buf = create_storage_init(&ctx.device, "VA rn_returns (cached)", &rn_vec4);
    if err_scopes.finish("VA scenario buffer upload").is_err() {
        return None;
    }
    let rn_disc_f32: Vec<f32> = rn_disc.iter().map(|&v| v as f32).collect();
    let content_hash =
        precomputed_digest.unwrap_or_else(|| va_scenario_content_hash(rn_returns, rn_disc));
    Some(Arc::new(GpuVaScenarioBuffer {
        rn_buf,
        rn_disc_f32,
        num_scenarios,
        max_inner_months,
        rn_returns_len: rn_returns.len(),
        rn_disc_len: rn_disc.len(),
        content_hash,
    }))
}

/// Build the VA bind-group layout (7 storage buffers + 1 uniform buffer = 8 bindings).
pub(super) fn create_va_bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("VA Nested Stochastic Layout"),
        entries: &[
            storage_entry(0, true),  // policies
            storage_entry(1, true),  // openings
            storage_entry(2, false), // snaps
            storage_entry(3, true),  // returns_buf (rw for backbone, rn for inner_sp)
            storage_entry(4, true),  // tables_buf ([mortality | lapse | rn_disc])
            storage_entry(5, true),  // sp_map ([month_to_slot | switch_points])
            storage_entry(6, false), // rpart
            uniform_entry(7),        // params
        ],
    })
}

/// Compile `va_inner_sp` eagerly on `device` and return the shared pipeline
/// layout and shader module so `va_backbone` can be compiled lazily only when
/// standalone multi-switch-point runs (`!skip_backbone`) require it.
///
/// Production ALM always steps outer real-world paths in `AlmOrchestrator` and
/// invokes `run_va_nested_grouped` with `outer_months == 0 && switch_points == [0]`
/// (`skip_backbone == true`), so `va_backbone` is never compiled in production.
pub(super) fn create_va_inner_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    wgsl_source: &str,
) -> (
    wgpu::PipelineLayout,
    wgpu::ShaderModule,
    wgpu::ComputePipeline,
) {
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("VA Nested Pipeline Layout"),
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    });
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("variable_annuity"),
        source: wgpu::ShaderSource::Wgsl(wgsl_source.into()),
    });
    let inner_sp = create_compute_pipeline(
        device,
        "va_inner_sp",
        &pipeline_layout,
        &shader,
        "va_inner_sp",
    );
    (pipeline_layout, shader, inner_sp)
}

/// Lazily compile the standalone `va_backbone` compute pipeline.
pub(super) fn create_va_backbone_pipeline(
    device: &wgpu::Device,
    pipeline_layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
) -> wgpu::ComputePipeline {
    create_compute_pipeline(
        device,
        "va_backbone",
        pipeline_layout,
        shader,
        "va_backbone",
    )
}

/// Run monthly nested-stochastic VA valuation on the GPU (`KernelId::VariableAnnuity`),
/// falling back to [`run_va_nested_cpu_f64`] when no GPU adapter is present and
/// `allow_cpu_fallback` is `true`.
#[allow(clippy::too_many_arguments)]
pub fn run_va_nested_gpu(
    policies: &[VaPolicyF64],
    openings: &[VaPathStateF64],
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    config: &VaNestedConfig,
    allow_cpu_fallback: bool,
) -> Result<VaNestedResult, String> {
    let mut results = run_va_nested_gpu_grouped(
        &[VaPolicyGroup { policies, openings }],
        None,
        rw_returns,
        rn_returns,
        rn_disc,
        num_scenarios,
        mortality_table,
        lapse_table,
        config,
        allow_cpu_fallback,
    )?;
    Ok(results.pop().expect("1 group produces 1 VaNestedResult"))
}

/// Run monthly nested-stochastic VA valuation across multiple policy groups
/// (e.g. all active VA blocks at ALM month `m`) in a single fused GPU dispatch,
/// optionally reusing a pre-uploaded [`GpuVaScenarioBuffer`].
///
/// Each group is padded to a multiple of `VA_WORKGROUP_SIZE` (`256`) using
/// zero-horizon sentinel policies so workgroup `g` belongs exclusively to one
/// group and host `f64` reduction recovers each group's exact per-scenario PVs
/// without modifying `va_inner_loop.wgsl`. When `config.outer_months == 0` and
/// `config.switch_points == [0]`, the `va_backbone` pass and snapshot buffer
/// are skipped completely (binding `openings_buf` directly at `@binding(2)`).
#[allow(clippy::too_many_arguments)]
pub fn run_va_nested_gpu_grouped(
    groups: &[VaPolicyGroup<'_>],
    cached_gpu_buf: Option<&GpuVaScenarioBuffer>,
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    config: &VaNestedConfig,
    allow_cpu_fallback: bool,
) -> Result<Vec<VaNestedResult>, String> {
    run_va_nested_gpu_grouped_inner(
        groups,
        cached_gpu_buf,
        None,
        rw_returns,
        rn_returns,
        rn_disc,
        num_scenarios,
        mortality_table,
        lapse_table,
        config,
        allow_cpu_fallback,
        None,
    )
}

/// Variant of [`run_va_nested_gpu_grouped`] accepting a precomputed scenario
/// digest (`va_scenario_content_hash`) so callers backed by an immutable
/// scenario cache validate `cached_gpu_buf` in O(1) instead of re-hashing
/// `rn_returns` and `rn_disc` on every dispatch (#478).
#[allow(clippy::too_many_arguments)]
pub fn run_va_nested_gpu_grouped_with_digest(
    groups: &[VaPolicyGroup<'_>],
    cached_gpu_buf: Option<&GpuVaScenarioBuffer>,
    cached_digest: Option<u64>,
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    config: &VaNestedConfig,
    allow_cpu_fallback: bool,
) -> Result<Vec<VaNestedResult>, String> {
    run_va_nested_gpu_grouped_inner(
        groups,
        cached_gpu_buf,
        cached_digest,
        rw_returns,
        rn_returns,
        rn_disc,
        num_scenarios,
        mortality_table,
        lapse_table,
        config,
        allow_cpu_fallback,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_va_nested_gpu_grouped_inner(
    groups: &[VaPolicyGroup<'_>],
    cached_gpu_buf: Option<&GpuVaScenarioBuffer>,
    cached_digest: Option<u64>,
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    config: &VaNestedConfig,
    allow_cpu_fallback: bool,
    sp_batch_cap: Option<usize>,
) -> Result<Vec<VaNestedResult>, String> {
    if groups.is_empty() {
        return Ok(Vec::new());
    }
    for (gi, g) in groups.iter().enumerate() {
        if g.policies.len() != g.openings.len() {
            return Err(format!(
                "VA nested GPU group {gi}: policies.len() ({}) != openings.len() ({})",
                g.policies.len(),
                g.openings.len()
            ));
        }
    }
    let num_sp = config.switch_points.len();
    let total_input_policies: usize = groups.iter().map(|g| g.policies.len()).sum();
    if total_input_policies == 0 || num_scenarios == 0 || num_sp == 0 {
        return Ok(groups
            .iter()
            .map(|_| VaNestedResult {
                switch_points: config
                    .switch_points
                    .iter()
                    .map(|&sp| summarize_switch_point_pvs(sp, vec![0.0; num_scenarios]))
                    .collect(),
                used_gpu: false,
                elapsed_ms: 0.0,
            })
            .collect());
    }

    let Some(ctx) = gpu_context_ref() else {
        if allow_cpu_fallback {
            return Ok(groups
                .iter()
                .map(|g| {
                    run_va_nested_cpu_f64(
                        g.policies,
                        g.openings,
                        rw_returns,
                        rn_returns,
                        rn_disc,
                        num_scenarios,
                        mortality_table,
                        lapse_table,
                        config,
                    )
                })
                .collect());
        }
        return Err("VA nested GPU requested, but no GPU adapter is available".to_string());
    };

    ctx.check_device_ready()?;
    let t0 = Instant::now();
    let device = &ctx.device;
    let queue = &ctx.queue;
    let device_max_binding = ctx.max_storage_buffer_binding_size;
    let max_binding = device_max_binding.min(120 * 1024 * 1024);
    let max_wg = ctx.max_workgroups_per_dimension as usize;
    if num_scenarios > max_wg {
        return Err(format!(
            "VA nested GPU: num_scenarios ({num_scenarios}) exceeds max_workgroups_per_dimension ({max_wg})"
        ));
    }

    let wg_size = VA_WORKGROUP_SIZE as usize;
    let skip_backbone = config.outer_months == 0 && config.switch_points.as_slice() == [0];

    // 1. Reuse pre-uploaded `rn_buf` + `rn_disc_f32` ONLY when BOTH dimensions
    //    AND content digest match; when the caller provides a precomputed digest
    //    for an immutable scenario batch, validate in O(1) without re-hashing.
    let reusable = cached_gpu_buf.filter(|b| match cached_digest {
        Some(digest) => b.matches_digest(
            digest,
            rn_returns.len(),
            rn_disc.len(),
            num_scenarios,
            config.max_inner_months,
        ),
        None => b.matches_inputs(rn_returns, rn_disc, num_scenarios, config.max_inner_months),
    });

    let rn_vec4_opt = if reusable.is_some() {
        None
    } else {
        let v = pack_va_returns_f32(rn_returns);
        check_storage_binding_size(
            "VA rn_returns",
            std::mem::size_of_val(v.as_slice()) as u64,
            device_max_binding,
        )?;
        Some(v)
    };
    let rw_vec4_opt = if skip_backbone {
        None
    } else {
        let v = pack_va_returns_f32(rw_returns);
        check_storage_binding_size(
            "VA rw_returns",
            std::mem::size_of_val(v.as_slice()) as u64,
            device_max_binding,
        )?;
        Some(v)
    };

    // Pack [mortality | lapse | rn_disc] into one `tables_buf`.
    let disc_len = reusable.map_or(rn_disc.len(), |b| b.rn_disc_f32.len());
    let mut tables: Vec<f32> =
        Vec::with_capacity(mortality_table.len() + lapse_table.len() + disc_len + 4);
    if mortality_table.is_empty() {
        tables.push(0.0);
    } else {
        tables.extend(mortality_table.iter().map(|&v| v as f32));
    }
    let lapse_offset = tables.len() as u32;
    if lapse_table.is_empty() {
        tables.push(0.0);
    } else {
        tables.extend(lapse_table.iter().map(|&v| v as f32));
    }
    let disc_offset = tables.len() as u32;
    if let Some(b) = reusable {
        tables.extend_from_slice(&b.rn_disc_f32);
    } else {
        tables.extend(rn_disc.iter().map(|&v| v as f32));
    }
    check_storage_binding_size(
        "VA tables_buf",
        std::mem::size_of_val(tables.as_slice()) as u64,
        device_max_binding,
    )?;

    // Pack [month_to_slot[0..=outer_months] | switch_points[0..num_sp]] into `sp_map`.
    let sp_list_offset = config.outer_months + 1;
    let mut sp_map_host = vec![u32::MAX; sp_list_offset as usize + num_sp];
    for (slot, &sp) in config.switch_points.iter().enumerate() {
        if (sp as usize) < sp_list_offset as usize {
            sp_map_host[sp as usize] = slot as u32;
        }
        sp_map_host[sp_list_offset as usize + slot] = sp;
    }
    check_storage_binding_size(
        "VA sp_map",
        std::mem::size_of_val(sp_map_host.as_slice()) as u64,
        device_max_binding,
    )?;

    let err_scopes = GpuErrorScopes::push(device);

    let owned_rn_buf: Option<wgpu::Buffer> = rn_vec4_opt
        .as_ref()
        .map(|rn_vec4| create_storage_init(device, "VA rn_returns", rn_vec4));
    let rn_buf_ref: &wgpu::Buffer = reusable
        .map(|b| &b.rn_buf)
        .or(owned_rn_buf.as_ref())
        .expect("rn_buf present");

    let rw_buf: Option<wgpu::Buffer> = rw_vec4_opt
        .as_ref()
        .map(|rw_vec4| create_storage_init(device, "VA rw_returns", rw_vec4));
    let dummy_openings_buf: Option<wgpu::Buffer> = if skip_backbone {
        let dummy = [VaPathState::zeroed()];
        Some(create_storage_init(device, "VA dummy_openings", &dummy))
    } else {
        None
    };

    let tables_buf = create_storage_init(device, "VA tables_buf", &tables);
    let sp_map_buf = create_storage_init(device, "VA sp_map", &sp_map_host);

    // 2. Sort each group descending by horizon_months and align each group to a
    //    `VA_WORKGROUP_SIZE` (256) boundary so every workgroup belongs to
    //    exactly one group. Zero-horizon sentinel policies skip execution on
    //    the first branch (`if (sp < horizon)`).
    let single_group = groups.len() == 1;
    let mut gpu_policies: Vec<VaGpuPolicy> = Vec::with_capacity(
        total_input_policies
            + if single_group {
                0
            } else {
                groups.len() * wg_size
            },
    );
    let mut gpu_openings: Vec<VaPathState> = Vec::with_capacity(gpu_policies.capacity());
    // Maps each workgroup index in the global padded array to its owning group index.
    let mut wg_owner: Vec<usize> = Vec::new();
    let mut order: Vec<usize> = Vec::new();

    for (gi, g) in groups.iter().enumerate() {
        if g.policies.is_empty() {
            continue;
        }
        order.clear();
        order.extend(0..g.policies.len());
        order.sort_unstable_by(|&a, &b| {
            g.policies[b]
                .horizon_months()
                .cmp(&g.policies[a].horizon_months())
        });
        for &idx in &order {
            gpu_policies.push(g.policies[idx].to_gpu());
            gpu_openings.push(g.openings[idx].to_gpu());
        }
        let n_wg = g.policies.len().div_ceil(wg_size);
        for _ in 0..n_wg {
            wg_owner.push(gi);
        }
        if !single_group {
            let pad = n_wg * wg_size - g.policies.len();
            if pad > 0 {
                gpu_policies.resize(gpu_policies.len() + pad, VaGpuPolicy::zeroed());
                gpu_openings.resize(gpu_openings.len() + pad, VaPathState::zeroed());
            }
        }
    }

    // 3. Plan policy chunk size (multiple of `wg_size`) so buffers fit storage limits.
    let is_gpvad = config.metric == VaValuationMetric::Ag43Gpvad;
    let max_t = config.max_inner_months as usize;
    let rpart_cap = (32 * 1024 * 1024_u64).min(device_max_binding);
    let bytes_per_p_grp_sp = if is_gpvad {
        (num_scenarios as u64) * (max_t.max(1) as u64) * 4
    } else {
        (num_scenarios as u64) * 4
    };
    let max_p_groups_by_rpart = (rpart_cap / bytes_per_p_grp_sp.max(4)) as usize;
    if max_p_groups_by_rpart == 0 {
        return Err(format!(
            "VA nested GPU: single workgroup rpart footprint ({bytes_per_p_grp_sp} B) exceeds rpart limit ({rpart_cap} B)"
        ));
    }
    let max_chunk_by_rpart = max_p_groups_by_rpart.saturating_mul(wg_size);
    let bytes_per_policy_snaps = (num_sp as u64) * (std::mem::size_of::<VaPathState>() as u64);
    let max_chunk_by_snaps = (max_binding / bytes_per_policy_snaps.max(1)) as usize;
    let max_chunk_by_pol = (max_binding / (std::mem::size_of::<VaGpuPolicy>() as u64)) as usize;
    let max_chunk_by_wg = max_wg * wg_size;
    let mut chunk_cap = max_chunk_by_snaps
        .min(max_chunk_by_pol)
        .min(max_chunk_by_wg)
        .min(max_chunk_by_rpart)
        .min(gpu_policies.len());
    if chunk_cap >= wg_size {
        chunk_cap = (chunk_cap / wg_size) * wg_size;
    }
    if chunk_cap == 0 {
        return Err(format!(
            "VA nested GPU: single policy snapshot footprint ({bytes_per_policy_snaps} B) exceeds storage limit ({max_binding} B)"
        ));
    }

    let params_buffers: [wgpu::Buffer; 2] = std::array::from_fn(|slot| {
        create_uniform_buffer(
            device,
            if slot == 0 {
                "VA UniformParams [0]"
            } else {
                "VA UniformParams [1]"
            },
            std::mem::size_of::<VaUniformParams>() as u64,
        )
    });

    let group_buf_len = if is_gpvad {
        num_sp * num_scenarios * max_t
    } else {
        num_sp * num_scenarios
    };
    let mut group_aggs: Vec<Vec<f64>> = vec![vec![0.0_f64; group_buf_len]; groups.len()];

    let mut offset = 0_usize;
    while offset < gpu_policies.len() {
        let chunk_len = (gpu_policies.len() - offset).min(chunk_cap);
        let p_chunk = &gpu_policies[offset..offset + chunk_len];
        let o_chunk = &gpu_openings[offset..offset + chunk_len];
        let num_p_groups = (chunk_len as u32).div_ceil(VA_WORKGROUP_SIZE);
        let wg_offset = offset / wg_size;

        let policies_buf = create_storage_init(device, "VA policies_chunk", p_chunk);
        let openings_buf = create_storage_init(device, "VA openings_chunk", o_chunk);
        let snaps_buf: Option<wgpu::Buffer> = if skip_backbone {
            None
        } else {
            let snaps_bytes =
                (num_sp as u64) * (chunk_len as u64) * (std::mem::size_of::<VaPathState>() as u64);
            Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("VA snaps_chunk"),
                size: snaps_bytes.max(80),
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            }))
        };

        // Batch switch points along wg_id.z keeping rpart <= min(32 MiB, device_max_binding).
        let bytes_per_sp = (num_p_groups as u64) * bytes_per_p_grp_sp;
        check_storage_binding_size(
            "VA rpart (single switch point)",
            bytes_per_sp,
            device_max_binding,
        )?;
        let mut sp_batch = ((rpart_cap / bytes_per_sp.max(4)) as usize)
            .clamp(1, max_wg)
            .min(num_sp);
        if let Some(cap) = sp_batch_cap {
            sp_batch = sp_batch.min(cap.max(1));
        }
        let num_sp_batches = num_sp.div_ceil(sp_batch);
        // Double-buffer `rpart` + `staging` + `params` when multiple switch-point
        // batches are needed so GPU compute of batch `k` overlaps CPU map/fold
        // of batch `k - 1` (#478). Single-batch ALM runs keep 1 slot (0 extra VRAM).
        let num_slots = if num_sp_batches > 1 { 2 } else { 1 };
        let rpart_bytes = (sp_batch as u64) * bytes_per_sp;
        check_storage_binding_size("VA rpart", rpart_bytes.max(16), device_max_binding)?;
        let rpart_buffers: Vec<wgpu::Buffer> = (0..num_slots)
            .map(|slot| {
                create_storage_rw(
                    device,
                    if slot == 0 {
                        "VA rpart [0]"
                    } else {
                        "VA rpart [1]"
                    },
                    rpart_bytes.max(16),
                    true,
                )
            })
            .collect();
        let staging_buffers: Vec<wgpu::Buffer> = (0..num_slots)
            .map(|slot| {
                create_staging_read_buffer(
                    device,
                    if slot == 0 {
                        "VA rpart_staging [0]"
                    } else {
                        "VA rpart_staging [1]"
                    },
                    rpart_bytes.max(16),
                )
            })
            .collect();

        let make_bg = |openings_binding: &wgpu::Buffer,
                       snaps_binding: &wgpu::Buffer,
                       returns_buffer: &wgpu::Buffer,
                       slot: usize,
                       label: &str| {
            create_bind_group(
                device,
                label,
                &ctx.va_bind_group_layout,
                &[
                    &policies_buf,
                    openings_binding,
                    snaps_binding,
                    returns_buffer,
                    &tables_buf,
                    &sp_map_buf,
                    &rpart_buffers[slot],
                    &params_buffers[slot],
                ],
            )
        };

        let mut base_params = VaUniformParams {
            num_policies: chunk_len as u32,
            num_scenarios: num_scenarios as u32,
            outer_months: config.outer_months,
            max_inner_months: config.max_inner_months,
            mort_stride: config.mort_stride,
            lapse_stride: config.lapse_stride,
            lapse_offset,
            disc_offset,
            sp_slot_start: 0,
            sp_list_offset,
            num_p_groups,
            metric: config.metric as u32,
            _pad0: 0,
            _pad1: 0,
            _pad2: 0,
            _pad3: 0,
        };

        // 3a. Run `va_backbone` unless `skip_backbone` (`outer_months == 0 && switch_points == [0]`).
        let bg_inners: Vec<wgpu::BindGroup> = if skip_backbone {
            let dummy = dummy_openings_buf.as_ref().expect("dummy openings");
            (0..num_slots)
                .map(|slot| {
                    make_bg(
                        dummy,
                        &openings_buf,
                        rn_buf_ref,
                        slot,
                        "VA inner BG (direct openings)",
                    )
                })
                .collect()
        } else {
            let snaps_ref = snaps_buf.as_ref().expect("snaps_buf");
            let bg_backbone = make_bg(
                &openings_buf,
                snaps_ref,
                rw_buf.as_ref().expect("rw_buf"),
                0,
                "VA backbone BG",
            );
            queue.write_buffer(&params_buffers[0], 0, bytemuck::bytes_of(&base_params));
            let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("VA backbone encoder"),
            });
            dispatch_compute(
                &mut enc,
                "VA backbone pass",
                ctx.va_backbone_pipeline(),
                &bg_backbone,
                ((chunk_len as u32).div_ceil(64), 1, 1),
            );
            queue.submit(std::iter::once(enc.finish()));
            (0..num_slots)
                .map(|slot| make_bg(&openings_buf, snaps_ref, rn_buf_ref, slot, "VA inner BG"))
                .collect()
        };

        // 3b. Run double-buffered `va_inner_sp` across all switch points and reduce per group in f64.
        struct PendingSpBatch<'b> {
            sp_start: usize,
            batch_len: usize,
            read: PendingStagingRead<'b>,
        }
        let mut drain_sp_batch = |p: PendingSpBatch<'_>| -> Result<(), String> {
            p.read.wait_and_read(device, "VA", |data| {
                let partials: &[f32] = bytemuck::cast_slice(data);
                if is_gpvad {
                    fold_va_gpvad_readback_partials(
                        &mut group_aggs,
                        partials,
                        p.sp_start,
                        p.batch_len,
                        num_scenarios,
                        num_p_groups as usize,
                        max_t,
                        single_group,
                        &wg_owner,
                        wg_offset,
                    )
                } else {
                    fold_va_readback_partials(
                        &mut group_aggs,
                        partials,
                        p.sp_start,
                        p.batch_len,
                        num_scenarios,
                        num_p_groups as usize,
                        single_group,
                        &wg_owner,
                        wg_offset,
                    )
                }
            })
        };

        let mut pending: Option<PendingSpBatch<'_>> = None;
        let mut sp_start = 0_usize;
        let mut batch_idx = 0_usize;
        while sp_start < num_sp {
            let batch_len = (num_sp - sp_start).min(sp_batch);
            let slot = batch_idx % num_slots;
            base_params.sp_slot_start = sp_start as u32;
            queue.write_buffer(&params_buffers[slot], 0, bytemuck::bytes_of(&base_params));

            let copy_bytes = (batch_len as u64) * bytes_per_sp;
            let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("VA inner_sp encoder"),
            });
            if is_gpvad {
                enc.clear_buffer(&rpart_buffers[slot], 0, None);
            }
            dispatch_compute(
                &mut enc,
                "VA inner_sp pass",
                &ctx.va_inner_sp_pipeline,
                &bg_inners[slot],
                (num_p_groups, num_scenarios as u32, batch_len as u32),
            );
            enc.copy_buffer_to_buffer(
                &rpart_buffers[slot],
                0,
                &staging_buffers[slot],
                0,
                copy_bytes,
            );
            let sub_idx = queue.submit(std::iter::once(enc.finish()));

            let cur = PendingSpBatch {
                sp_start,
                batch_len,
                read: PendingStagingRead::start(
                    &staging_buffers[slot],
                    Some(copy_bytes),
                    Some(sub_idx),
                ),
            };
            // While the GPU executes batch `batch_idx` in `slot`, wait only for
            // the previous batch and fold its readback on the CPU.
            if let Some(prev) = pending.replace(cur) {
                drain_sp_batch(prev)?;
            }
            sp_start += batch_len;
            batch_idx += 1;
        }
        if let Some(last) = pending {
            drain_sp_batch(last)?;
        }

        offset += chunk_len;
    }

    err_scopes.finish("VA nested GPU")?;
    ctx.check_device_ready()?;

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok(group_aggs
        .into_iter()
        .map(|agg| {
            let switch_points = config
                .switch_points
                .iter()
                .enumerate()
                .map(|(slot, &sp)| {
                    if is_gpvad {
                        let sp_usize = (sp as usize).min(max_t);
                        let mut scenario_pvs = Vec::with_capacity(num_scenarios);
                        for n in 0..num_scenarios {
                            let cf_base = (slot * num_scenarios + n) * max_t;
                            let mut cum_pv = 0.0_f64;
                            let mut max_def = 0.0_f64;
                            for t in sp_usize..max_t {
                                cum_pv += agg[cf_base + t];
                                if cum_pv > max_def {
                                    max_def = cum_pv;
                                }
                            }
                            scenario_pvs.push(max_def);
                        }
                        summarize_switch_point_pvs(sp, scenario_pvs)
                    } else {
                        let start = slot * num_scenarios;
                        summarize_switch_point_pvs(sp, agg[start..start + num_scenarios].to_vec())
                    }
                })
                .collect();
            VaNestedResult {
                switch_points,
                used_gpu: true,
                elapsed_ms,
            }
        })
        .collect())
}

/// Fold one VA GPU `Ag43Gpvad` staging-buffer readback into per-group
/// `[switch_point × scenario × month]` `f64` discounted net cash outflows (B5),
/// rejecting any `NaN` or `±Inf` value read back from the device.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fold_va_gpvad_readback_partials(
    group_monthly_cf: &mut [Vec<f64>],
    partials: &[f32],
    sp_start: usize,
    batch_len: usize,
    num_scenarios: usize,
    num_p_groups: usize,
    max_t: usize,
    single_group: bool,
    wg_owner: &[usize],
    wg_offset: usize,
) -> Result<(), String> {
    let expected = batch_len
        .checked_mul(num_scenarios)
        .and_then(|v| v.checked_mul(num_p_groups))
        .and_then(|v| v.checked_mul(max_t))
        .ok_or_else(|| "VA GPU GPVAD readback dimensions overflow usize".to_string())?;
    if partials.len() < expected {
        return Err(format!(
            "VA GPU GPVAD readback truncated: got {} f32 elements, expected at least {expected}",
            partials.len()
        ));
    }
    for sp_local in 0..batch_len {
        let sp_idx = sp_start + sp_local;
        let row_off = sp_idx * num_scenarios;
        for n in 0..num_scenarios {
            let dst_base = (row_off + n) * max_t;
            for g in 0..num_p_groups {
                let src_base = ((sp_local * num_scenarios + n) * num_p_groups + g) * max_t;
                let owner = if single_group {
                    0
                } else {
                    wg_owner[wg_offset + g]
                };
                let dst = &mut group_monthly_cf[owner][dst_base..dst_base + max_t];
                for t in 0..max_t {
                    let v = partials[src_base + t];
                    if !v.is_finite() {
                        return Err(format!(
                            "non-finite f32 value ({v}) in VA GPU GPVAD readback at switch_point {sp_idx}, scenario {n}, workgroup {g}, month {t}"
                        ));
                    }
                    dst[t] += f64::from(v);
                }
            }
        }
    }
    Ok(())
}

/// Fold one VA GPU staging-buffer readback into per-group `[switch_point × scenario]`
/// `f64` totals, rejecting any `NaN` or `±Inf` value read back from the device.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fold_va_readback_partials(
    group_aggs: &mut [Vec<f64>],
    partials: &[f32],
    sp_start: usize,
    batch_len: usize,
    num_scenarios: usize,
    num_p_groups: usize,
    single_group: bool,
    wg_owner: &[usize],
    wg_offset: usize,
) -> Result<(), String> {
    let expected = batch_len
        .checked_mul(num_scenarios)
        .and_then(|v| v.checked_mul(num_p_groups))
        .ok_or_else(|| "VA GPU readback dimensions overflow usize".to_string())?;
    if partials.len() < expected {
        return Err(format!(
            "VA GPU readback truncated: got {} f32 elements, expected at least {expected}",
            partials.len()
        ));
    }
    for sp_local in 0..batch_len {
        let sp_idx = sp_start + sp_local;
        let row_off = sp_idx * num_scenarios;
        for n in 0..num_scenarios {
            let base = (sp_local * num_scenarios + n) * num_p_groups;
            if single_group {
                let mut sum = 0.0_f64;
                for g in 0..num_p_groups {
                    let v = partials[base + g];
                    if !v.is_finite() {
                        return Err(format!(
                            "non-finite f32 value ({v}) in VA GPU readback at switch_point {sp_idx}, scenario {n}, workgroup {g}"
                        ));
                    }
                    sum += f64::from(v);
                }
                group_aggs[0][row_off + n] += sum;
            } else {
                for g in 0..num_p_groups {
                    let v = partials[base + g];
                    if !v.is_finite() {
                        return Err(format!(
                            "non-finite f32 value ({v}) in VA GPU readback at switch_point {sp_idx}, scenario {n}, workgroup {g}"
                        ));
                    }
                    let owner = wg_owner[wg_offset + g];
                    group_aggs[owner][row_off + n] += f64::from(v);
                }
            }
        }
    }
    Ok(())
}

/// Lazily compile the `va_greeks_inner_sp` (fast, zero-decrement-tangent) and
/// `va_greeks_inner_sp_dec` (mortality/lapse decrement-tangent) compute pipelines
/// from the same WGSL module and 8-binding layout.
pub(super) fn create_va_greeks_pipeline(
    device: &wgpu::Device,
    wgsl_source: &str,
) -> (
    wgpu::BindGroupLayout,
    wgpu::ComputePipeline,
    wgpu::ComputePipeline,
) {
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("VA Greeks Layout"),
        entries: &[
            storage_entry(0, true),  // policies
            storage_entry(1, true),  // policy_meta (dedicated VaGreeksPolicyMeta)
            storage_entry(2, true),  // snaps (or openings directly when skip_backbone)
            storage_entry(3, true),  // returns_buf (reuses GpuVaScenarioBuffer.rn_buf)
            storage_entry(4, true),  // tables_buf ([mort | lapse | rn_disc | optional rn_rf])
            storage_entry(5, true),  // sp_map
            storage_entry(6, false), // rpart (vec4<f32>)
            uniform_entry(7),        // params
            storage_entry(8, true), // ret_tangents_buf (optional Vega dR/dsigma, dummy when unused)
        ],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("VA Greeks Pipeline Layout"),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("variable_annuity_greeks"),
        source: wgpu::ShaderSource::Wgsl(wgsl_source.into()),
    });
    let pipeline = create_compute_pipeline(
        device,
        "va_greeks_inner_sp",
        &pipeline_layout,
        &shader,
        "va_greeks_inner_sp",
    );
    let pipeline_chunk = create_compute_pipeline(
        device,
        "va_greeks_inner_sp_chunk",
        &pipeline_layout,
        &shader,
        "va_greeks_inner_sp_chunk",
    );
    (layout, pipeline, pipeline_chunk)
}

/// Run forward-mode AD VA Greeks across one or more policy groups on the GPU
/// (`KernelId::VariableAnnuityGreeks`), reusing an optional [`GpuVaScenarioBuffer`].
#[allow(clippy::too_many_arguments)]
pub fn run_va_nested_greeks_gpu_grouped(
    groups: &[VaGreeksPolicyGroup<'_>],
    cached_gpu_buf: Option<&GpuVaScenarioBuffer>,
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    rn_rf: Option<&[f64]>,
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    config: &VaGreeksRunConfig,
    allow_cpu_fallback: bool,
) -> Result<Vec<VaGreeksResult>, String> {
    run_va_nested_greeks_gpu_grouped_inner(
        groups,
        cached_gpu_buf,
        None,
        rw_returns,
        rn_returns,
        rn_disc,
        rn_rf,
        num_scenarios,
        mortality_table,
        lapse_table,
        config,
        allow_cpu_fallback,
        None,
    )
}

/// Variant of [`run_va_nested_greeks_gpu_grouped`] accepting a precomputed
/// scenario digest for O(1) [`GpuVaScenarioBuffer`] validation.
#[allow(clippy::too_many_arguments)]
pub fn run_va_nested_greeks_gpu_grouped_with_digest(
    groups: &[VaGreeksPolicyGroup<'_>],
    cached_gpu_buf: Option<&GpuVaScenarioBuffer>,
    cached_digest: Option<u64>,
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    rn_rf: Option<&[f64]>,
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    config: &VaGreeksRunConfig,
    allow_cpu_fallback: bool,
) -> Result<Vec<VaGreeksResult>, String> {
    run_va_nested_greeks_gpu_grouped_inner(
        groups,
        cached_gpu_buf,
        cached_digest,
        rw_returns,
        rn_returns,
        rn_disc,
        rn_rf,
        num_scenarios,
        mortality_table,
        lapse_table,
        config,
        allow_cpu_fallback,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_va_nested_greeks_gpu_grouped_inner(
    groups: &[VaGreeksPolicyGroup<'_>],
    cached_gpu_buf: Option<&GpuVaScenarioBuffer>,
    cached_digest: Option<u64>,
    rw_returns: &[[f64; 8]],
    rn_returns: &[[f64; 8]],
    rn_disc: &[f64],
    rn_rf: Option<&[f64]>,
    num_scenarios: usize,
    mortality_table: &[f64],
    lapse_table: &[f64],
    config: &VaGreeksRunConfig,
    allow_cpu_fallback: bool,
    chunk_cap_override: Option<usize>,
) -> Result<Vec<VaGreeksResult>, String> {
    let (delta_mode, plan) = config.chunk_plan()?;
    if groups.is_empty() {
        return Ok(Vec::new());
    }
    for (gi, g) in groups.iter().enumerate() {
        if g.policies.len() != g.openings.len() || g.policies.len() != g.policy_meta.len() {
            return Err(format!(
                "VA Greeks GPU group {gi}: mismatched lengths (policies={}, openings={}, meta={})",
                g.policies.len(),
                g.openings.len(),
                g.policy_meta.len()
            ));
        }
    }
    let nested = &config.nested;
    let max_t = nested.max_inner_months as usize;
    let expected_rn = num_scenarios * max_t;
    let expected_disc = num_scenarios * (max_t + 1);
    if rn_returns.len() < expected_rn {
        return Err(format!(
            "VA Greeks GPU: rn_returns length {} < {expected_rn}",
            rn_returns.len()
        ));
    }
    if rn_disc.len() < expected_disc
        || rn_disc
            .iter()
            .take(expected_disc)
            .any(|d| !d.is_finite() || *d <= 0.0)
    {
        return Err("VA Greeks GPU: rn_disc missing, non-finite, or non-positive".into());
    }
    let needs_gbm_drift = plan.chunks().iter().any(|c| {
        c.slots.iter().any(|s| {
            matches!(
                s,
                Some(VaSensitivity::Rho(RateRhoMode::RiskNeutralGbmDrift))
            )
        })
    });
    let mut vega_slot_map: BTreeMap<VegaVolTarget, u32> = BTreeMap::new();
    for chunk in plan.chunks() {
        for (_, key) in chunk.lane_keys() {
            if let VaSensitivity::Vega(target) = key {
                let next = vega_slot_map.len() as u32;
                vega_slot_map.entry(target).or_insert(next);
            }
        }
    }
    if (needs_gbm_drift || !vega_slot_map.is_empty()) && rn_rf.is_none() {
        return Err(
            "VA Greeks GPU: `RateRhoMode::RiskNeutralGbmDrift` and `VaSensitivity::Vega` require `rn_rf`"
                .into(),
        );
    }
    if let Some(rf) = rn_rf
        && (rf.len() < expected_rn || rf.iter().take(expected_rn).any(|v| !v.is_finite()))
    {
        return Err("VA Greeks GPU: rn_rf short or contains non-finite value".into());
    }
    let mut vega_tangents_f32: Vec<[f32; 8]> = Vec::new();
    if !vega_slot_map.is_empty() {
        let vol_meta = config
            .gbm_vol_meta
            .as_ref()
            .expect("chunk_plan validated gbm_vol_meta for Vega");
        let rf_slice = rn_rf.expect("validated rn_rf presence for Vega");
        let mut ordered: Vec<(u32, VegaVolTarget)> =
            vega_slot_map.iter().map(|(&t, &idx)| (idx, t)).collect();
        ordered.sort_by_key(|&(idx, _)| idx);
        vega_tangents_f32.reserve(ordered.len() * expected_rn);
        for (_, target) in ordered {
            let rows = compute_va_vega_return_tangents(
                rn_returns,
                rf_slice,
                num_scenarios,
                max_t,
                target,
                vol_meta,
            )?;
            vega_tangents_f32.extend(rows.into_iter().map(|r| r.map(|v| v as f32)));
        }
    }

    let cpu_fallback = || -> Result<Vec<VaGreeksResult>, String> {
        groups
            .iter()
            .map(|g| {
                run_va_nested_greeks_cpu_f64(
                    g.policies,
                    g.openings,
                    g.policy_meta,
                    rw_returns,
                    rn_returns,
                    rn_disc,
                    rn_rf,
                    num_scenarios,
                    mortality_table,
                    lapse_table,
                    config,
                )
            })
            .collect()
    };

    let num_sp = nested.switch_points.len();
    let total_input_policies: usize = groups.iter().map(|g| g.policies.len()).sum();
    if total_input_policies == 0 || num_scenarios == 0 || num_sp == 0 {
        let zero_chunks: Vec<Vec<Dual<f64, 3>>> =
            vec![vec![Dual::<f64, 3>::zero(); num_scenarios]; plan.chunks().len()];
        let mut results = Vec::with_capacity(groups.len());
        for _ in groups {
            let mut switch_points = Vec::with_capacity(num_sp);
            for &sp in &nested.switch_points {
                switch_points.push(assemble_va_switch_point_from_chunks(
                    sp,
                    &plan,
                    delta_mode,
                    config.rate_rho_mode,
                    config.fee_target,
                    0.0,
                    [0.0; 7],
                    &zero_chunks,
                    0.0,
                    0.0,
                )?);
            }
            results.push(VaGreeksResult {
                switch_points,
                delta_mode,
                rate_rho_mode: config.rate_rho_mode,
                fee_target: config.fee_target,
                used_gpu: false,
                elapsed_ms: 0.0,
            });
        }
        return Ok(results);
    }

    let Some(ctx) = gpu_context_ref() else {
        if allow_cpu_fallback {
            return cpu_fallback();
        }
        return Err("VA Greeks GPU requested, but no GPU adapter is available".into());
    };

    ctx.check_device_ready()?;
    let t0 = Instant::now();
    let device = &ctx.device;
    let queue = &ctx.queue;
    let (greeks_layout, greeks_pipeline, greeks_pipeline_chunk) = ctx.va_greeks_pipeline();
    let device_max_binding = ctx.max_storage_buffer_binding_size;
    let max_binding = device_max_binding.min(120 * 1024 * 1024);
    let max_wg = ctx.max_workgroups_per_dimension as usize;
    if num_scenarios > max_wg {
        return Err(format!(
            "VA Greeks GPU: num_scenarios ({num_scenarios}) exceeds max_workgroups_per_dimension ({max_wg})"
        ));
    }

    let wg_size = VA_WORKGROUP_SIZE as usize;
    let skip_backbone = nested.outer_months == 0 && nested.switch_points.as_slice() == [0];

    let reusable = cached_gpu_buf.filter(|b| match cached_digest {
        Some(digest) => b.matches_digest(
            digest,
            rn_returns.len(),
            rn_disc.len(),
            num_scenarios,
            nested.max_inner_months,
        ),
        None => b.matches_inputs(rn_returns, rn_disc, num_scenarios, nested.max_inner_months),
    });

    let rn_vec4_opt = if reusable.is_some() {
        None
    } else {
        let v = pack_va_returns_f32(rn_returns);
        check_storage_binding_size(
            "VA Greeks rn_returns",
            std::mem::size_of_val(v.as_slice()) as u64,
            device_max_binding,
        )?;
        Some(v)
    };
    let rw_vec4_opt = if skip_backbone {
        None
    } else {
        let v = pack_va_returns_f32(rw_returns);
        check_storage_binding_size(
            "VA Greeks rw_returns",
            std::mem::size_of_val(v.as_slice()) as u64,
            device_max_binding,
        )?;
        Some(v)
    };

    // Pack [mortality | lapse | rn_disc | optional rn_rf] into one `tables_buf`.
    let disc_len = reusable.map_or(rn_disc.len(), |b| b.rn_disc_f32.len());
    let rf_len = rn_rf.map_or(0, |s| s.len());
    let mut tables: Vec<f32> =
        Vec::with_capacity(mortality_table.len() + lapse_table.len() + disc_len + rf_len + 4);
    if mortality_table.is_empty() {
        tables.push(0.0);
    } else {
        tables.extend(mortality_table.iter().map(|&v| v as f32));
    }
    let lapse_offset = tables.len() as u32;
    if lapse_table.is_empty() {
        tables.push(0.0);
    } else {
        tables.extend(lapse_table.iter().map(|&v| v as f32));
    }
    let disc_offset = tables.len() as u32;
    if let Some(b) = reusable {
        tables.extend_from_slice(&b.rn_disc_f32);
    } else {
        tables.extend(rn_disc.iter().map(|&v| v as f32));
    }
    let (rf_offset, has_rf) = if let Some(rf) = rn_rf {
        let off = tables.len() as u32;
        tables.extend(rf.iter().take(expected_rn).map(|&v| v as f32));
        (off, 1_u32)
    } else {
        (0_u32, 0_u32)
    };
    check_storage_binding_size(
        "VA Greeks tables_buf",
        std::mem::size_of_val(tables.as_slice()) as u64,
        device_max_binding,
    )?;

    let sp_list_offset = nested.outer_months + 1;
    let mut sp_map_host = vec![u32::MAX; sp_list_offset as usize + num_sp];
    for (slot, &sp) in nested.switch_points.iter().enumerate() {
        if (sp as usize) < sp_list_offset as usize {
            sp_map_host[sp as usize] = slot as u32;
        }
        sp_map_host[sp_list_offset as usize + slot] = sp;
    }

    let err_scopes = GpuErrorScopes::push(device);
    let owned_rn_buf: Option<wgpu::Buffer> = rn_vec4_opt
        .as_ref()
        .map(|rn_vec4| create_storage_init(device, "VA Greeks rn_returns", rn_vec4));
    let rn_buf_ref: &wgpu::Buffer = reusable
        .map(|b| &b.rn_buf)
        .or(owned_rn_buf.as_ref())
        .expect("rn_buf present");
    let rw_buf: Option<wgpu::Buffer> = rw_vec4_opt
        .as_ref()
        .map(|rw_vec4| create_storage_init(device, "VA Greeks rw_returns", rw_vec4));
    let tables_buf = create_storage_init(device, "VA Greeks tables_buf", &tables);
    let sp_map_buf = create_storage_init(device, "VA Greeks sp_map", &sp_map_host);

    // Compute exact f64 live block Delta and per-class AV bases per group.
    let group_bases: Vec<(Vec<f64>, Vec<[f64; 7]>)> = groups
        .iter()
        .map(|g| {
            compute_group_delta_and_class_bases(
                g.policies,
                g.openings,
                rw_returns,
                mortality_table,
                lapse_table,
                nested,
                delta_mode,
            )
        })
        .collect();

    let single_group = groups.len() == 1;
    let cap_hint = total_input_policies
        + if single_group {
            0
        } else {
            groups.len() * wg_size
        };
    let mut gpu_policies: Vec<VaGpuPolicy> = Vec::with_capacity(cap_hint);
    let mut gpu_openings: Vec<VaPathState> = Vec::with_capacity(cap_hint);
    let mut gpu_meta: Vec<VaGreeksPolicyMeta> = Vec::with_capacity(cap_hint);
    let mut wg_owner: Vec<usize> = Vec::new();
    let mut order: Vec<usize> = Vec::new();

    for (gi, g) in groups.iter().enumerate() {
        if g.policies.is_empty() {
            continue;
        }
        order.clear();
        order.extend(0..g.policies.len());
        order.sort_unstable_by(|&a, &b| {
            g.policies[b]
                .horizon_months()
                .cmp(&g.policies[a].horizon_months())
        });
        for &idx in &order {
            gpu_policies.push(g.policies[idx].to_gpu());
            gpu_openings.push(g.openings[idx].to_gpu());
            gpu_meta.push(g.policy_meta[idx].to_gpu());
        }
        let n_wg = g.policies.len().div_ceil(wg_size);
        wg_owner.extend(std::iter::repeat_n(gi, n_wg));
        if !single_group {
            let pad = n_wg * wg_size - g.policies.len();
            if pad > 0 {
                gpu_policies.resize(gpu_policies.len() + pad, VaGpuPolicy::zeroed());
                gpu_openings.resize(gpu_openings.len() + pad, VaPathState::zeroed());
                gpu_meta.resize(gpu_meta.len() + pad, VaGreeksPolicyMeta::zeroed());
            }
        }
    }

    let is_gpvad = nested.metric == VaValuationMetric::Ag43Gpvad;
    let rpart_cap = (32 * 1024 * 1024_u64).min(device_max_binding);
    let bytes_per_p_grp_sp = if is_gpvad {
        (num_scenarios as u64) * (max_t.max(1) as u64) * 16
    } else {
        (num_scenarios as u64) * 16
    };
    let max_p_groups_by_rpart = (rpart_cap / bytes_per_p_grp_sp.max(16)) as usize;
    if max_p_groups_by_rpart == 0 {
        return Err(format!(
            "VA Greeks GPU: single workgroup rpart footprint ({bytes_per_p_grp_sp} B) exceeds limit ({rpart_cap} B)"
        ));
    }
    let bytes_per_policy_snaps = (num_sp as u64) * (std::mem::size_of::<VaPathState>() as u64);
    let mut chunk_cap = ((max_binding / bytes_per_policy_snaps.max(1)) as usize)
        .min((max_binding / (std::mem::size_of::<VaGpuPolicy>() as u64)) as usize)
        .min(max_wg * wg_size)
        .min(max_p_groups_by_rpart.saturating_mul(wg_size))
        .min(gpu_policies.len());
    if let Some(ov) = chunk_cap_override {
        chunk_cap = chunk_cap.min(ov.max(wg_size));
    }
    if chunk_cap >= wg_size {
        chunk_cap = (chunk_cap / wg_size) * wg_size;
    }
    if chunk_cap == 0 {
        return Err("VA Greeks GPU: policy footprint exceeds storage binding limit".into());
    }

    let params_buf = create_uniform_buffer(
        device,
        "VA Greeks UniformParams",
        std::mem::size_of::<VaGreeksUniformParams>() as u64,
    );
    let bb_params_buf = (!skip_backbone).then(|| {
        create_uniform_buffer(
            device,
            "VA Greeks Backbone Params",
            std::mem::size_of::<VaUniformParams>() as u64,
        )
    });

    let group_buf_len = num_sp * num_scenarios * if is_gpvad { max_t } else { 1 };
    let num_ad_chunks = plan.chunks().len();
    let mut chunk_group_aggs: Vec<Vec<Vec<Dual<f64, 3>>>> =
        vec![vec![vec![Dual::<f64, 3>::zero(); group_buf_len]; groups.len()]; num_ad_chunks];

    let ret_tangents_buf = if vega_tangents_f32.is_empty() {
        create_storage_init(
            device,
            "VA Greeks ret_tangents_buf (dummy)",
            &[[0.0_f32; 8]],
        )
    } else {
        check_storage_binding_size(
            "va_greeks ret_tangents_buf",
            (vega_tangents_f32.len() * std::mem::size_of::<[f32; 8]>()) as u64,
            device_max_binding,
        )?;
        create_storage_init(device, "VA Greeks ret_tangents_buf", &vega_tangents_f32)
    };

    let mut offset = 0_usize;
    while offset < gpu_policies.len() {
        let chunk_len = (gpu_policies.len() - offset).min(chunk_cap);
        let num_p_groups = (chunk_len as u32).div_ceil(VA_WORKGROUP_SIZE);
        let wg_offset = offset / wg_size;

        let policies_buf = create_storage_init(
            device,
            "VA Greeks policies_chunk",
            &gpu_policies[offset..offset + chunk_len],
        );
        let openings_buf = create_storage_init(
            device,
            "VA Greeks openings_chunk",
            &gpu_openings[offset..offset + chunk_len],
        );
        let meta_buf = create_storage_init(
            device,
            "VA Greeks meta_chunk",
            &gpu_meta[offset..offset + chunk_len],
        );
        let snaps_buf: Option<wgpu::Buffer> = if skip_backbone {
            None
        } else {
            let snaps_bytes =
                (num_sp as u64) * (chunk_len as u64) * (std::mem::size_of::<VaPathState>() as u64);
            Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("VA Greeks snaps_chunk"),
                size: snaps_bytes.max(80),
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            }))
        };

        let bytes_per_sp = (num_p_groups as u64) * bytes_per_p_grp_sp;
        check_storage_binding_size(
            "VA Greeks rpart (single sp)",
            bytes_per_sp,
            device_max_binding,
        )?;
        let sp_batch = ((rpart_cap / bytes_per_sp.max(16)) as usize)
            .clamp(1, max_wg)
            .min(num_sp);
        let rpart_bytes = ((sp_batch as u64) * bytes_per_sp).max(16);
        let rpart_buf = create_storage_rw(device, "VA Greeks rpart", rpart_bytes, true);
        let staging_buf = create_staging_read_buffer(device, "VA Greeks staging", rpart_bytes);

        // 1. Run existing primal `va_backbone` if outer stepping is required.
        let snaps_ref: &wgpu::Buffer = if let Some(sb) = snaps_buf.as_ref() {
            let bb_params = VaUniformParams {
                num_policies: chunk_len as u32,
                num_scenarios: num_scenarios as u32,
                outer_months: nested.outer_months,
                max_inner_months: nested.max_inner_months,
                mort_stride: nested.mort_stride,
                lapse_stride: nested.lapse_stride,
                lapse_offset,
                disc_offset,
                sp_slot_start: 0,
                sp_list_offset,
                num_p_groups,
                metric: nested.metric as u32,
                _pad0: 0,
                _pad1: 0,
                _pad2: 0,
                _pad3: 0,
            };
            let bb_pbuf = bb_params_buf.as_ref().expect("bb_params_buf");
            queue.write_buffer(bb_pbuf, 0, bytemuck::bytes_of(&bb_params));
            let bg_bb = create_bind_group(
                device,
                "VA Greeks backbone BG",
                &ctx.va_bind_group_layout,
                &[
                    &policies_buf,
                    &openings_buf,
                    sb,
                    rw_buf.as_ref().expect("rw_buf"),
                    &tables_buf,
                    &sp_map_buf,
                    &rpart_buf,
                    bb_pbuf,
                ],
            );
            let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("VA Greeks backbone enc"),
            });
            dispatch_compute(
                &mut enc,
                "VA Greeks backbone pass",
                ctx.va_backbone_pipeline(),
                &bg_bb,
                ((chunk_len as u32).div_ceil(64), 1, 1),
            );
            queue.submit(std::iter::once(enc.finish()));
            sb
        } else {
            &openings_buf
        };

        // 2. Dispatch `va_greeks_inner_sp` across switch-point batches.
        let bg_greeks = create_bind_group(
            device,
            "VA Greeks inner BG",
            greeks_layout,
            &[
                &policies_buf,
                &meta_buf,
                snaps_ref,
                rn_buf_ref,
                &tables_buf,
                &sp_map_buf,
                &rpart_buf,
                &params_buf,
                &ret_tangents_buf,
            ],
        );

        let mut g_params = VaGreeksUniformParams {
            num_policies: chunk_len as u32,
            num_scenarios: num_scenarios as u32,
            outer_months: nested.outer_months,
            max_inner_months: nested.max_inner_months,
            mort_stride: nested.mort_stride,
            lapse_stride: nested.lapse_stride,
            lapse_offset,
            disc_offset,
            sp_slot_start: 0,
            sp_list_offset,
            num_p_groups,
            metric: nested.metric as u32,
            rf_offset,
            _pad0: 0,
            _pad1: 0,
            has_rf,
            lane_kind: [VA_LANE_NONE; 4],
            lane_param: [0; 4],
        };

        for (ad_ci, ad_chunk) in plan.chunks().iter().enumerate() {
            let mut lane_kind = [VA_LANE_NONE; 4];
            let mut lane_param = [0_u32; 4];
            for (lane, opt_key) in ad_chunk.slots.iter().enumerate() {
                if let Some(key) = *opt_key {
                    let (k, p) = match key {
                        VaSensitivity::Vega(target) => (VA_LANE_VEGA, vega_slot_map[&target]),
                        other => other.lane_encoding(),
                    };
                    lane_kind[lane] = k;
                    lane_param[lane] = p;
                }
            }
            g_params.lane_kind = lane_kind;
            g_params.lane_param = lane_param;
            let is_canonical_base = matches!(
                ad_chunk.slots,
                [
                    Some(VaSensitivity::Delta(_)),
                    Some(VaSensitivity::Rho(_)),
                    Some(VaSensitivity::Fee(_)),
                ]
            );
            let active_pipeline = if is_canonical_base {
                greeks_pipeline
            } else {
                greeks_pipeline_chunk
            };

            let mut sp_start = 0_usize;
            while sp_start < num_sp {
                let batch_len = (num_sp - sp_start).min(sp_batch);
                g_params.sp_slot_start = sp_start as u32;
                queue.write_buffer(&params_buf, 0, bytemuck::bytes_of(&g_params));
                let copy_bytes = (batch_len as u64) * bytes_per_sp;

                let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("VA Greeks inner enc"),
                });
                if is_gpvad {
                    enc.clear_buffer(&rpart_buf, 0, None);
                }
                dispatch_compute(
                    &mut enc,
                    "VA Greeks inner pass",
                    active_pipeline,
                    &bg_greeks,
                    (num_p_groups, num_scenarios as u32, batch_len as u32),
                );
                enc.copy_buffer_to_buffer(&rpart_buf, 0, &staging_buf, 0, copy_bytes);
                let sub_idx = queue.submit(std::iter::once(enc.finish()));

                PendingStagingRead::start(&staging_buf, Some(copy_bytes), Some(sub_idx))
                    .wait_and_read(device, "VA Greeks", |data| {
                        let partials: &[[f32; 4]] = bytemuck::cast_slice(data);
                        fold_va_greeks_readback_partials(
                            &mut chunk_group_aggs[ad_ci],
                            partials,
                            sp_start,
                            batch_len,
                            num_scenarios,
                            num_p_groups as usize,
                            if is_gpvad { max_t } else { 1 },
                            single_group,
                            &wg_owner,
                            wg_offset,
                        )
                    })?;
                sp_start += batch_len;
            }
        }
        offset += chunk_len;
    }

    err_scopes.finish("VA Greeks GPU")?;
    ctx.check_device_ready()?;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let mut out = Vec::with_capacity(groups.len());
    for (gi, (bases, class_bases)) in group_bases.into_iter().enumerate() {
        let mut switch_points = Vec::with_capacity(num_sp);
        for (slot, &sp) in nested.switch_points.iter().enumerate() {
            let mut per_chunk_duals: Vec<Vec<Dual<f64, 3>>> = Vec::with_capacity(num_ad_chunks);
            for aggs_for_chunk in &chunk_group_aggs {
                let agg = &aggs_for_chunk[gi];
                let scenario_duals: Vec<Dual<f64, 3>> = if is_gpvad {
                    let sp_usize = (sp as usize).min(max_t);
                    (0..num_scenarios)
                        .map(|n| {
                            let cf_base = (slot * num_scenarios + n) * max_t;
                            let mut cum = Dual::<f64, 3>::zero();
                            let mut max_def = Dual::<f64, 3>::zero();
                            for t in sp_usize..max_t {
                                cum += agg[cf_base + t];
                                if cum.val > max_def.val {
                                    max_def = cum;
                                }
                            }
                            max_def
                        })
                        .collect()
                } else {
                    let start = slot * num_scenarios;
                    agg[start..start + num_scenarios].to_vec()
                };
                per_chunk_duals.push(scenario_duals);
            }
            switch_points.push(assemble_va_switch_point_from_chunks(
                sp,
                &plan,
                delta_mode,
                config.rate_rho_mode,
                config.fee_target,
                bases[slot],
                class_bases[slot],
                &per_chunk_duals,
                1e-6,
                1e-4,
            )?);
        }
        out.push(VaGreeksResult {
            switch_points,
            delta_mode,
            rate_rho_mode: config.rate_rho_mode,
            fee_target: config.fee_target,
            used_gpu: true,
            elapsed_ms,
        });
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fold_va_greeks_readback_partials(
    group_aggs: &mut [Vec<Dual<f64, 3>>],
    partials: &[[f32; 4]],
    sp_start: usize,
    batch_len: usize,
    num_scenarios: usize,
    num_p_groups: usize,
    stride_t: usize,
    single_group: bool,
    wg_owner: &[usize],
    wg_offset: usize,
) -> Result<(), String> {
    let expected = batch_len
        .checked_mul(num_scenarios)
        .and_then(|v| v.checked_mul(num_p_groups))
        .and_then(|v| v.checked_mul(stride_t))
        .ok_or_else(|| "VA Greeks GPU readback dimensions overflow usize".to_string())?;
    if partials.len() < expected {
        return Err(format!(
            "VA Greeks GPU readback truncated: got {} vec4 elements, expected {expected}",
            partials.len()
        ));
    }
    for sp_local in 0..batch_len {
        let sp_idx = sp_start + sp_local;
        let row_off = sp_idx * num_scenarios;
        for n in 0..num_scenarios {
            let dst_base = (row_off + n) * stride_t;
            for g in 0..num_p_groups {
                let src_base = ((sp_local * num_scenarios + n) * num_p_groups + g) * stride_t;
                let owner = if single_group {
                    0
                } else {
                    wg_owner[wg_offset + g]
                };
                let dst = &mut group_aggs[owner][dst_base..dst_base + stride_t];
                for t in 0..stride_t {
                    let v = partials[src_base + t];
                    if !v[0].is_finite()
                        || !v[1].is_finite()
                        || !v[2].is_finite()
                        || !v[3].is_finite()
                    {
                        return Err(format!(
                            "non-finite vec4<f32> ({v:?}) in VA Greeks GPU readback at sp={sp_idx}, scen={n}, wg={g}, t={t}"
                        ));
                    }
                    dst[t] += Dual {
                        val: f64::from(v[0]),
                        d: [f64::from(v[1]), f64::from(v[2]), f64::from(v[3])],
                    };
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_va_readback_partials_rejects_nan_and_infinity() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut single = vec![vec![0.0_f64; 2]];
            let err = fold_va_readback_partials(
                &mut single,
                &[10.0, bad, 5.0, 2.0],
                0,
                1,
                2,
                2,
                true,
                &[],
                0,
            )
            .expect_err("non-finite VA readback must fail in single-group mode");
            assert!(
                err.contains("non-finite f32 value"),
                "unexpected err: {err}"
            );

            let mut multi = vec![vec![0.0_f64; 2], vec![0.0_f64; 2]];
            let err_multi = fold_va_readback_partials(
                &mut multi,
                &[10.0, 1.0, 5.0, bad],
                0,
                1,
                2,
                2,
                false,
                &[0, 1],
                0,
            )
            .expect_err("non-finite VA readback must fail in multi-group mode");
            assert!(
                err_multi.contains("non-finite f32 value"),
                "unexpected err: {err_multi}"
            );
        }
    }

    #[test]
    fn fold_va_gpvad_readback_partials_rejects_nan_and_infinity() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut single = vec![vec![0.0_f64; 4]]; // 1 sp * 2 scens * 2 months
            let err = fold_va_gpvad_readback_partials(
                &mut single,
                &[1.0, 2.0, bad, 4.0],
                0,
                1,
                2,
                1,
                2,
                true,
                &[],
                0,
            )
            .expect_err("non-finite VA GPVAD readback must fail");
            assert!(
                err.contains("non-finite f32 value"),
                "unexpected err: {err}"
            );
        }
    }

    #[test]
    fn fold_va_greeks_readback_partials_rejects_nan_and_infinity_in_any_lane() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            for lane in 0..4 {
                let mut v = [1.0_f32; 4];
                v[lane] = bad;
                let mut aggs = vec![vec![Dual::<f64, 3>::zero(); 2]];
                let err = fold_va_greeks_readback_partials(
                    &mut aggs,
                    &[[1.0; 4], v],
                    0,
                    1,
                    2,
                    1,
                    1,
                    true,
                    &[],
                    0,
                )
                .expect_err("non-finite VA Greeks readback must fail");
                assert!(
                    err.contains("non-finite vec4<f32>"),
                    "unexpected err: {err}"
                );
            }
        }
    }
}
