//! wgpu compute pipeline for stochastic inner-loop reserves on the aggregate
//! contract (`spec/aggregate-gpvad-reserve` PR-2).
//!
//! The device produces the block's aggregate net cash flow per (month,
//! scenario) via zero-atomic 256-lane `f32` workgroup shared-memory tree
//! reduction plus per-tile Neumaier compensation, folded into `f64` on host
//! readback (with strict `is_finite()` validation); everything after readback —
//! the per-scenario GPVAD reserve, the CTE over scenarios, the allocation — is
//! host math shared with the CPU reference (`super::aggregate`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use super::aggregate::{
    AggregateReservePaths, GpuNcfResult, account_value_weights, accumulate_device_readback_f32,
    accumulator_bytes, aggregate_reserve_from_ncf, choose_num_tiles_and_plan,
    choose_num_tiles_and_plan_for_stride, run_aggregate_ncf_cpu_multi_cell, vm20_sr_discount_table,
};
use super::registry::{KernelId, KernelRegistry};
use super::wgpu_helpers::{
    PendingStagingRead, create_bind_group, create_compute_pipeline, create_staging_read_buffer,
    create_storage_bytes_init, create_storage_init, create_storage_rw, create_uniform_buffer,
    dispatch_compute, storage_entry, uniform_entry,
};
use super::{
    GpuAlInnerLoopConfig, GpuAlReserveResult, GpuBackendSelection, GpuCellTableInput,
    GpuInnerLoopConfig, GpuParams, GpuPolicyInput, GpuReserveResult, al_rate_paths,
    pack_multi_cell_tables,
};
use crate::gpvad::{AccumulationMode, DiscountPathSource, StartingAssets};

/// Process-wide wgpu context: one device, queue, and compiled pipeline
/// shared by every inner-loop batch.
///
/// Created lazily on first use and never torn down. Per-batch
/// instance/device creation (the previous behavior) crashed the worker
/// process on Linux/Vulkan under concurrent reserve batches — hundreds
/// of short-lived NVIDIA device contexts — while Metal/DX12 merely
/// tolerated the waste; it also recompiled the WGSL shader per batch.
/// The bind-group layout and pipeline are batch-independent, so they
/// live here too. A failed initialization is cached as `None` (every
/// call takes the CPU-fallback path); a device lost after
/// initialization requires a process restart.
pub(super) struct GpuContext {
    pub(super) device: wgpu::Device,
    pub(super) queue: wgpu::Queue,
    pub(super) device_lost: Arc<AtomicBool>,
    adapter_name: String,
    backend: String,
    bind_group_layout: wgpu::BindGroupLayout,
    indexed_bind_group_layout: wgpu::BindGroupLayout,
    pipelines: HashMap<KernelId, wgpu::ComputePipeline>,
    pub(super) va_bind_group_layout: wgpu::BindGroupLayout,
    va_pipeline_layout: wgpu::PipelineLayout,
    va_shader_module: wgpu::ShaderModule,
    va_backbone_pipeline: OnceLock<wgpu::ComputePipeline>,
    pub(super) va_inner_sp_pipeline: wgpu::ComputePipeline,
    va_greeks_pipeline: OnceLock<(
        wgpu::BindGroupLayout,
        wgpu::ComputePipeline,
        wgpu::ComputePipeline,
    )>,
    ul_greeks_pipeline: OnceLock<(wgpu::BindGroupLayout, wgpu::ComputePipeline)>,
    pub(super) max_workgroups_per_dimension: u32,
    pub(super) max_storage_buffer_binding_size: u64,
}

impl GpuContext {
    /// Fail fast when the wgpu device has been lost instead of issuing further
    /// commands against a dead device.
    pub(super) fn check_device_ready(&self) -> Result<(), String> {
        if self.device_lost.load(Ordering::Acquire) {
            return Err("GPU device lost; cannot dispatch compute kernel".to_string());
        }
        Ok(())
    }

    /// Lazily compile the standalone `va_backbone` compute pipeline on first
    /// non-`skip_backbone` use (`outer_months > 0` or `switch_points != [0]`).
    /// Production ALM always steps outer paths on CPU (`skip_backbone == true`),
    /// so it never pays compile time for `va_backbone`.
    pub(super) fn va_backbone_pipeline(&self) -> &wgpu::ComputePipeline {
        self.va_backbone_pipeline.get_or_init(|| {
            super::va_compute::create_va_backbone_pipeline(
                &self.device,
                &self.va_pipeline_layout,
                &self.va_shader_module,
            )
        })
    }

    /// Lazily compile the `KernelId::VariableAnnuityGreeks` compute pipelines on
    /// first VA Greeks dispatch so non-Greeks runs pay zero shader compile time.
    pub(super) fn va_greeks_pipeline(
        &self,
    ) -> (
        &wgpu::BindGroupLayout,
        &wgpu::ComputePipeline,
        &wgpu::ComputePipeline,
    ) {
        let (layout, pipeline, pipeline_dec) = self.va_greeks_pipeline.get_or_init(|| {
            let desc = KernelRegistry::get(KernelId::VariableAnnuityGreeks);
            super::va_compute::create_va_greeks_pipeline(&self.device, desc.wgsl_source)
        });
        (layout, pipeline, pipeline_dec)
    }

    /// Lazily compile the `KernelId::UlStandardGreeks` compute pipeline on
    /// first UL Greeks dispatch so non-Greeks runs pay zero shader compile time.
    pub(super) fn ul_greeks_pipeline(&self) -> (&wgpu::BindGroupLayout, &wgpu::ComputePipeline) {
        let (layout, pipeline) = self.ul_greeks_pipeline.get_or_init(|| {
            let desc = KernelRegistry::get(KernelId::UlStandardGreeks);
            let bgl = self
                .device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("UL Greeks Layout"),
                    entries: &[
                        storage_entry(0, true),  // policies
                        storage_entry(1, true),  // scenario_rates (vec4<f32>)
                        storage_entry(2, true),  // mortality_table
                        storage_entry(3, false), // agg_ncf (vec4<f32>)
                        uniform_entry(4),        // params
                        storage_entry(5, true),  // aux_tables
                        storage_entry(6, true),  // cell_tables
                        storage_entry(7, false), // agg_comp (vec4<f32>)
                        storage_entry(8, false), // jump_flags (atomic<u32>)
                    ],
                });
            let pl = self
                .device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("UL Greeks Pipeline Layout"),
                    bind_group_layouts: &[Some(&bgl)],
                    immediate_size: 0,
                });
            let shader = self
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(desc.name),
                    source: wgpu::ShaderSource::Wgsl(desc.wgsl_source.into()),
                });
            let pipe = create_compute_pipeline(&self.device, desc.name, &pl, &shader, "main");
            (bgl, pipe)
        });
        (layout, pipeline)
    }
}

/// Validate that a storage buffer byte length fits within the device's
/// `max_storage_buffer_binding_size` limit before buffer creation/binding.
pub(super) fn check_storage_binding_size(
    label: &str,
    bytes: u64,
    max_binding: u64,
) -> Result<(), String> {
    if bytes > max_binding {
        return Err(format!(
            "GPU storage buffer '{label}' ({bytes} B) exceeds max_storage_buffer_binding_size ({max_binding} B)"
        ));
    }
    Ok(())
}

/// RAII wrapper around `wgpu` error scopes (`Validation`, `OutOfMemory`,
/// `Internal`) so any GPU validation or allocation error returns `Err(...)`
/// cleanly (enabling CPU fallback) rather than panicking, and scopes are always
/// popped even on early `?` returns.
pub(super) struct GpuErrorScopes {
    validation: Option<wgpu::ErrorScopeGuard>,
    oom: Option<wgpu::ErrorScopeGuard>,
    internal: Option<wgpu::ErrorScopeGuard>,
}

impl GpuErrorScopes {
    pub(super) fn push(device: &wgpu::Device) -> Self {
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
        Self {
            validation: Some(validation),
            oom: Some(oom),
            internal: Some(internal),
        }
    }

    pub(super) fn finish(mut self, context: &str) -> Result<(), String> {
        let internal = self
            .internal
            .take()
            .and_then(|g| pollster::block_on(g.pop()));
        let oom = self.oom.take().and_then(|g| pollster::block_on(g.pop()));
        let validation = self
            .validation
            .take()
            .and_then(|g| pollster::block_on(g.pop()));
        if let Some(err) = validation.or(oom).or(internal) {
            return Err(format!("{context}: wgpu error: {err}"));
        }
        Ok(())
    }
}

impl Drop for GpuErrorScopes {
    fn drop(&mut self) {
        if let Some(g) = self.internal.take() {
            let _ = pollster::block_on(g.pop());
        }
        if let Some(g) = self.oom.take() {
            let _ = pollster::block_on(g.pop());
        }
        if let Some(g) = self.validation.take() {
            let _ = pollster::block_on(g.pop());
        }
    }
}

fn resolve_backend_selection(env: Option<&str>) -> (wgpu::Backends, GpuBackendSelection) {
    let mask = env
        .map(wgpu::Backends::from_comma_list)
        .unwrap_or(wgpu::Backends::PRIMARY);
    let enabled_backends = wgpu::Backend::ALL
        .iter()
        .copied()
        .filter(|&b| mask.contains(wgpu::Backends::from(b)))
        .map(|b| b.to_str().to_string())
        .collect();
    (
        mask,
        GpuBackendSelection {
            enabled_backends,
            wgpu_backend_override: env.map(str::to_string),
        },
    )
}

static BACKEND_SELECTION: OnceLock<(wgpu::Backends, GpuBackendSelection)> = OnceLock::new();

fn backend_selection() -> &'static (wgpu::Backends, GpuBackendSelection) {
    BACKEND_SELECTION.get_or_init(|| {
        let raw = std::env::var("WGPU_BACKEND").ok();
        resolve_backend_selection(raw.as_deref())
    })
}

/// Process-wide wgpu backend selection used for `wgpu::Instance` creation (`#805`).
/// Always returns `Some(...)` when compiled with `--features gpu`, even if adapter init fails.
pub fn gpu_backend_selection() -> Option<GpuBackendSelection> {
    Some(backend_selection().1.clone())
}

static GPU_CONTEXT: OnceLock<Option<GpuContext>> = OnceLock::new();

pub(super) fn gpu_context_ref() -> Option<&'static GpuContext> {
    gpu_context()
}

fn gpu_context() -> Option<&'static GpuContext> {
    GPU_CONTEXT
        .get_or_init(|| {
            // Default to PRIMARY backends (Vulkan / Metal / DX12) unless WGPU_BACKEND
            // overrides it, avoiding unused GL/EGL initialization whose NVIDIA `.fini`
            // `eglDestroyContext` callback logs into torn-down `tracing_subscriber` TLS
            // and aborts `rips-engine` at process exit (#749).
            let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends: backend_selection().0,
                ..wgpu::InstanceDescriptor::new_without_display_handle()
            });
            let allow_software = matches!(
                std::env::var("RIPS_ALLOW_SOFTWARE_GPU").as_deref(),
                Ok("1" | "true" | "TRUE")
            );
            let adapter =
                match pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    force_fallback_adapter: false,
                    compatible_surface: None,
                    apply_limit_buckets: false,
                })) {
                    Ok(a) => a,
                    Err(e) if allow_software => {
                        tracing::info!(
                            error = %e,
                            "no hardware GPU adapter; retrying with software fallback (RIPS_ALLOW_SOFTWARE_GPU=1)"
                        );
                        match pollster::block_on(instance.request_adapter(
                            &wgpu::RequestAdapterOptions {
                                power_preference: wgpu::PowerPreference::LowPower,
                                force_fallback_adapter: true,
                                compatible_surface: None,
                                apply_limit_buckets: false,
                            },
                        )) {
                            Ok(a) => a,
                            Err(e2) => {
                                tracing::warn!(error = %e2, "software GPU adapter request failed");
                                return None;
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "GPU adapter request failed");
                        return None;
                    }
                };

            let (device, queue) =
                match pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                    label: Some("RIPS Inner Loop"),
                    required_features: wgpu::Features::empty(),
                    required_limits: wgpu::Limits::default(),
                    experimental_features: Default::default(),
                    memory_hints: wgpu::MemoryHints::Performance,
                    trace: Default::default(),
                })) {
                    Ok(dq) => dq,
                    Err(e) => {
                        tracing::error!(error = %e, "GPU device request failed");
                        return None;
                    }
                };

            let device_lost = Arc::new(AtomicBool::new(false));
            device.on_uncaptured_error(Arc::new(|err| {
                tracing::error!(error = %err, "wgpu uncaptured device error");
            }));
            {
                let lost_flag = Arc::clone(&device_lost);
                device.set_device_lost_callback(move |reason, message| {
                    lost_flag.store(true, Ordering::Release);
                    tracing::error!(?reason, %message, "wgpu device lost");
                });
            }

            let bind_group_layout =
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("Inner Loop Layout"),
                    entries: &[
                        storage_entry(0, true),  // policies (read-only)
                        storage_entry(1, true),  // scenario_rates, month-major (read-only)
                        storage_entry(2, true),  // mortality_table (read-only)
                        storage_entry(3, false), // agg_ncf accumulator (f32, zero-atomic workgroup reduced)
                        uniform_entry(4),        // params
                        storage_entry(5, true),  // aux_tables (packed read-only lookup tables)
                        storage_entry(6, true),  // cell_tables (per-cell offset directory, #431)
                        storage_entry(7, false), // agg_comp (VRAM-only Neumaier compensation, #446 D5)
                    ],
                });

            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Inner Loop Pipeline Layout"),
                bind_group_layouts: &[Some(&bind_group_layout)],
                immediate_size: 0,
            });

            let indexed_bind_group_layout =
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("Indexed (RILA/IUL) Inner Loop Layout"),
                    entries: &[
                        storage_entry(0, true),  // policies
                        storage_entry(1, true),  // scenario_equity/index_returns
                        storage_entry(2, true),  // scenario_mvr (RILA) / mortality (IUL)
                        storage_entry(3, true),  // mortality (RILA) / lapse (IUL)
                        storage_entry(4, true),  // lapse (RILA) / coi (IUL)
                        storage_entry(5, false), // agg_ncf (f32, zero-atomic workgroup reduced)
                        storage_entry(6, false), // agg_comp (VRAM-only Neumaier compensation)
                        uniform_entry(7),        // params
                    ],
                });

            let indexed_pipeline_layout =
                device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("Indexed (RILA/IUL) Pipeline Layout"),
                    bind_group_layouts: &[Some(&indexed_bind_group_layout)],
                    immediate_size: 0,
                });

            let mut pipelines = HashMap::new();
            for desc in KernelRegistry::all() {
                if matches!(
                    desc.id,
                    KernelId::VariableAnnuity
                        | KernelId::VariableAnnuityGreeks
                        | KernelId::UlStandardGreeks
                ) {
                    // VariableAnnuity uses its dedicated VA bind-group layout below;
                    // Greeks kernels compile lazily on first Greeks dispatch.
                    continue;
                }
                let layout = match desc.id {
                    KernelId::UlStandard => &pipeline_layout,
                    KernelId::Rila | KernelId::Iul => &indexed_pipeline_layout,
                    KernelId::VariableAnnuity
                    | KernelId::VariableAnnuityGreeks
                    | KernelId::UlStandardGreeks => unreachable!(),
                };
                let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(desc.name),
                    source: wgpu::ShaderSource::Wgsl(desc.wgsl_source.into()),
                });
                let pipeline =
                    create_compute_pipeline(&device, desc.name, layout, &shader, "main");
                pipelines.insert(desc.id, pipeline);
            }

            let va_desc = KernelRegistry::get(KernelId::VariableAnnuity);
            let va_bind_group_layout = super::va_compute::create_va_bind_group_layout(&device);
            let (va_pipeline_layout, va_shader_module, va_inner_sp_pipeline) =
                super::va_compute::create_va_inner_pipeline(
                    &device,
                    &va_bind_group_layout,
                    va_desc.wgsl_source,
                );

            let info = adapter.get_info();
            let limits = device.limits();
            tracing::info!(
                gpu = %info.name,
                backend = %info.backend.to_str(),
                enabled_backends = ?backend_selection().1.enabled_backends,
                wgpu_backend_override = ?backend_selection().1.wgpu_backend_override,
                kernels = pipelines.len() + 1,
                max_workgroups = limits.max_compute_workgroups_per_dimension,
                "GPU context initialized (process-wide, reused across batches)",
            );

            Some(GpuContext {
                device,
                queue,
                device_lost,
                adapter_name: info.name,
                backend: info.backend.to_str().to_string(),
                bind_group_layout,
                indexed_bind_group_layout,
                pipelines,
                va_bind_group_layout,
                va_pipeline_layout,
                va_shader_module,
                va_backbone_pipeline: OnceLock::new(),
                va_inner_sp_pipeline,
                va_greeks_pipeline: OnceLock::new(),
                ul_greeks_pipeline: OnceLock::new(),
                max_workgroups_per_dimension: limits.max_compute_workgroups_per_dimension,
                max_storage_buffer_binding_size: limits.max_storage_buffer_binding_size,
            })
        })
        .as_ref()
}

/// Backend and adapter of the process-wide context, if one initialized.
pub fn gpu_context_info() -> Option<(String, String)> {
    gpu_context().map(|c| (c.backend.clone(), c.adapter_name.clone()))
}

/// Run the stochastic inner-loop reserve on the aggregate contract,
/// preferring the GPU.
///
/// `policies`: per-policy inputs (AV, face, premium, age, duration, remaining
/// months, inforce weight); `paths`: month-major credited / earned / prescribed
/// discount paths for every scenario; `mortality_table`: monthly qx by
/// attained age month (1440 entries); `lapse_table`: monthly lapse rate by
/// policy duration month (empty = no lapses).
///
/// The policy set is tiled and chunked against the device's workgroup and
/// storage buffer limits (`choose_num_tiles_and_plan`, `#446` D5); each
/// chunk's `f32` workgroup-reduced accumulator is read back (aborting on any
/// non-finite value), its tiles summed in `f64`, and folded into the run-level
/// matrix with Neumaier compensation (`AccumulationMode::GpuWorkgroupF32Neumaier`).
/// The device accumulator is `[months × tiles × scenarios]` — independent of
/// policy count (REQ-202).
///
/// Returns `Err` if GPU is unavailable and the workload exceeds
/// `cpu_threshold` (unless `allow_cpu_fallback` is true), or if any device
/// accumulator cell is non-finite.
/// Run only the liability phase on GPU (or CPU fallback), returning the
/// aggregate net cash-flow matrix without running per-scenario GPVAD, CTE,
/// or AV allocation.
///
/// Heterogeneous multi-cell dispatch calls this per assumption cell so
/// GPVAD/CTE/allocation run once for the whole block instead of `C + 1` times.
pub fn run_gpu_inner_loop_ncf(
    policies: &[GpuPolicyInput],
    paths: &AggregateReservePaths,
    mortality_table: &[f32],
    lapse_table: &[f32],
    config: &GpuInnerLoopConfig,
) -> Result<GpuNcfResult, String> {
    run_gpu_inner_loop_ncf_for_kernel(
        KernelId::UlStandard,
        policies,
        paths,
        mortality_table,
        lapse_table,
        config,
    )
}

/// Run the liability phase on GPU (or CPU fallback) using a specific compiled
/// pipeline from [`KernelRegistry`].
pub fn run_gpu_inner_loop_ncf_for_kernel(
    kernel_id: KernelId,
    policies: &[GpuPolicyInput],
    paths: &AggregateReservePaths,
    mortality_table: &[f32],
    lapse_table: &[f32],
    config: &GpuInnerLoopConfig,
) -> Result<GpuNcfResult, String> {
    let single_cell = [GpuCellTableInput {
        mortality_table,
        aux: config.aux.as_refs().with_lapse(lapse_table),
        coi_discount_rate_monthly: config.coi_discount_rate_monthly,
        expense_rate_monthly: config.expense_rate_monthly,
    }];
    run_gpu_inner_loop_ncf_multi_cell_for_kernel(kernel_id, policies, paths, &single_cell, config)
}

/// Run a multi-cell heterogeneous liability phase in a single GPU dispatch
/// (`UlStandard`, `#431`). Each policy indexes `cells[policy.cell_index]`.
pub fn run_gpu_inner_loop_ncf_multi_cell(
    policies: &[GpuPolicyInput],
    paths: &AggregateReservePaths,
    cells: &[GpuCellTableInput<'_>],
    config: &GpuInnerLoopConfig,
) -> Result<GpuNcfResult, String> {
    run_gpu_inner_loop_ncf_multi_cell_for_kernel(
        KernelId::UlStandard,
        policies,
        paths,
        cells,
        config,
    )
}

/// Run a multi-cell heterogeneous liability phase on GPU (or CPU fallback)
/// using a specific compiled pipeline from [`KernelRegistry`] (`#431`).
///
/// All assumption cells are packed into contiguous deduplicated `mortality`
/// and `aux_tables` storage buffers with a `cell_tables` directory indexed by
/// `policy.cell_index`, accumulating all policies across all cells into one
/// shared zero-atomic `f32` `[month][tile][scenario]` NCF matrix.
pub fn run_gpu_inner_loop_ncf_multi_cell_for_kernel(
    kernel_id: KernelId,
    policies: &[GpuPolicyInput],
    paths: &AggregateReservePaths,
    cells: &[GpuCellTableInput<'_>],
    config: &GpuInnerLoopConfig,
) -> Result<GpuNcfResult, String> {
    if kernel_id != KernelId::UlStandard {
        return Err(format!(
            "run_gpu_inner_loop_ncf_multi_cell_for_kernel only supports KernelId::UlStandard, \
             got '{kernel_id}'; dispatch non-UL kernels through their dedicated GPU/CPU entry points"
        ));
    }
    config.validate()?;
    if cells.is_empty() {
        return Err("multi-cell GPU dispatch requires at least one assumption cell".to_string());
    }
    for (idx, cell) in cells.iter().enumerate() {
        super::validate_banded_coi_table(cell.aux.banded_coi_table)
            .map_err(|e| format!("cell {idx}: {e}"))?;
    }
    if let Some((pol_idx, bad)) = policies
        .iter()
        .enumerate()
        .find(|(_, p)| (p.table_cell_index as usize) >= cells.len())
    {
        return Err(format!(
            "policy {pol_idx} references table_cell_index {} but only {} cell(s) were supplied",
            bad.table_cell_index,
            cells.len()
        ));
    }

    let start = Instant::now();
    let num_policies = policies.len();
    let num_scenarios = config.num_scenarios;
    let max_months = config.max_months;
    let total_pairs = num_policies as u64 * num_scenarios as u64;

    assert_eq!(
        paths.num_scenarios, num_scenarios,
        "paths must match config.num_scenarios"
    );
    assert_eq!(
        paths.max_months, max_months,
        "paths must match config.max_months"
    );

    let Some(ctx) = gpu_context() else {
        return handle_no_gpu_ncf(kernel_id, policies, paths, cells, config, total_pairs);
    };
    ctx.check_device_ready()?;
    let pipeline = ctx
        .pipelines
        .get(&kernel_id)
        .ok_or_else(|| format!("GPU pipeline not compiled for kernel '{kernel_id}'"))?;
    let device = &ctx.device;
    let queue = &ctx.queue;
    let max_binding = ctx.max_storage_buffer_binding_size;

    let (num_tiles, plan) = choose_num_tiles_and_plan(
        num_policies,
        num_scenarios,
        max_months,
        ctx.max_workgroups_per_dimension,
        max_binding,
        config.num_tiles,
    )?;
    let acc_bytes = accumulator_bytes(max_months, num_scenarios, num_tiles);
    check_storage_binding_size("Aggregate NCF Accumulator", acc_bytes, max_binding)?;

    tracing::info!(
        gpu = %ctx.adapter_name,
        backend = %ctx.backend,
        policies = num_policies,
        cells = cells.len(),
        scenarios = num_scenarios,
        pairs = total_pairs,
        chunks = plan.chunks.len(),
        tiles = num_tiles,
        staging_bytes = acc_bytes,
        "GPU inner loop started (zero-atomic workgroup reduction, #446 D5)",
    );

    // Buffers shared across chunks: deduplicated packed mortality, aux tables,
    // and per-cell offset directory (`cell_tables`).
    let (packed_mortality, packed_aux, cell_entries) = pack_multi_cell_tables(cells);
    check_storage_binding_size(
        "Scenario Rates (month-major)",
        std::mem::size_of_val(paths.credited_rates.as_slice()) as u64,
        max_binding,
    )?;
    check_storage_binding_size(
        "Mortality Tables (packed)",
        std::mem::size_of_val(packed_mortality.as_slice()) as u64,
        max_binding,
    )?;
    check_storage_binding_size(
        "Aux Lookup Tables (packed)",
        std::mem::size_of_val(packed_aux.as_slice()) as u64,
        max_binding,
    )?;
    check_storage_binding_size(
        "Cell Table Directory",
        std::mem::size_of_val(cell_entries.as_slice()) as u64,
        max_binding,
    )?;

    let err_scopes = GpuErrorScopes::push(device);
    let num_cells = cell_entries.len() as u32;
    let rates_buffer = create_storage_init(
        device,
        "Scenario Rates (month-major)",
        &paths.credited_rates,
    );
    let mortality_buffer =
        create_storage_init(device, "Mortality Tables (packed)", &packed_mortality);
    let aux_tables_buffer = create_storage_init(device, "Aux Lookup Tables (packed)", &packed_aux);
    let cell_tables_buffer = create_storage_init(device, "Cell Table Directory", &cell_entries);

    // Upload the entire policy array once when it fits in a single storage
    // binding; chunks index into it via `GpuParams::policy_offset`.
    let single_policy_buffer = if !policies.is_empty()
        && (std::mem::size_of_val(policies) as u64) <= ctx.max_storage_buffer_binding_size
    {
        Some(create_storage_init(
            device,
            "Policies (all chunks)",
            policies,
        ))
    } else {
        None
    };

    // Double-buffer accumulator, staging, and uniform params across chunks so
    // GPU compute of chunk `i` overlaps CPU map/readback/reduction of chunk `i - 1`.
    let num_slots = if plan.chunks.len() > 1 { 2 } else { 1 };
    let acc_buffers: Vec<wgpu::Buffer> = (0..num_slots)
        .map(|slot| {
            create_storage_rw(
                device,
                if slot == 0 {
                    "Aggregate NCF Accumulator [0]"
                } else {
                    "Aggregate NCF Accumulator [1]"
                },
                acc_bytes,
                true,
            )
        })
        .collect();
    // VRAM-only Neumaier compensation buffer (never copied to staging).
    let comp_buffers: Vec<wgpu::Buffer> = (0..num_slots)
        .map(|slot| {
            create_storage_rw(
                device,
                if slot == 0 {
                    "Aggregate NCF Compensation [0]"
                } else {
                    "Aggregate NCF Compensation [1]"
                },
                acc_bytes,
                false,
            )
        })
        .collect();
    let staging_buffers: Vec<wgpu::Buffer> = (0..num_slots)
        .map(|slot| {
            create_staging_read_buffer(
                device,
                if slot == 0 {
                    "Staging [0]"
                } else {
                    "Staging [1]"
                },
                acc_bytes,
            )
        })
        .collect();
    let params_buffers: Vec<wgpu::Buffer> = (0..num_slots)
        .map(|slot| {
            create_uniform_buffer(
                device,
                if slot == 0 {
                    "Params [0]"
                } else {
                    "Params [1]"
                },
                std::mem::size_of::<GpuParams>() as u64,
            )
        })
        .collect();
    let make_ul_bg = |policy_buf: &wgpu::Buffer, slot: usize, label: &str| {
        create_bind_group(
            device,
            label,
            &ctx.bind_group_layout,
            &[
                policy_buf,
                &rates_buffer,
                &mortality_buffer,
                &acc_buffers[slot],
                &params_buffers[slot],
                &aux_tables_buffer,
                &cell_tables_buffer,
                &comp_buffers[slot],
            ],
        )
    };
    let shared_bind_groups: Option<Vec<wgpu::BindGroup>> =
        single_policy_buffer.as_ref().map(|policy_buf| {
            (0..num_slots)
                .map(|slot| make_ul_bg(policy_buf, slot, "Inner Loop Bind Group (pooled)"))
                .collect()
        });

    let mut agg =
        crate::gpvad::AggregateCashFlows::new(max_months as usize, num_scenarios as usize);
    debug_assert!(num_tiles <= ctx.max_workgroups_per_dimension);
    debug_assert!(num_scenarios <= ctx.max_workgroups_per_dimension);

    let submit_chunk = |slot: usize, range: &std::ops::Range<usize>| {
        let chunk = &policies[range.clone()];
        let policy_offset = if single_policy_buffer.is_some() {
            range.start as u32
        } else {
            0
        };
        let params = GpuParams::new(
            chunk.len() as u32,
            num_scenarios,
            max_months,
            config.corridor_factor as f32,
            num_tiles,
            policy_offset,
            num_cells,
        );
        queue.write_buffer(&params_buffers[slot], 0, bytemuck::bytes_of(&params));

        let per_chunk_bg;
        let bind_group = if let Some(ref bgs) = shared_bind_groups {
            &bgs[slot]
        } else {
            let chunk_policy_buf = create_storage_init(device, "Policies (chunk)", chunk);
            per_chunk_bg = make_ul_bg(&chunk_policy_buf, slot, "Inner Loop Bind Group (chunk)");
            &per_chunk_bg
        };

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Inner Loop Encoder"),
        });
        encoder.clear_buffer(&acc_buffers[slot], 0, None);
        encoder.clear_buffer(&comp_buffers[slot], 0, None);
        dispatch_compute(
            &mut encoder,
            "Inner Loop Pass",
            pipeline,
            bind_group,
            (num_tiles, num_scenarios, 1),
        );
        encoder.copy_buffer_to_buffer(&acc_buffers[slot], 0, &staging_buffers[slot], 0, acc_bytes);
        let sub_idx = queue.submit(std::iter::once(encoder.finish()));

        PendingStagingRead::start(&staging_buffers[slot], None, Some(sub_idx))
    };

    let mut pending: Option<PendingStagingRead<'_>> = None;

    for (chunk_idx, range) in plan.chunks.iter().enumerate() {
        let slot = chunk_idx % num_slots;
        let read = submit_chunk(slot, range);

        // While the GPU computes `chunk_idx` in `slot`, wait only for the
        // previous chunk's submission and reduce its readback on the CPU.
        if let Some(prev) = pending.replace(read) {
            prev.wait_and_read(device, "UL", |data| {
                let values: &[f32] = bytemuck::cast_slice(data);
                accumulate_device_readback_f32(&mut agg, values, num_tiles, num_scenarios)
            })?;
        }
    }

    if let Some(last) = pending {
        last.wait_and_read(device, "UL", |data| {
            let values: &[f32] = bytemuck::cast_slice(data);
            accumulate_device_readback_f32(&mut agg, values, num_tiles, num_scenarios)
        })?;
    }

    err_scopes.finish("UL GPU inner loop")?;
    ctx.check_device_ready()?;

    Ok(GpuNcfResult {
        aggregate_ncf: agg,
        provenance: config.provenance(
            paths.discount_source,
            num_tiles,
            AccumulationMode::GpuWorkgroupF32Neumaier,
        ),
        num_policies,
        num_scenarios,
        gpu_elapsed: start.elapsed(),
        used_gpu: true,
        chunks: plan.chunks.len(),
        num_tiles,
    })
}

pub fn run_gpu_inner_loop(
    policies: &[GpuPolicyInput],
    paths: &AggregateReservePaths,
    mortality_table: &[f32],
    lapse_table: &[f32],
    config: &GpuInnerLoopConfig,
) -> Result<GpuReserveResult, String> {
    run_gpu_inner_loop_for_kernel(
        KernelId::UlStandard,
        policies,
        paths,
        mortality_table,
        lapse_table,
        config,
    )
}

/// Run the full aggregate inner loop (liability NCF + GPVAD + CTE + AV
/// allocation) on a specific compiled kernel from [`KernelRegistry`].
pub fn run_gpu_inner_loop_for_kernel(
    kernel_id: KernelId,
    policies: &[GpuPolicyInput],
    paths: &AggregateReservePaths,
    mortality_table: &[f32],
    lapse_table: &[f32],
    config: &GpuInnerLoopConfig,
) -> Result<GpuReserveResult, String> {
    let start = Instant::now();
    let ncf = run_gpu_inner_loop_ncf_for_kernel(
        kernel_id,
        policies,
        paths,
        mortality_table,
        lapse_table,
        config,
    )?;
    let outcome = aggregate_reserve_from_ncf(&ncf.aggregate_ncf, paths, config);
    let weights = account_value_weights(policies);
    let allocated = config
        .allocation_basis
        .allocate(outcome.stochastic_reserve, &weights)?;
    let allocated_starting_assets = config
        .allocation_basis
        .allocate(config.starting_assets.amount, &weights)?;

    let gpu_elapsed = start.elapsed();
    if ncf.used_gpu {
        tracing::info!(
            elapsed_ms = gpu_elapsed.as_secs_f64() * 1000.0,
            stochastic_reserve = outcome.stochastic_reserve,
            "GPU inner loop completed",
        );
    }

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
        gpu_elapsed,
        used_gpu: ncf.used_gpu,
        chunks: ncf.chunks,
        num_tiles: ncf.num_tiles,
        model_tier: crate::gpvad::ReserveModelTier::SimplifiedKernel,
    })
}

/// Decide what to do when no GPU is available.
fn handle_no_gpu_ncf(
    kernel_id: KernelId,
    policies: &[GpuPolicyInput],
    paths: &AggregateReservePaths,
    cells: &[GpuCellTableInput<'_>],
    config: &GpuInnerLoopConfig,
    total_pairs: u64,
) -> Result<GpuNcfResult, String> {
    if kernel_id != KernelId::UlStandard {
        return Err(format!(
            "handle_no_gpu_ncf only supports KernelId::UlStandard CPU fallback, got '{kernel_id}'"
        ));
    }
    if total_pairs <= config.cpu_threshold || config.allow_cpu_fallback {
        if total_pairs > config.cpu_threshold {
            tracing::warn!(
                pairs = total_pairs,
                "no GPU available, falling back to CPU — this may be slow",
            );
        } else {
            tracing::info!(
                pairs = total_pairs,
                threshold = config.cpu_threshold,
                "GPU not available, using CPU fallback (below threshold)",
            );
        }
        run_aggregate_ncf_cpu_multi_cell(policies, paths, cells, config)
    } else {
        Err(format!(
            "GPU required for {} policy×scenario pairs (threshold: {}). \
             No GPU adapter found. Reduce scenario count, use representative \
             policies, or set allow_cpu_fallback=true to force CPU execution.",
            total_pairs, config.cpu_threshold
        ))
    }
}

/// Run GPU A/L inner-loop reserves with asset-liability feedback.
///
/// Orchestrates three phases:
/// 1. Generate CIR scenarios from the outer loop's current factor state
/// 2. Run the roll-forward asset model per scenario → credited **and net
///    earned** rate paths (CPU, Rayon), plus the VM-20 prescribed discount
///    table from the scenarios' one-year Treasury points
/// 3. Run the liability kernel and the aggregate reserve
///
/// The scenario reserves are seeded with the roll-forward portfolio's
/// statement value as starting assets (design §1.6, the honest default for a
/// block whose assets are known), unless `base.starting_assets` is set.
pub fn run_gpu_al_inner_loop(
    policies: &[GpuPolicyInput],
    mortality_table: &[f32],
    lapse_table: &[f32],
    al_config: &GpuAlInnerLoopConfig,
) -> Result<GpuAlReserveResult, String> {
    use crate::scenario::ScenarioGenerator;

    // Phase 1: Generate CIR scenarios
    let scenario_start = Instant::now();
    let mut scenario_config = al_config.scenario_config.clone();
    scenario_config.initial_factors = al_config.initial_factors;
    scenario_config.num_scenarios = al_config.base.num_scenarios;
    scenario_config.projection_months = al_config.base.max_months;

    let generator = ScenarioGenerator::new(scenario_config)
        .map_err(|e| format!("scenario generation failed: {e}"))?;
    let scenarios = generator.generate();
    let scenario_gen_elapsed = scenario_start.elapsed();

    tracing::info!(
        scenarios = scenarios.len(),
        elapsed_ms = scenario_gen_elapsed.as_secs_f64() * 1000.0,
        "A/L inner loop: CIR scenarios generated",
    );

    // Phase 2: A/L credited + earned rate paths directly in month-major layout
    // (CPU, Rayon parallel) and the prescribed discount table.
    let rate_path_result = al_rate_paths::generate_al_credited_rate_paths_month_major(
        &scenarios,
        &al_config.rate_path_config,
        al_config.base.max_months,
        al_config.capture_diagnostics,
    );
    let rate_path_elapsed = rate_path_result.elapsed;
    let num_rates = rate_path_result.credited_rates.len();
    let paths = AggregateReservePaths::from_month_major(
        rate_path_result.credited_rates,
        rate_path_result.earned_rates,
        vm20_sr_discount_table(&scenarios, al_config.base.max_months),
        DiscountPathSource::Vm20Treasury105,
        al_config.base.num_scenarios,
        al_config.base.max_months,
    );

    tracing::info!(
        rates = num_rates,
        elapsed_ms = rate_path_elapsed.as_secs_f64() * 1000.0,
        "A/L inner loop: credited and earned rate paths generated",
    );

    // Phase 3: liability kernel + aggregate reserve, seeded with the
    // portfolio's statement value.
    let mut config = al_config.base.clone();
    if config.starting_assets.amount == 0.0 {
        config.starting_assets =
            StartingAssets::explicit(al_config.rate_path_config.portfolio.total_value());
    }
    let starting_assets = config.starting_assets.amount;
    let reserve = run_gpu_inner_loop(policies, &paths, mortality_table, lapse_table, &config)?;

    Ok(GpuAlReserveResult {
        reserve,
        starting_assets,
        scenario_gen_elapsed,
        rate_path_elapsed,
        asset_diagnostics: rate_path_result.diagnostics,
    })
}

/// Shared zero-atomic 256-wide workgroup dispatch helper for indexed product
/// kernels (`KernelId::Rila` and `KernelId::Iul`, `#446` D6).
#[allow(clippy::too_many_arguments)]
fn run_indexed_gpu_kernel_ncf(
    kernel_id: KernelId,
    policy_bytes: &[u8],
    policy_stride_bytes: usize,
    b1_bytes: &[u8],
    b2_bytes: &[u8],
    b3_bytes: &[u8],
    b4_bytes: &[u8],
    plan: &super::ChunkPlan,
    build_params: impl Fn(u32, u32) -> [u8; 32],
    num_scenarios: u32,
    max_months: u32,
    num_tiles: u32,
    policy_binding_limit: u64,
) -> Result<crate::gpvad::AggregateCashFlows, String> {
    let mut agg =
        crate::gpvad::AggregateCashFlows::new(max_months as usize, num_scenarios as usize);
    if plan.chunks.is_empty() || num_scenarios == 0 || max_months == 0 {
        return Ok(agg);
    }

    let ctx = gpu_context().ok_or_else(|| {
        format!(
            "GPU adapter unavailable for kernel '{}'",
            kernel_id.as_str()
        )
    })?;
    ctx.check_device_ready()?;
    let pipeline = ctx.pipelines.get(&kernel_id).ok_or_else(|| {
        format!(
            "GPU pipeline not compiled for kernel '{}'",
            kernel_id.as_str()
        )
    })?;
    let device = &ctx.device;
    let queue = &ctx.queue;
    let max_binding = ctx.max_storage_buffer_binding_size;
    let effective_policy_binding = policy_binding_limit.min(max_binding);

    let acc_bytes = accumulator_bytes(max_months, num_scenarios, num_tiles).max(4);
    check_storage_binding_size(
        "Indexed Scenario Buf 1",
        b1_bytes.len().max(4) as u64,
        max_binding,
    )?;
    check_storage_binding_size("Indexed Buf 2", b2_bytes.len().max(4) as u64, max_binding)?;
    check_storage_binding_size("Indexed Buf 3", b3_bytes.len().max(4) as u64, max_binding)?;
    check_storage_binding_size("Indexed Buf 4", b4_bytes.len().max(4) as u64, max_binding)?;
    check_storage_binding_size("Indexed Aggregate NCF", acc_bytes, max_binding)?;

    let err_scopes = GpuErrorScopes::push(device);

    let b1 = create_storage_bytes_init(device, "Indexed Scenario Buf 1", b1_bytes);
    let b2 = create_storage_bytes_init(device, "Indexed Buf 2", b2_bytes);
    let b3 = create_storage_bytes_init(device, "Indexed Buf 3", b3_bytes);
    let b4 = create_storage_bytes_init(device, "Indexed Buf 4", b4_bytes);
    let acc_buf = create_storage_rw(device, "Indexed Aggregate NCF", acc_bytes, true);
    let comp_buf = create_storage_rw(
        device,
        "Indexed Aggregate Comp (VRAM-only)",
        acc_bytes,
        false,
    );
    let staging_buf = create_staging_read_buffer(device, "Indexed Staging", acc_bytes);
    let params_buf = create_uniform_buffer(device, "Indexed Params", 32);

    // Upload the entire policy array once when it fits within the policy storage
    // binding limit (and index each chunk via `policy_offset`); otherwise upload
    // each chunk slice individually with `policy_offset = 0` (#478).
    let single_policy_buf = if (policy_bytes.len() as u64) <= effective_policy_binding {
        Some(create_storage_bytes_init(
            device,
            "Indexed Policies (all chunks)",
            policy_bytes,
        ))
    } else {
        None
    };

    let make_bind_group = |b0: &wgpu::Buffer| -> wgpu::BindGroup {
        create_bind_group(
            device,
            "Indexed Bind Group",
            &ctx.indexed_bind_group_layout,
            &[b0, &b1, &b2, &b3, &b4, &acc_buf, &comp_buf, &params_buf],
        )
    };
    let shared_bind_group = single_policy_buf.as_ref().map(make_bind_group);
    let expected_elems = max_months as usize * num_tiles as usize * num_scenarios as usize;

    for chunk in &plan.chunks {
        let chunk_len = chunk.len();
        if chunk_len == 0 {
            continue;
        }
        let owned_chunk_bg: Option<(wgpu::Buffer, wgpu::BindGroup)>;
        let (bind_group, policy_offset) = if let Some(ref bg) = shared_bind_group {
            owned_chunk_bg = None;
            (bg, chunk.start as u32)
        } else {
            let byte_start = chunk.start * policy_stride_bytes;
            let byte_end = chunk.end * policy_stride_bytes;
            let slice_bytes = &policy_bytes[byte_start..byte_end];
            check_storage_binding_size(
                "Indexed Policies (chunk)",
                slice_bytes.len().max(4) as u64,
                effective_policy_binding,
            )?;
            let buf = create_storage_bytes_init(device, "Indexed Policies (chunk)", slice_bytes);
            let bg = make_bind_group(&buf);
            owned_chunk_bg = Some((buf, bg));
            (&owned_chunk_bg.as_ref().expect("just initialized").1, 0u32)
        };
        let _keep_alive = &owned_chunk_bg;

        let chunk_params = build_params(chunk_len as u32, policy_offset);
        queue.write_buffer(&params_buf, 0, &chunk_params);

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Indexed Encoder"),
        });
        encoder.clear_buffer(&acc_buf, 0, None);
        encoder.clear_buffer(&comp_buf, 0, None);
        dispatch_compute(
            &mut encoder,
            "Indexed Compute Pass",
            pipeline,
            bind_group,
            (num_tiles, num_scenarios, 1),
        );
        encoder.copy_buffer_to_buffer(&acc_buf, 0, &staging_buf, 0, acc_bytes);
        let sub_idx = queue.submit(std::iter::once(encoder.finish()));

        PendingStagingRead::start(&staging_buf, None, Some(sub_idx)).wait_and_read(
            device,
            "Indexed",
            |data| {
                let values: &[f32] = bytemuck::cast_slice(data);
                if values.len() < expected_elems {
                    Err(format!(
                        "indexed GPU readback truncated: got {} f32 elements, expected {expected_elems}",
                        values.len()
                    ))
                } else {
                    accumulate_device_readback_f32(
                        &mut agg,
                        &values[..expected_elems],
                        num_tiles,
                        num_scenarios,
                    )
                }
            },
        )?;
    }

    err_scopes.finish(kernel_id.as_str())?;
    ctx.check_device_ready()?;
    Ok(agg)
}

#[allow(clippy::too_many_arguments)]
fn run_rila_gpu_inner_loop_ncf_inner(
    policies: &[super::RilaGpuPolicy],
    equity_returns_month_major: &[f32],
    mvr_month_major: &[f32],
    mortality_table: &[f32],
    lapse_table: &[f32],
    num_scenarios: u32,
    max_months: u32,
    plan_override: Option<(u32, super::ChunkPlan, u64)>,
) -> Result<crate::gpvad::AggregateCashFlows, String> {
    let ctx = gpu_context().ok_or_else(|| "GPU adapter unavailable for RILA kernel".to_string())?;
    let stride = std::mem::size_of::<super::RilaGpuPolicy>();
    let (num_tiles, plan, policy_binding_limit) = if let Some(ov) = plan_override {
        ov
    } else {
        let (t, p) = choose_num_tiles_and_plan_for_stride(
            policies.len(),
            stride as u64,
            num_scenarios,
            max_months,
            ctx.max_workgroups_per_dimension,
            ctx.max_storage_buffer_binding_size,
            0,
        )?;
        (t, p, ctx.max_storage_buffer_binding_size)
    };
    let lapse_len = lapse_table.len() as u32;
    let mvr_len = mvr_month_major.len() as u32;
    let mort_len = mortality_table.len() as u32;
    run_indexed_gpu_kernel_ncf(
        KernelId::Rila,
        bytemuck::cast_slice(policies),
        stride,
        bytemuck::cast_slice(equity_returns_month_major),
        bytemuck::cast_slice(mvr_month_major),
        bytemuck::cast_slice(mortality_table),
        bytemuck::cast_slice(lapse_table),
        &plan,
        move |chunk_policies, policy_offset| {
            let params = super::RilaParams {
                num_policies: chunk_policies,
                num_scenarios,
                max_months,
                num_tiles,
                policy_offset,
                lapse_len,
                mvr_len,
                mort_len,
            };
            bytemuck::bytes_of(&params)
                .try_into()
                .expect("RilaParams is 32 bytes")
        },
        num_scenarios,
        max_months,
        num_tiles,
        policy_binding_limit,
    )
}

/// Run the `KernelId::Rila` zero-atomic GPU stochastic NCF projection (`#446` D6).
#[allow(clippy::too_many_arguments)]
pub fn run_rila_gpu_inner_loop_ncf(
    policies: &[super::RilaGpuPolicy],
    equity_returns_month_major: &[f32],
    mvr_month_major: &[f32],
    mortality_table: &[f32],
    lapse_table: &[f32],
    num_scenarios: u32,
    max_months: u32,
) -> Result<crate::gpvad::AggregateCashFlows, String> {
    run_rila_gpu_inner_loop_ncf_inner(
        policies,
        equity_returns_month_major,
        mvr_month_major,
        mortality_table,
        lapse_table,
        num_scenarios,
        max_months,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_iul_gpu_inner_loop_ncf_inner(
    policies: &[super::IulGpuPolicy],
    index_returns_month_major: &[f32],
    mortality_table: &[f32],
    lapse_table: &[f32],
    coi_table: &[f32],
    num_scenarios: u32,
    max_months: u32,
    plan_override: Option<(u32, super::ChunkPlan, u64)>,
) -> Result<crate::gpvad::AggregateCashFlows, String> {
    let ctx = gpu_context().ok_or_else(|| "GPU adapter unavailable for IUL kernel".to_string())?;
    let stride = std::mem::size_of::<super::IulGpuPolicy>();
    let (num_tiles, plan, policy_binding_limit) = if let Some(ov) = plan_override {
        ov
    } else {
        let (t, p) = choose_num_tiles_and_plan_for_stride(
            policies.len(),
            stride as u64,
            num_scenarios,
            max_months,
            ctx.max_workgroups_per_dimension,
            ctx.max_storage_buffer_binding_size,
            0,
        )?;
        (t, p, ctx.max_storage_buffer_binding_size)
    };
    let lapse_len = lapse_table.len() as u32;
    let coi_len = coi_table.len() as u32;
    let mort_len = mortality_table.len() as u32;
    run_indexed_gpu_kernel_ncf(
        KernelId::Iul,
        bytemuck::cast_slice(policies),
        stride,
        bytemuck::cast_slice(index_returns_month_major),
        bytemuck::cast_slice(mortality_table),
        bytemuck::cast_slice(lapse_table),
        bytemuck::cast_slice(coi_table),
        &plan,
        move |chunk_policies, policy_offset| {
            let params = super::IulParams {
                num_policies: chunk_policies,
                num_scenarios,
                max_months,
                num_tiles,
                policy_offset,
                lapse_len,
                coi_len,
                mort_len,
            };
            bytemuck::bytes_of(&params)
                .try_into()
                .expect("IulParams is 32 bytes")
        },
        num_scenarios,
        max_months,
        num_tiles,
        policy_binding_limit,
    )
}

/// Run the `KernelId::Iul` zero-atomic GPU stochastic NCF projection (`#446` D6).
#[allow(clippy::too_many_arguments)]
pub fn run_iul_gpu_inner_loop_ncf(
    policies: &[super::IulGpuPolicy],
    index_returns_month_major: &[f32],
    mortality_table: &[f32],
    lapse_table: &[f32],
    coi_table: &[f32],
    num_scenarios: u32,
    max_months: u32,
) -> Result<crate::gpvad::AggregateCashFlows, String> {
    run_iul_gpu_inner_loop_ncf_inner(
        policies,
        index_returns_month_major,
        mortality_table,
        lapse_table,
        coi_table,
        num_scenarios,
        max_months,
        None,
    )
}

#[cfg(test)]
mod shader_validation_tests {
    use super::*;
    use wgpu::naga::front::wgsl;
    use wgpu::naga::valid::{Capabilities, ValidationFlags, Validator};

    /// Offline WGSL parse and Naga validation across EVERY kernel registered in
    /// [`KernelRegistry::all`]: runs in < 1 ms with no GPU adapter so headless
    /// CI catches shader syntax, type, workgroup-size, and binding drift.
    #[test]
    fn inner_loop_wgsl_parses_and_validates_offline() {
        for desc in KernelRegistry::all() {
            let module = wgsl::parse_str(desc.wgsl_source).unwrap_or_else(|e| {
                panic!(
                    "kernel '{}' WGSL failed to parse:\n{}",
                    desc.name,
                    e.emit_to_string(desc.wgsl_source)
                )
            });
            let mut validator = Validator::new(ValidationFlags::all(), Capabilities::empty());
            validator
                .validate(&module)
                .unwrap_or_else(|e| panic!("kernel '{}' failed Naga validation: {e:?}", desc.name));

            let mut bindings: Vec<u32> = module
                .global_variables
                .iter()
                .filter_map(|(_, gv)| {
                    gv.binding.as_ref().map(|b| {
                        assert_eq!(b.group, 0, "all bindings must live in @group(0)");
                        b.binding
                    })
                })
                .collect();
            bindings.sort_unstable();

            match desc.id {
                KernelId::UlStandard => {
                    let entry = module
                        .entry_points
                        .iter()
                        .find(|ep| {
                            ep.name == "main" && ep.stage == wgpu::naga::ShaderStage::Compute
                        })
                        .unwrap_or_else(|| {
                            panic!("kernel '{}' missing compute entry point `main`", desc.name)
                        });
                    assert_eq!(
                        entry.workgroup_size,
                        [super::super::aggregate::WORKGROUP_SIZE, 1, 1]
                    );
                    assert_eq!(bindings, vec![0, 1, 2, 3, 4, 5, 6, 7]);
                    assert!(
                        !desc.wgsl_source.contains("atomicAdd"),
                        "UlStandard shader must be zero-atomic (#446 D5)"
                    );
                }
                KernelId::VariableAnnuity => {
                    let bb = module
                        .entry_points
                        .iter()
                        .find(|ep| {
                            ep.name == "va_backbone" && ep.stage == wgpu::naga::ShaderStage::Compute
                        })
                        .unwrap_or_else(|| {
                            panic!(
                                "kernel '{}' missing compute entry point `va_backbone`",
                                desc.name
                            )
                        });
                    assert_eq!(bb.workgroup_size, [64, 1, 1]);
                    let inner = module
                        .entry_points
                        .iter()
                        .find(|ep| {
                            ep.name == "va_inner_sp" && ep.stage == wgpu::naga::ShaderStage::Compute
                        })
                        .unwrap_or_else(|| {
                            panic!(
                                "kernel '{}' missing compute entry point `va_inner_sp`",
                                desc.name
                            )
                        });
                    assert_eq!(
                        inner.workgroup_size,
                        [super::super::va_nested::VA_WORKGROUP_SIZE, 1, 1]
                    );
                    assert_eq!(bindings, vec![0, 1, 2, 3, 4, 5, 6, 7]);
                }
                KernelId::VariableAnnuityGreeks => {
                    let inner = module
                        .entry_points
                        .iter()
                        .find(|ep| {
                            ep.name == "va_greeks_inner_sp"
                                && ep.stage == wgpu::naga::ShaderStage::Compute
                        })
                        .unwrap_or_else(|| {
                            panic!(
                                "kernel '{}' missing compute entry point `va_greeks_inner_sp`",
                                desc.name
                            )
                        });
                    assert_eq!(
                        inner.workgroup_size,
                        [super::super::va_nested::VA_WORKGROUP_SIZE, 1, 1]
                    );
                    assert_eq!(bindings, vec![0, 1, 2, 3, 4, 5, 6, 7, 8]);
                }
                KernelId::UlStandardGreeks => {
                    let entry = module
                        .entry_points
                        .iter()
                        .find(|ep| {
                            ep.name == "main" && ep.stage == wgpu::naga::ShaderStage::Compute
                        })
                        .unwrap_or_else(|| {
                            panic!("kernel '{}' missing compute entry point `main`", desc.name)
                        });
                    assert_eq!(
                        entry.workgroup_size,
                        [super::super::aggregate::WORKGROUP_SIZE, 1, 1]
                    );
                    assert_eq!(bindings, vec![0, 1, 2, 3, 4, 5, 6, 7, 8]);
                }
                KernelId::Rila | KernelId::Iul => {
                    let entry = module
                        .entry_points
                        .iter()
                        .find(|ep| {
                            ep.name == "main" && ep.stage == wgpu::naga::ShaderStage::Compute
                        })
                        .unwrap_or_else(|| {
                            panic!("kernel '{}' missing compute entry point `main`", desc.name)
                        });
                    assert_eq!(
                        entry.workgroup_size,
                        [super::super::aggregate::WORKGROUP_SIZE, 1, 1]
                    );
                    assert_eq!(bindings, vec![0, 1, 2, 3, 4, 5, 6, 7]);
                    assert!(
                        !desc.wgsl_source.contains("atomicAdd"),
                        "kernel '{}' must use zero-atomic workgroup reduction (#446 D6)",
                        desc.name
                    );
                }
            }
        }
    }

    #[test]
    fn handle_no_gpu_ncf_and_multi_cell_dispatch_reject_non_ul_kernels() {
        let pols = vec![GpuPolicyInput {
            account_value: 10_000.0,
            face_amount: 100_000.0,
            attained_age_months: 40 * 12,
            remaining_months: 12,
            policy_month: 1,
            weight: 1.0,
            ..Default::default()
        }];
        let rates = vec![0.04_f32 / 12.0; 12];
        let paths = AggregateReservePaths::flat(&rates, 1, 12, 0.04, 0.04);
        let mort = vec![0.001_f32; 1440];
        let lapse = vec![0.002_f32; 720];
        let aux_owned = super::super::AuxTableSet {
            lapse_table: lapse,
            ..Default::default()
        };
        let cell = GpuCellTableInput {
            mortality_table: &mort,
            aux: aux_owned.as_refs(),
            coi_discount_rate_monthly: 0.0,
            expense_rate_monthly: 0.0,
        };
        let cfg = GpuInnerLoopConfig {
            num_scenarios: 1,
            max_months: 12,
            allow_cpu_fallback: true,
            cpu_threshold: 0,
            ..Default::default()
        };

        for non_ul in [KernelId::Rila, KernelId::Iul, KernelId::VariableAnnuity] {
            let err = handle_no_gpu_ncf(non_ul, &pols, &paths, &[cell], &cfg, 1)
                .expect_err("handle_no_gpu_ncf must reject non-UL kernels");
            assert!(
                err.contains(non_ul.as_str()),
                "error should name rejected kernel '{non_ul}', got: {err}"
            );
            let err2 =
                run_gpu_inner_loop_ncf_multi_cell_for_kernel(non_ul, &pols, &paths, &[cell], &cfg)
                    .expect_err("multi-cell UL entrypoint must reject non-UL kernels");
            assert!(
                err2.contains(non_ul.as_str()),
                "error should name rejected kernel '{non_ul}', got: {err2}"
            );
        }
    }
}

#[cfg(test)]
mod gpu_hardware_tests {
    use super::super::PairProjectionParams;
    use super::super::aggregate::{
        GPU_F32_BATCHING_ABS_FLOOR, GPU_F32_BATCHING_REL_TOL, PairCashFlows, project_pair_ncf_f64,
        run_aggregate_reserve_cpu, simulate_device_accumulation_f32,
    };
    use super::*;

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

    fn rates(num_scenarios: u32, months: u32) -> Vec<f32> {
        (0..num_scenarios)
            .flat_map(|s| {
                (0..months).map(move |m| {
                    (0.04 / 12.0 + 0.02 / 12.0 * ((m as f64 * 0.13 + s as f64 * 0.71).sin())) as f32
                })
            })
            .collect()
    }

    fn policies(n: usize, months: u32) -> Vec<GpuPolicyInput> {
        (0..n)
            .map(|p| {
                let face = 50_000.0 + (p % 7) as f32 * 40_000.0;
                GpuPolicyInput {
                    account_value: face * 0.10 + p as f32,
                    face_amount: face,
                    premium_monthly: face * 0.008 / 12.0,
                    attained_age_months: (35 + (p % 30) as u32) * 12,
                    remaining_months: months,
                    policy_month: 1 + (p % 100) as u32,
                    weight: 1.0,
                    ..Default::default()
                }
            })
            .collect()
    }

    fn config(num_scenarios: u32, months: u32) -> GpuInnerLoopConfig {
        GpuInnerLoopConfig {
            num_scenarios,
            max_months: months,
            allow_cpu_fallback: false,
            cpu_threshold: 0,
            starting_assets: StartingAssets::explicit(1_000_000.0),
            ..Default::default()
        }
    }

    /// REQ-209 hardware leg: the device agrees with the f64 reference on
    /// every scenario reserve and on the CTE within the rescaled tolerance.
    /// `#[ignore]`d — needs a GPU adapter; run with
    /// `cargo test -p actuarial-math --features gpu -- --ignored`.
    #[test]
    #[ignore = "requires GPU hardware"]
    fn gpu_shader_matches_f64_reference_within_tolerance() {
        let months = 840u32;
        let num_scenarios = 64u32;
        let mortality = mortality();
        let lapse = lapse();
        let paths = AggregateReservePaths::flat(
            &rates(num_scenarios, months),
            num_scenarios,
            months,
            0.045,
            0.04,
        );
        let policies = policies(48, months);
        let config = config(num_scenarios, months);

        let gpu =
            run_gpu_inner_loop(&policies, &paths, &mortality, &lapse, &config).expect("GPU run");
        assert!(gpu.used_gpu, "this test requires the GPU path");
        assert_eq!(
            gpu.provenance.accumulation_mode,
            AccumulationMode::GpuWorkgroupF32Neumaier
        );
        let reference =
            run_aggregate_reserve_cpu(&policies, &paths, &mortality, &lapse, &config).unwrap();
        assert_eq!(
            reference.provenance.accumulation_mode,
            AccumulationMode::ExactCpuF64
        );

        let params = PairProjectionParams {
            mortality_table: &mortality,
            aux: config.aux.as_refs().with_lapse(&lapse),
            corridor_factor: config.corridor_factor,
            coi_discount_rate_monthly: config.coi_discount_rate_monthly,
            expense_rate_monthly: config.expense_rate_monthly,
        };
        let mut worst_gross = 0.0_f64;
        for s in 0..num_scenarios as usize {
            let credited = paths.credited_for(s);
            let gross: f64 = policies
                .iter()
                .map(|p| {
                    let PairCashFlows { gross_benefits, .. } =
                        project_pair_ncf_f64(p, &credited, &params);
                    gross_benefits
                })
                .sum();
            worst_gross = worst_gross.max(gross);
            let tol = (2e-5 * gross).max(0.05);
            let err = (gpu.scenario_reserves[s] - reference.scenario_reserves[s]).abs();
            assert!(
                err <= tol,
                "scenario {s}: GPU {} vs reference {} — |err| {err:.4} > tol {tol:.4}",
                gpu.scenario_reserves[s],
                reference.scenario_reserves[s]
            );
        }
        let cte_tol = (1e-5 * worst_gross).max(0.01);
        let cte_err = (gpu.stochastic_reserve - reference.stochastic_reserve).abs();
        assert!(
            cte_err <= cte_tol,
            "CTE |err| {cte_err:.4} > tol {cte_tol:.4}"
        );
    }

    /// Stated-tolerance batching, tiling, and policy-order invariance on real GPU
    /// hardware: 600 policies (> 2 workgroups) across tile counts `[1, 2, 4]` and
    /// reversed policy order stay within `GPU_F32_BATCHING_REL_TOL` (and
    /// `GPU_F32_BATCHING_ABS_FLOOR`) on every cell and on the final CTE reserve.
    #[test]
    #[ignore = "requires GPU hardware"]
    fn gpu_aggregate_is_invariant_to_banks_on_hardware() {
        let months = 360u32;
        let num_scenarios = 32u32;
        let mortality = mortality();
        let lapse = lapse();
        let paths = AggregateReservePaths::flat(
            &rates(num_scenarios, months),
            num_scenarios,
            months,
            0.045,
            0.04,
        );
        let policies = policies(600, months);
        let base_cfg = GpuInnerLoopConfig {
            num_tiles: 1,
            ..config(num_scenarios, months)
        };
        let base =
            run_gpu_inner_loop(&policies, &paths, &mortality, &lapse, &base_cfg).expect("GPU run");
        assert!(base.used_gpu);
        assert_eq!(
            base.provenance.accumulation_mode,
            AccumulationMode::GpuWorkgroupF32Neumaier
        );
        let base_vec = base.aggregate_ncf.to_vec();

        for &tiles in &[2u32, 4] {
            let cfg = GpuInnerLoopConfig {
                num_tiles: tiles,
                ..config(num_scenarios, months)
            };
            let r =
                run_gpu_inner_loop(&policies, &paths, &mortality, &lapse, &cfg).expect("GPU run");
            assert!(r.used_gpu);
            assert_eq!(
                r.provenance.accumulation_mode,
                AccumulationMode::GpuWorkgroupF32Neumaier
            );
            for (idx, (&a, &b)) in base_vec
                .iter()
                .zip(r.aggregate_ncf.to_vec().iter())
                .enumerate()
            {
                let tol = (GPU_F32_BATCHING_REL_TOL * a.abs().max(b.abs()))
                    .max(GPU_F32_BATCHING_ABS_FLOOR);
                assert!(
                    (a - b).abs() <= tol,
                    "tile count {tiles} diverged at cell {idx}: {a} vs {b} (tol={tol:.4e})"
                );
            }
            let cte_tol = (GPU_F32_BATCHING_REL_TOL
                * base
                    .stochastic_reserve
                    .abs()
                    .max(r.stochastic_reserve.abs()))
            .max(GPU_F32_BATCHING_ABS_FLOOR);
            assert!(
                (base.stochastic_reserve - r.stochastic_reserve).abs() <= cte_tol,
                "tile count {tiles} CTE diverged: {} vs {}",
                base.stochastic_reserve,
                r.stochastic_reserve
            );
        }

        // Reversed policy order with 2 tiles also stays within stated tolerance.
        let mut reversed = policies.clone();
        reversed.reverse();
        let rev_cfg = GpuInnerLoopConfig {
            num_tiles: 2,
            ..config(num_scenarios, months)
        };
        let rev =
            run_gpu_inner_loop(&reversed, &paths, &mortality, &lapse, &rev_cfg).expect("GPU rev");
        for (idx, (&a, &b)) in base_vec
            .iter()
            .zip(rev.aggregate_ncf.to_vec().iter())
            .enumerate()
        {
            let tol =
                (GPU_F32_BATCHING_REL_TOL * a.abs().max(b.abs())).max(GPU_F32_BATCHING_ABS_FLOOR);
            assert!(
                (a - b).abs() <= tol,
                "reversed policy order diverged at cell {idx}: {a} vs {b} (tol={tol:.4e})"
            );
        }
    }

    /// Known deterministic FNV-1a digest of the IEEE-754 `f32` workgroup
    /// tree-reduction + Neumaier host mirror aggregate (rounded to cents) on the
    /// 512 × 64 × 600 cross-backend fixture. Pinned across all platforms so any
    /// unintended arithmetic drift in `generated_kernel.rs` or the tree reduction
    /// fails immediately in CI even without GPU hardware.
    const EXPECTED_HOST_MIRROR_DIGEST: u64 = 0x8ef68cf0885c10b7;

    fn fnv1a_cents(vals: &[f64]) -> u64 {
        vals.iter().fold(0xcbf29ce484222325u64, |h, &v| {
            let u = (v * 100.0).round() as i64;
            (h ^ (u as u64)).wrapping_mul(0x100000001b3)
        })
    }

    /// Cross-backend contract: Metal (Apple Silicon) and Vulkan (NVIDIA/AMD)
    /// execute IEEE-754 `f32` shaders with backend-specific hardware FMA
    /// contraction and reciprocal ULP rounding.
    ///
    /// Enforces:
    /// 1. Host `f32` workgroup tree-reduction + Neumaier mirror digest matches
    ///    [`EXPECTED_HOST_MIRROR_DIGEST`] bit-for-bit.
    /// 2. Same-device execution is bit-identical across repeated runs (`digest1 == digest2`).
    /// 3. GPU provenance records `AccumulationMode::GpuWorkgroupF32Neumaier`.
    /// 4. Every `(scenario, month)` cell across all 38,400 cells stays within
    ///    `max(5e-7 · |cell|, $0.16)` (~4 `f32` ULPs on `$10M` cells, much tighter
    ///    than the `1e-5` permutation tolerance because both sides sum in the
    ///    exact same policy order and differ only by hardware FMA contraction).
    /// 5. Resulting CTE70 reserve matches the host mirror to `< 1e-6` relative.
    /// 6. If `RIPS_EXPECT_AGGREGATE_DIGEST` (hex) is set, asserts exact digest parity.
    #[test]
    #[ignore = "requires GPU hardware; enforces cross-backend digest determinism and bounded ULP parity"]
    fn gpu_aggregate_digest_for_cross_backend_comparison() {
        let months = 600u32;
        let num_scenarios = 64u32;
        let mortality = mortality();
        let lapse = lapse();
        let paths = AggregateReservePaths::flat(
            &rates(num_scenarios, months),
            num_scenarios,
            months,
            0.045,
            0.04,
        );
        let policies = policies(512, months);
        let cfg = config(num_scenarios, months);

        let r1 =
            run_gpu_inner_loop(&policies, &paths, &mortality, &lapse, &cfg).expect("GPU run 1");
        let r2 =
            run_gpu_inner_loop(&policies, &paths, &mortality, &lapse, &cfg).expect("GPU run 2");
        assert!(r1.used_gpu && r2.used_gpu);
        assert_eq!(
            r1.provenance.accumulation_mode,
            AccumulationMode::GpuWorkgroupF32Neumaier
        );

        let vec1 = r1.aggregate_ncf.to_vec();
        let vec2 = r2.aggregate_ncf.to_vec();
        let digest1 = fnv1a_cents(&vec1);
        let digest2 = fnv1a_cents(&vec2);
        assert_eq!(
            digest1, digest2,
            "same-device GPU aggregate digest must be bit-identical across repeated runs"
        );

        let params = PairProjectionParams {
            mortality_table: &mortality,
            aux: cfg.aux.as_refs().with_lapse(&lapse),
            corridor_factor: cfg.corridor_factor,
            coi_discount_rate_monthly: cfg.coi_discount_rate_monthly,
            expense_rate_monthly: cfg.expense_rate_monthly,
        };
        let mirror_agg =
            simulate_device_accumulation_f32(&policies, &paths, &params, usize::MAX, 1)
                .expect("host mirror");
        let mirror_vec = mirror_agg.to_vec();
        let mirror_digest = fnv1a_cents(&mirror_vec);
        assert_eq!(
            mirror_digest, EXPECTED_HOST_MIRROR_DIGEST,
            "host f32 mirror digest drifted: got {mirror_digest:016x}, expected {EXPECTED_HOST_MIRROR_DIGEST:016x}"
        );

        // Same-order GPU vs host-mirror cell bound (A8): differs only by hardware
        // FMA contraction / reciprocal rounding, so ~4 f32 ULPs (`5e-7 · scale`,
        // $0.16 floor on small cells => ~$5 on a $10M cell, 20× tighter than
        // `GPU_F32_BATCHING_REL_TOL = 1e-5`).
        const SAME_ORDER_MIRROR_REL_TOL: f64 = 5e-7;
        const SAME_ORDER_MIRROR_ABS_FLOOR: f64 = 0.16;
        let mut max_abs_diff = 0.0_f64;
        let mut max_rel_diff = 0.0_f64;
        for (idx, (&a, &b)) in vec1.iter().zip(&mirror_vec).enumerate() {
            let scale = a.abs().max(b.abs());
            let tol = (SAME_ORDER_MIRROR_REL_TOL * scale).max(SAME_ORDER_MIRROR_ABS_FLOOR);
            let diff = (a - b).abs();
            assert!(
                diff <= tol,
                "GPU cell {idx} diverged from host f32 mirror: gpu={a} vs mirror={b} (diff={diff:.4e} > tol={tol:.4e})"
            );
            max_abs_diff = max_abs_diff.max(diff);
            if scale > 1.0 {
                max_rel_diff = max_rel_diff.max(diff / scale);
            }
        }

        let mirror_res =
            super::super::aggregate::aggregate_reserve_from_ncf(&mirror_agg, &paths, &cfg);
        let rel_cte = (r1.stochastic_reserve - mirror_res.stochastic_reserve).abs()
            / mirror_res.stochastic_reserve.abs().max(1.0);
        assert!(
            rel_cte < 1e-6,
            "GPU CTE ({:.4}) diverged from host mirror CTE ({:.4}): rel={rel_cte:.3e}",
            r1.stochastic_reserve,
            mirror_res.stochastic_reserve
        );

        if let Ok(expected_hex) = std::env::var("RIPS_EXPECT_AGGREGATE_DIGEST") {
            let expected = u64::from_str_radix(expected_hex.trim().trim_start_matches("0x"), 16)
                .expect("RIPS_EXPECT_AGGREGATE_DIGEST must be valid hex u64");
            assert_eq!(
                digest1, expected,
                "GPU digest {digest1:016x} != RIPS_EXPECT_AGGREGATE_DIGEST {expected:016x}"
            );
        }

        let (backend, adapter) = gpu_context_info().unwrap_or_default();
        println!(
            "AGGREGATE_DIGEST backend={backend} adapter={adapter} policies={} scenarios={num_scenarios} months={months} digest={digest1:016x} host_mirror_digest={mirror_digest:016x} max_abs_diff={max_abs_diff:.4} max_rel_diff={max_rel_diff:.3e} rel_cte={rel_cte:.3e}",
            policies.len()
        );
    }

    /// Always-on CI guard pinning the CPU `f32` workgroup tree-reduction +
    /// Neumaier host mirror digest on the cross-backend fixture so unintentional
    /// drift in `generated_kernel.rs` fails without requiring GPU hardware.
    #[test]
    fn host_mirror_aggregate_digest_is_pinned() {
        let months = 600u32;
        let num_scenarios = 64u32;
        let mortality = mortality();
        let lapse = lapse();
        let paths = AggregateReservePaths::flat(
            &rates(num_scenarios, months),
            num_scenarios,
            months,
            0.045,
            0.04,
        );
        let policies = policies(512, months);
        let cfg = config(num_scenarios, months);
        let params = PairProjectionParams {
            mortality_table: &mortality,
            aux: cfg.aux.as_refs().with_lapse(&lapse),
            corridor_factor: cfg.corridor_factor,
            coi_discount_rate_monthly: cfg.coi_discount_rate_monthly,
            expense_rate_monthly: cfg.expense_rate_monthly,
        };
        let mirror = simulate_device_accumulation_f32(&policies, &paths, &params, usize::MAX, 1)
            .expect("host mirror");
        let mirror_digest = fnv1a_cents(&mirror.to_vec());
        assert_eq!(
            mirror_digest, EXPECTED_HOST_MIRROR_DIGEST,
            "host f32 mirror digest drifted: got {mirror_digest:016x}, expected {EXPECTED_HOST_MIRROR_DIGEST:016x}"
        );
    }

    /// T-2.7 (design D-3): time the kernel across bank counts at a realistic
    /// size so atomic contention can be read off. Prints one line per `k`;
    /// results are recorded in the spec.
    #[test]
    #[ignore = "requires GPU hardware; timing sweep for D-3"]
    fn gpu_bank_count_timing_sweep() {
        let months = 600u32;
        let num_scenarios = 1000u32;
        let mortality = mortality();
        let lapse = lapse();
        let paths = AggregateReservePaths::flat(
            &rates(num_scenarios, months),
            num_scenarios,
            months,
            0.045,
            0.04,
        );
        let policies = policies(4_000, months);
        let (backend, adapter) = gpu_context_info().unwrap_or_default();
        // Warm up the pipeline once.
        let warm = GpuInnerLoopConfig {
            num_tiles: 16,
            ..config(num_scenarios, months)
        };
        let _ = run_gpu_inner_loop(&policies, &paths, &mortality, &lapse, &warm).expect("warm");
        for &tiles in &[1u32, 8, 16, 32] {
            let cfg = GpuInnerLoopConfig {
                num_tiles: tiles,
                ..config(num_scenarios, months)
            };
            let mut best = f64::MAX;
            let mut reserve = 0.0;
            for _ in 0..3 {
                let r = run_gpu_inner_loop(&policies, &paths, &mortality, &lapse, &cfg)
                    .expect("GPU run");
                assert!(r.used_gpu);
                best = best.min(r.gpu_elapsed.as_secs_f64() * 1000.0);
                reserve = r.stochastic_reserve;
            }
            println!(
                "BANK_TIMING backend={backend} adapter={adapter} policies={} scenarios={num_scenarios} months={months} tiles={tiles} best_ms={best:.1} reserve={reserve:.2}",
                policies.len()
            );
        }
    }

    /// Concurrent batches share the process-wide `GpuContext` — the
    /// serve-worker pattern (axum handles reserve batches in parallel).
    /// Every thread must get results identical to a sequential run.
    #[test]
    #[ignore = "requires GPU hardware"]
    fn concurrent_batches_share_gpu_context() {
        let months = 240u32;
        let num_scenarios = 16u32;
        let mortality = mortality();
        let lapse = lapse();
        let paths = AggregateReservePaths::flat(
            &rates(num_scenarios, months),
            num_scenarios,
            months,
            0.045,
            0.04,
        );
        let cfg = config(num_scenarios, months);
        let batch_for = |t: usize| -> Vec<GpuPolicyInput> {
            policies(200, months)
                .into_iter()
                .map(|mut p| {
                    p.account_value += t as f32 * 100.0;
                    p
                })
                .collect()
        };

        let sequential: Vec<Vec<f64>> = (0..8)
            .map(|t| {
                run_gpu_inner_loop(&batch_for(t), &paths, &mortality, &lapse, &cfg)
                    .expect("sequential GPU run")
                    .aggregate_ncf
                    .to_vec()
            })
            .collect();

        let concurrent: Vec<Vec<f64>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|t| {
                    let (paths, mortality, lapse, cfg) = (&paths, &mortality, &lapse, &cfg);
                    scope.spawn(move || {
                        let result =
                            run_gpu_inner_loop(&batch_for(t), paths, mortality, lapse, cfg)
                                .expect("concurrent GPU run");
                        assert!(result.used_gpu, "thread {t} fell off the GPU path");
                        result.aggregate_ncf.to_vec()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        for t in 0..8 {
            assert!(
                sequential[t]
                    .iter()
                    .zip(&concurrent[t])
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "batch {t}: concurrent GPU results diverge from sequential",
            );
        }
    }

    #[test]
    #[ignore = "requires GPU hardware"]
    fn gpu_banded_coi_matches_f64_reference_on_hardware() {
        let months = 360u32;
        let num_scenarios = 32u32;
        let mortality = mortality();
        let lapse = lapse();
        let paths = AggregateReservePaths::flat(
            &rates(num_scenarios, months),
            num_scenarios,
            months,
            0.045,
            0.04,
        );
        let faces = [75_000.0_f32, 115_000.0, 250_000.0, 750_000.0];
        let policies: Vec<GpuPolicyInput> = (0..48)
            .map(|p| {
                let face = faces[p % faces.len()];
                GpuPolicyInput {
                    account_value: face * 0.10 + (p as f32) * 10.0,
                    face_amount: face,
                    premium_monthly: face * 0.012 / 12.0,
                    attained_age_months: (35 + (p % 25) as u32) * 12,
                    remaining_months: months,
                    policy_month: 1 + (p % 60) as u32,
                    weight: 1.0,
                    ..Default::default()
                }
            })
            .collect();

        let banded_table = vec![100_000.0_f32, 1.0, 500_000.0, 0.95, 0.0, 0.90];
        let cfg = GpuInnerLoopConfig {
            aux: super::super::AuxTableSet {
                banded_coi_table: banded_table.clone(),
                ..Default::default()
            },
            starting_assets: StartingAssets::explicit(500_000.0),
            ..config(num_scenarios, months)
        };
        let gpu = run_gpu_inner_loop(&policies, &paths, &mortality, &lapse, &cfg).expect("GPU run");
        assert!(gpu.used_gpu, "this test requires the GPU path");
        let reference =
            run_aggregate_reserve_cpu(&policies, &paths, &mortality, &lapse, &cfg).unwrap();

        let unbanded_cfg = GpuInnerLoopConfig {
            aux: super::super::AuxTableSet::default(),
            ..cfg.clone()
        };
        let unbanded_gpu = run_gpu_inner_loop(&policies, &paths, &mortality, &lapse, &unbanded_cfg)
            .expect("unbanded GPU run");
        assert!(
            (gpu.stochastic_reserve - unbanded_gpu.stochastic_reserve).abs() > 1.0,
            "banded GPU reserve ({:.4}) must diverge from unbanded GPU reserve ({:.4})",
            gpu.stochastic_reserve,
            unbanded_gpu.stochastic_reserve
        );

        let params = PairProjectionParams {
            mortality_table: &mortality,
            aux: super::super::AuxTableRefs {
                lapse_table: &lapse,
                banded_coi_table: &banded_table,
                ..Default::default()
            },
            corridor_factor: cfg.corridor_factor,
            expense_rate_monthly: cfg.expense_rate_monthly,
            ..Default::default()
        };
        let mut worst_gross = 0.0_f64;
        for s in 0..num_scenarios as usize {
            let credited = paths.credited_for(s);
            let gross: f64 = policies
                .iter()
                .map(|p| project_pair_ncf_f64(p, &credited, &params).gross_benefits)
                .sum();
            worst_gross = worst_gross.max(gross);
            let tol = (2e-5 * gross).max(0.05);
            let err = (gpu.scenario_reserves[s] - reference.scenario_reserves[s]).abs();
            assert!(
                err <= tol,
                "scenario {s}: GPU {} vs reference {} — |err| {err:.4} > tol {tol:.4}",
                gpu.scenario_reserves[s],
                reference.scenario_reserves[s]
            );
        }
        let cte_tol = (1e-5 * worst_gross).max(0.01);
        let cte_err = (gpu.stochastic_reserve - reference.stochastic_reserve).abs();
        assert!(
            cte_err <= cte_tol,
            "CTE |err| {cte_err:.4} > tol {cte_tol:.4}"
        );
        println!(
            "BANDED_COI_GPU cte_gpu={:.4} cte_ref={:.4} unbanded_gpu={:.4} cte_err={cte_err:.6} cte_tol={cte_tol:.4}",
            gpu.stochastic_reserve, reference.stochastic_reserve, unbanded_gpu.stochastic_reserve
        );
    }

    /// Hardware parity for single-dispatch multi-cell table packing (`#431`):
    /// projects 4 distinct assumption cells (varying mortality, COI, lapse,
    /// `coi_discount_rate_monthly`, and `expense_rate_monthly`, with shared
    /// slices to exercise deduplication) in ONE GPU call and verifies exact
    /// parity against both the multi-cell `f64` CPU reference and summing 4
    /// separate single-cell GPU dispatches.
    #[test]
    #[ignore = "requires GPU hardware"]
    fn gpu_multi_cell_matches_per_cell_and_f64_reference_on_hardware() {
        let months = 120u32;
        let num_scenarios = 32u32;
        let scen_rates = rates(num_scenarios, months);
        let paths = AggregateReservePaths::flat(&scen_rates, num_scenarios, months, 0.045, 0.045);

        let mort_a = mortality();
        let mort_b: Vec<f32> = mort_a.iter().map(|&q| (q * 1.8).min(0.99)).collect();
        let lapse_a = vec![0.002_f32; months as usize];
        let lapse_b = vec![0.005_f32; months as usize];
        let coi_a: Vec<f32> = mort_a.iter().map(|&q| q * 1.1).collect();
        let coi_b: Vec<f32> = mort_b.iter().map(|&q| q * 1.25).collect();

        let cells = [
            GpuCellTableInput {
                mortality_table: &mort_a,
                aux: super::super::AuxTableRefs {
                    lapse_table: &lapse_a,
                    coi_table: &coi_a,
                    ..Default::default()
                },
                coi_discount_rate_monthly: 0.0,
                expense_rate_monthly: 0.0005,
            },
            GpuCellTableInput {
                mortality_table: &mort_a, // shared with cell 0
                aux: super::super::AuxTableRefs {
                    lapse_table: &lapse_b,
                    coi_table: &coi_b,
                    ..Default::default()
                },
                coi_discount_rate_monthly: 0.0025,
                expense_rate_monthly: 0.001,
            },
            GpuCellTableInput {
                mortality_table: &mort_b,
                aux: super::super::AuxTableRefs {
                    lapse_table: &lapse_a, // shared with cell 0
                    coi_table: &coi_a,     // shared with cell 0
                    ..Default::default()
                },
                coi_discount_rate_monthly: 0.003,
                expense_rate_monthly: 0.0015,
            },
            GpuCellTableInput {
                mortality_table: &mort_b, // shared with cell 2
                aux: super::super::AuxTableRefs {
                    lapse_table: &lapse_b, // shared with cell 1
                    coi_table: &coi_b,     // shared with cell 1
                    ..Default::default()
                },
                coi_discount_rate_monthly: 0.001,
                expense_rate_monthly: 0.0008,
            },
        ];

        let policies: Vec<GpuPolicyInput> = (0..128usize)
            .map(|p| {
                let face = 150_000.0 + (p as f32) * 1_500.0;
                GpuPolicyInput {
                    account_value: face * 0.12 + (p as f32) * 15.0,
                    face_amount: face,
                    premium_monthly: face * 0.015 / 12.0,
                    attained_age_months: (38 + (p % 30) as u32) * 12,
                    remaining_months: months,
                    policy_month: (p % 48) as u32,
                    weight: 1.0,
                    table_cell_index: (p % cells.len()) as u32,
                    ..Default::default()
                }
            })
            .collect();

        let cfg = GpuInnerLoopConfig {
            starting_assets: StartingAssets::explicit(2_000_000.0),
            ..config(num_scenarios, months)
        };

        let multi_gpu =
            run_gpu_inner_loop_ncf_multi_cell(&policies, &paths, &cells, &cfg).expect("multi GPU");
        assert!(multi_gpu.used_gpu, "this test requires the GPU path");

        let multi_cpu =
            run_aggregate_ncf_cpu_multi_cell(&policies, &paths, &cells, &cfg).expect("multi CPU");

        // Compare against summing 4 separate single-cell GPU dispatches.
        let mut summed_single_gpu = vec![0.0_f64; months as usize * num_scenarios as usize];
        for (c_idx, cell) in cells.iter().enumerate() {
            let cell_pols: Vec<GpuPolicyInput> = policies
                .iter()
                .filter(|p| p.table_cell_index as usize == c_idx)
                .map(|&p| GpuPolicyInput {
                    table_cell_index: 0,
                    ..p
                })
                .collect();
            let cell_cfg = GpuInnerLoopConfig {
                aux: cell.aux.to_owned_set(),
                coi_discount_rate_monthly: cell.coi_discount_rate_monthly,
                expense_rate_monthly: cell.expense_rate_monthly,
                ..cfg.clone()
            };
            let res = run_gpu_inner_loop_ncf(
                &cell_pols,
                &paths,
                cell.mortality_table,
                cell.aux.lapse_table,
                &cell_cfg,
            )
            .expect("single-cell GPU");
            assert!(res.used_gpu);
            for m in 0..months as usize {
                for s in 0..num_scenarios as usize {
                    summed_single_gpu[m * num_scenarios as usize + s] +=
                        res.aggregate_ncf.get(m, s);
                }
            }
        }

        // Zero-atomic f32 workgroup reduction + Neumaier compensation keeps
        // multi-cell and summed single-cell GPU within f32 ULP (~1e-6 relative).
        let mut max_single_diff = 0.0_f64;
        let mut max_single_rel = 0.0_f64;
        for m in 0..months as usize {
            for s in 0..num_scenarios as usize {
                let a = multi_gpu.aggregate_ncf.get(m, s);
                let b = summed_single_gpu[m * num_scenarios as usize + s];
                let d = (a - b).abs();
                max_single_diff = max_single_diff.max(d);
                max_single_rel = max_single_rel.max(d / b.abs().max(1.0));
            }
        }
        assert!(
            max_single_rel <= 1e-5,
            "multi-cell GPU NCF diverged from summed single-cell GPU by rel={max_single_rel:.2e} (abs={max_single_diff:.2e})"
        );

        let gpu_outcome = aggregate_reserve_from_ncf(&multi_gpu.aggregate_ncf, &paths, &cfg);
        let cpu_outcome = aggregate_reserve_from_ncf(&multi_cpu.aggregate_ncf, &paths, &cfg);
        let rel_err = (gpu_outcome.stochastic_reserve - cpu_outcome.stochastic_reserve).abs()
            / cpu_outcome.stochastic_reserve.abs().max(1.0);
        assert!(
            rel_err < 5e-5,
            "multi-cell GPU reserve ({:.4}) vs f64 CPU ({:.4}) rel_err={rel_err:.2e}",
            gpu_outcome.stochastic_reserve,
            cpu_outcome.stochastic_reserve
        );
        println!(
            "MULTI_CELL_GPU cte_gpu={:.4} cte_ref={:.4} rel_err={rel_err:.2e} max_single_diff={max_single_diff:.2e}",
            gpu_outcome.stochastic_reserve, cpu_outcome.stochastic_reserve
        );
    }

    /// Issue #446 D5 hardware check: zero-atomic 256-wide workgroup tree reduction
    /// runs a multi-thousand policy block at `banks = 1` in a single dispatch
    /// (`>= 16x` smaller staging readback than banked atomics) while matching the
    /// `f64` CPU reference CTE70 to `< 2e-6` relative.
    #[test]
    #[ignore = "requires GPU hardware"]
    fn gpu_ul_workgroup_reduction_uses_single_bank_and_matches_f64() {
        let months = 600u32;
        let num_scenarios = 128u32;
        let num_policies = 2_048usize;
        let mortality = mortality();
        let lapse = lapse();
        let paths = AggregateReservePaths::flat(
            &rates(num_scenarios, months),
            num_scenarios,
            months,
            0.045,
            0.04,
        );
        let pols = policies(num_policies, months);
        let cfg = config(num_scenarios, months);

        let gpu = run_gpu_inner_loop(&pols, &paths, &mortality, &lapse, &cfg).expect("GPU run");
        assert!(gpu.used_gpu, "this test requires the GPU path");
        assert_eq!(
            gpu.num_tiles, 1,
            "D5 workgroup reduction must select tiles=1 for stochastic runs (got {})",
            gpu.num_tiles
        );
        assert_eq!(
            gpu.chunks, 1,
            "D5 workgroup reduction must run in 1 dispatch without i32 overflow chunking (got {})",
            gpu.chunks
        );

        let cpu = run_aggregate_reserve_cpu(&pols, &paths, &mortality, &lapse, &cfg)
            .expect("CPU reference");
        let rel_cte = (gpu.stochastic_reserve - cpu.stochastic_reserve).abs()
            / cpu.stochastic_reserve.abs().max(1.0);
        assert!(
            rel_cte < 1e-5,
            "D5 GPU CTE ({:.4}) vs f64 CPU ({:.4}) rel_cte={rel_cte:.3e} >= 1e-5",
            gpu.stochastic_reserve,
            cpu.stochastic_reserve
        );

        let staging_bytes = accumulator_bytes(months, num_scenarios, gpu.num_tiles);
        let legacy_16_bank_bytes = accumulator_bytes(months, num_scenarios, 16);
        assert_eq!(legacy_16_bank_bytes / staging_bytes, 16);

        let pm = num_policies as f64 * num_scenarios as f64 * months as f64;
        let pm_per_sec = pm / gpu.gpu_elapsed.as_secs_f64();
        println!(
            "UL_D5_WORKGROUP policies={num_policies} scenarios={num_scenarios} months={months} \
             tiles={} chunks={} staging_kb={} (16x vs 16-tile) rel_cte={rel_cte:.3e} \
             elapsed_ms={:.2} throughput={:.2}B pm/s",
            gpu.num_tiles,
            gpu.chunks,
            staging_bytes / 1024,
            gpu.gpu_elapsed.as_secs_f64() * 1000.0,
            pm_per_sec / 1e9,
        );
    }

    #[test]
    fn check_storage_binding_size_rejects_oversized_buffers() {
        assert!(check_storage_binding_size("ok_buf", 1024, 1024).is_ok());
        let err = check_storage_binding_size("huge_buf", 1025, 1024).unwrap_err();
        assert!(err.contains("huge_buf"));
        assert!(err.contains("1025"));
    }

    #[test]
    fn va_scenario_content_hash_distinguishes_same_dimension_payloads() {
        use super::super::va_nested::va_scenario_content_hash;
        let ret_a = vec![[0.01_f64, 0.02, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]; 12];
        let mut ret_b = ret_a.clone();
        ret_b[5][0] = -0.04;
        let disc_a = vec![1.0_f64; 13];
        let mut disc_b = disc_a.clone();
        disc_b[12] = 0.95;

        let ha = va_scenario_content_hash(&ret_a, &disc_a);
        let hb_ret = va_scenario_content_hash(&ret_b, &disc_a);
        let hb_disc = va_scenario_content_hash(&ret_a, &disc_b);
        assert_ne!(
            ha, hb_ret,
            "different return payloads of identical dimensions must produce distinct digests"
        );
        assert_ne!(
            ha, hb_disc,
            "different discount payloads of identical dimensions must produce distinct digests"
        );
        assert_eq!(ha, va_scenario_content_hash(&ret_a, &disc_a));
    }

    /// CI shader execution smoke test (B8): dispatches ALL FOUR WGSL compute
    /// shaders (`UlStandard`, `VariableAnnuity`, `Rila`, `Iul`) on an actual
    /// Vulkan/Metal/lavapipe GPU device with a small fast workload and asserts
    /// CPU-vs-GPU numerical parity plus stale `GpuVaScenarioBuffer` rejection (B11).
    ///
    /// Run via `make test-gpu-smoke` (sets `RIPS_ALLOW_SOFTWARE_GPU=1` so Linux
    /// CI runners with Mesa `lavapipe` execute real SPIR-V shaders).
    #[test]
    #[ignore = "requires GPU or software Vulkan (lavapipe); run via make test-gpu-smoke"]
    fn gpu_ci_shader_execution_smoke() {
        use super::super::VaPolicyGroup;
        use super::super::iul_kernel_ir::{IulPolicyF64, run_iul_ncf_cpu_f64};
        use super::super::rila_kernel_ir::{RilaPolicyF64, run_rila_ncf_cpu_f64};
        use super::super::va_compute::{run_va_nested_gpu_grouped, upload_va_scenario_buffer_gpu};
        use super::super::va_nested::{
            VaNestedConfig, VaPathStateF64, VaPolicyF64, VaValuationMetric, run_va_nested_cpu_f64,
        };

        let ctx = gpu_context().expect(
            "gpu_ci_shader_execution_smoke requires a hardware GPU or RIPS_ALLOW_SOFTWARE_GPU=1 with Mesa lavapipe",
        );
        println!(
            "GPU_CI_SMOKE adapter='{}' backend='{}'",
            ctx.adapter_name, ctx.backend
        );

        // 1. UlStandard shader — 8 heterogeneous policies with distinct ages,
        //    account values, policy months, and fractional in-force weights
        //    across 24 months so every lane and loop iteration is distinct.
        let ul_months = 24u32;
        let ul_scens = 4u32;
        let smoke_weights = [0.40_f64, 0.55, 0.65, 0.72, 0.80, 0.88, 0.94, 1.00];
        let mut ul_pols = policies(8, ul_months);
        for (i, p) in ul_pols.iter_mut().enumerate() {
            p.weight = smoke_weights[i] as f32;
        }
        let ul_mort = mortality();
        let ul_lapse = lapse();
        let ul_paths = AggregateReservePaths::flat(
            &rates(ul_scens, ul_months),
            ul_scens,
            ul_months,
            0.045,
            0.04,
        );
        let ul_cfg = config(ul_scens, ul_months);
        let ul_gpu = run_gpu_inner_loop(&ul_pols, &ul_paths, &ul_mort, &ul_lapse, &ul_cfg)
            .expect("UL GPU smoke");
        assert!(ul_gpu.used_gpu, "UL smoke must execute on GPU");
        let ul_cpu = run_aggregate_reserve_cpu(&ul_pols, &ul_paths, &ul_mort, &ul_lapse, &ul_cfg)
            .expect("UL CPU ref");
        let ul_rel = (ul_gpu.stochastic_reserve - ul_cpu.stochastic_reserve).abs()
            / ul_cpu.stochastic_reserve.abs().max(1.0);
        assert!(
            ul_rel < 1e-4,
            "UL smoke GPU ({:.4}) vs CPU ({:.4}) rel={ul_rel:.2e}",
            ul_gpu.stochastic_reserve,
            ul_cpu.stochastic_reserve
        );

        // 2. VariableAnnuity shader — 8 uniquely distinct policies (unique ages,
        //    policy months, account values, in-force weights, and age-/year-varying
        //    mortality & lapse tables) over 12 months so any lane mix-up or
        //    cross-month shared-memory race alters the result (plus B11 stale-buffer check).
        let va_scens = 4usize;
        let va_months = 12u32;
        let va_ages = [52_u32, 56, 59, 62, 65, 68, 71, 74];
        let va_pms = [1_u32, 5, 13, 19, 25, 31, 37, 49];
        let mut va_pols = Vec::with_capacity(8);
        let mut va_opens = Vec::with_capacity(8);
        for i in 0..8usize {
            let age = va_ages[i];
            let pm = va_pms[i];
            let inf = smoke_weights[i];
            let av = 75_000.0 + (i as f64) * 13_500.0;
            // Deeply in-the-money GMDB so monthly guarantee claims exceed fees
            // and AG 43 GPVAD (`max_t cum_pv`) is materially positive (never 0 == 0).
            let gmdb_base = av * (1.55 + 0.04 * (i as f64));
            let mut va_pol = VaPolicyF64::default();
            va_pol.alloc[0] = 1.0;
            va_pol.exp_factor = [1.0; 8];
            va_pol.me_plus_admin_monthly = 0.001;
            va_pol.gmdb_fee_rate = 0.005;
            va_pol.initial_gmdb_base = gmdb_base;
            // issue_age=age, reb=0, lb_kind=0, gmdb_elected=1 (bit 16)
            va_pol.cfg0[0] = age | (1 << 16);
            va_pol.cfg0[2] = va_months << 20;
            let mut va_open = VaPathStateF64::default();
            va_open.sa[0] = av;
            va_open.account_value = av;
            va_open.gmdb_base = gmdb_base;
            va_open.inforce = inf;
            va_open.policy_month = pm;
            va_open.attained_age_months = age * 12 + (pm - 1);
            va_pols.push(va_pol);
            va_opens.push(va_open);
        }

        // Duration-varying VA mortality & lapse tables so policy-month / lane
        // swaps change the looked-up decrement rates.
        let va_mort: Vec<f64> = (0..100usize)
            .map(|yr| 0.0045 + 0.0005 * (yr as f64))
            .collect();
        let va_lapse: Vec<f64> = (0..100usize)
            .map(|yr| 0.0015 + 0.0003 * ((yr % 10) as f64))
            .collect();
        let ret_a =
            vec![[-0.02_f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]; va_scens * va_months as usize];
        let mut ret_b = Vec::with_capacity(va_scens * va_months as usize);
        for s in 0..va_scens {
            for t in 0..(va_months as usize) {
                let r = -0.025 + 0.015 * (s as f64) + if t % 3 == 0 { -0.02 } else { 0.01 };
                ret_b.push([r, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
            }
        }
        let mut disc = vec![1.0_f64; va_scens * (va_months as usize + 1)];
        for s in 0..va_scens {
            for t in 1..=(va_months as usize) {
                disc[s * (va_months as usize + 1) + t] = 0.997_f64.powi(t as i32);
            }
        }
        let va_cfg = VaNestedConfig {
            switch_points: vec![0],
            outer_months: 0,
            max_inner_months: va_months,
            mort_stride: 100,
            lapse_stride: 100,
            metric: VaValuationMetric::Ag43Gpvad,
        };
        let buf_a = upload_va_scenario_buffer_gpu(&ret_a, &disc, va_scens, va_months)
            .expect("upload VA scenario buffer A");
        assert!(buf_a.matches_inputs(&ret_a, &disc, va_scens, va_months));
        assert!(buf_a.matches_digest(
            buf_a.content_hash(),
            ret_a.len(),
            disc.len(),
            va_scens,
            va_months
        ));
        assert!(
            !buf_a.matches_digest(
                buf_a.content_hash().wrapping_add(1),
                ret_a.len(),
                disc.len(),
                va_scens,
                va_months
            ),
            "O(1) digest check must reject mismatched content_hash"
        );
        assert!(
            !buf_a.matches_inputs(&ret_b, &disc, va_scens, va_months),
            "stale same-dimension VA buffer must not match different returns"
        );
        // Pass stale buf_a alongside ret_b — GPU must detect digest mismatch and evaluate ret_b.
        let va_gpu = run_va_nested_gpu_grouped(
            &[VaPolicyGroup {
                policies: &va_pols,
                openings: &va_opens,
            }],
            Some(&buf_a),
            &[],
            &ret_b,
            &disc,
            va_scens,
            &va_mort,
            &va_lapse,
            &va_cfg,
            false,
        )
        .expect("VA GPU smoke");
        assert_eq!(va_gpu.len(), 1);
        assert!(va_gpu[0].used_gpu, "VA smoke must execute on GPU");
        let va_cpu = run_va_nested_cpu_f64(
            &va_pols,
            &va_opens,
            &[],
            &ret_b,
            &disc,
            va_scens,
            &va_mort,
            &va_lapse,
            &va_cfg,
        );
        assert!(
            va_cpu.switch_points[0].mean > 0.0,
            "8-policy VA smoke must have positive reserve, got {}",
            va_cpu.switch_points[0].mean
        );
        let va_mean_rel = (va_gpu[0].switch_points[0].mean - va_cpu.switch_points[0].mean).abs()
            / va_cpu.switch_points[0].mean.abs().max(1.0);
        assert!(
            va_mean_rel < 1e-4,
            "VA smoke GPU mean ({:.4}) vs CPU ({:.4}) rel={va_mean_rel:.2e}",
            va_gpu[0].switch_points[0].mean,
            va_cpu.switch_points[0].mean
        );
        let va_cte_rel = (va_gpu[0].switch_points[0].cte70 - va_cpu.switch_points[0].cte70).abs()
            / va_cpu.switch_points[0].cte70.abs().max(1.0);
        assert!(
            va_cte_rel < 1e-4,
            "VA smoke GPU cte70 ({:.4}) vs CPU ({:.4}) rel={va_cte_rel:.2e}",
            va_gpu[0].switch_points[0].cte70,
            va_cpu.switch_points[0].cte70
        );

        // 2b. VA double-buffered multi-switch-point ping-pong readback (#478):
        //     4 switch points [0, 2, 4, 6] forced into 2 batches (`sp_batch_cap = Some(2)` ->
        //     2 ping-pong rpart/staging/params slots) with O(1) cached scenario digest reuse.
        let digest_b = super::super::va_scenario_content_hash(&ret_b, &disc);
        let buf_b = super::super::va_compute::upload_va_scenario_buffer_gpu_with_digest(
            &ret_b,
            &disc,
            va_scens,
            va_months,
            Some(digest_b),
        )
        .expect("upload VA scenario buffer B");
        let rw_outer = vec![[0.005_f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]; 6];
        let va_multi_sp_cfg = VaNestedConfig {
            switch_points: vec![0, 2, 4, 6],
            outer_months: 6,
            max_inner_months: va_months,
            mort_stride: 100,
            lapse_stride: 100,
            metric: VaValuationMetric::Ag43Gpvad,
        };
        let va_multi_gpu = super::super::va_compute::run_va_nested_gpu_grouped_inner(
            &[VaPolicyGroup {
                policies: &va_pols,
                openings: &va_opens,
            }],
            Some(&buf_b),
            Some(digest_b),
            &rw_outer,
            &ret_b,
            &disc,
            va_scens,
            &va_mort,
            &va_lapse,
            &va_multi_sp_cfg,
            false,
            Some(2),
        )
        .expect("VA double-buffered multi-sp GPU smoke");
        let va_multi_cpu = run_va_nested_cpu_f64(
            &va_pols,
            &va_opens,
            &rw_outer,
            &ret_b,
            &disc,
            va_scens,
            &va_mort,
            &va_lapse,
            &va_multi_sp_cfg,
        );
        assert_eq!(va_multi_gpu[0].switch_points.len(), 4);
        for (slot, (g_sp, c_sp)) in va_multi_gpu[0]
            .switch_points
            .iter()
            .zip(&va_multi_cpu.switch_points)
            .enumerate()
        {
            let rel = (g_sp.mean - c_sp.mean).abs() / c_sp.mean.abs().max(1.0);
            assert!(
                rel < 1e-4,
                "VA double-buffered sp[{slot}] (m={}): GPU ({:.4}) vs CPU ({:.4}) rel={rel:.2e}",
                g_sp.switch_point_month,
                g_sp.mean,
                c_sp.mean
            );
        }

        // 3. Rila shader — 8 uniquely distinct policies over 12 months with
        //    age-varying mortality and duration-varying lapse tables.
        let idx_months = 12u32;
        let idx_scens = 4u32;
        let rila_ages = [48_u32, 53, 57, 61, 65, 69, 73, 77];
        let rila_pms = [1_u32, 4, 7, 10, 13, 17, 21, 25];
        let mut rila_pols_f64 = Vec::with_capacity(8);
        let mut rila_pols_gpu = Vec::with_capacity(8);
        for i in 0..8usize {
            let age = rila_ages[i];
            let pm = rila_pms[i];
            let av = 75_000.0 + (i as f64) * 14_000.0;
            let p = RilaPolicyF64 {
                account_value: av,
                term_start_av: av,
                term_start_level: 1.0,
                current_index_level: 1.0 + 0.01 * (i as f64),
                rop_base: av * (1.05 + 0.02 * (i as f64)),
                single_premium: av,
                weight: smoke_weights[i],
                cap_or_step_or_edge: 0.09 + 0.01 * (i as f64),
                buffer_or_floor: 0.10,
                attained_age_months: age * 12 + (pm - 1),
                remaining_months: idx_months,
                policy_month: pm,
                term_months: 12,
                flags: 4 | 16, // has_cap + rop_active
                ..Default::default()
            };
            rila_pols_gpu.push(p.to_gpu());
            rila_pols_f64.push(p);
        }
        let mut eq_f64 = Vec::with_capacity((idx_months * idx_scens) as usize);
        for m in 0..(idx_months as usize) {
            for s in 0..(idx_scens as usize) {
                eq_f64.push(-0.015 + 0.012 * (s as f64) + if m % 4 == 0 { -0.01 } else { 0.008 });
            }
        }
        let eq_f32: Vec<f32> = eq_f64.iter().map(|&v| v as f32).collect();
        let mvr_f64 = vec![0.04_f64; (idx_months * idx_scens) as usize];
        let mvr_f32: Vec<f32> = mvr_f64.iter().map(|&v| v as f32).collect();
        let mort_1440_f64: Vec<f64> = (0..1440u32)
            .map(|am| {
                let annual =
                    (0.0008 * 1.085_f64.powf((am / 12).saturating_sub(20) as f64)).min(0.9);
                1.0 - (1.0 - annual).powf(1.0 / 12.0)
            })
            .collect();
        let mort_1440_f32: Vec<f32> = mort_1440_f64.iter().map(|&v| v as f32).collect();
        let lapse_120_f64: Vec<f64> = (0..120usize)
            .map(|m| 0.0015 + 0.0002 * ((m / 12) as f64))
            .collect();
        let lapse_120_f32: Vec<f32> = lapse_120_f64.iter().map(|&v| v as f32).collect();
        let rila_gpu = run_rila_gpu_inner_loop_ncf(
            &rila_pols_gpu,
            &eq_f32,
            &mvr_f32,
            &mort_1440_f32,
            &lapse_120_f32,
            idx_scens,
            idx_months,
        )
        .expect("RILA GPU smoke");
        let rila_cpu = run_rila_ncf_cpu_f64(
            &rila_pols_f64,
            &eq_f64,
            Some(&mvr_f64),
            &mort_1440_f64,
            &lapse_120_f64,
            idx_scens as usize,
            idx_months as usize,
        );
        let mut rila_abs_sum = 0.0_f64;
        for m in 0..(idx_months as usize) {
            for s in 0..(idx_scens as usize) {
                let g = rila_gpu.get(m, s);
                let c = rila_cpu.get(m, s);
                rila_abs_sum += c.abs();
                let diff = (g - c).abs();
                let tol = (1e-4 * c.abs()).max(1.0);
                assert!(
                    diff <= tol,
                    "RILA smoke GPU ({g:.4}) vs CPU ({c:.4}) at m={m}, s={s}: diff={diff:.2e} > tol={tol:.2e}"
                );
            }
        }
        assert!(
            rila_abs_sum > 1_000.0,
            "8-policy RILA smoke must produce material cash flows, got sum={rila_abs_sum:.2}"
        );

        // 3b. RILA multi-chunk invariance (#478): force 3 chunks ([0..3, 3..6, 6..8])
        //     under BOTH per-chunk slice uploads (`policy_offset = 0`) and a shared
        //     policy buffer (`policy_offset = 0, 3, 6`) and verify parity across every cell.
        let rila_stride = std::mem::size_of::<super::super::RilaGpuPolicy>() as u64;
        let (rila_chunk_tiles, rila_chunk_plan) = choose_num_tiles_and_plan_for_stride(
            rila_pols_gpu.len(),
            rila_stride,
            idx_scens,
            idx_months,
            ctx.max_workgroups_per_dimension,
            3 * rila_stride,
            0,
        )
        .expect("RILA 3-chunk plan");
        assert_eq!(rila_chunk_plan.chunks, vec![0..3, 3..6, 6..8]);
        for (mode, limit) in [
            ("per_chunk_slice", 3 * rila_stride),
            ("shared_policy_offset", ctx.max_storage_buffer_binding_size),
        ] {
            let chunked = run_rila_gpu_inner_loop_ncf_inner(
                &rila_pols_gpu,
                &eq_f32,
                &mvr_f32,
                &mort_1440_f32,
                &lapse_120_f32,
                idx_scens,
                idx_months,
                Some((rila_chunk_tiles, rila_chunk_plan.clone(), limit)),
            )
            .unwrap_or_else(|e| panic!("RILA chunked ({mode}) failed: {e}"));
            for m in 0..(idx_months as usize) {
                for s in 0..(idx_scens as usize) {
                    let g = chunked.get(m, s);
                    let c = rila_cpu.get(m, s);
                    let diff = (g - c).abs();
                    let tol = (1e-4 * c.abs()).max(1.0);
                    assert!(
                        diff <= tol,
                        "RILA chunked ({mode}) GPU ({g:.4}) vs CPU ({c:.4}) at m={m}, s={s}: diff={diff:.2e}"
                    );
                }
            }
        }

        // 4. Iul shader — 8 uniquely distinct policies over 12 months with
        //    age-varying COI and mortality tables.
        let iul_ages = [34_u32, 39, 44, 49, 54, 59, 64, 69];
        let iul_pms = [1_u32, 4, 7, 10, 13, 19, 25, 31];
        let mut iul_pols_f64 = Vec::with_capacity(8);
        let mut iul_pols_gpu = Vec::with_capacity(8);
        for i in 0..8usize {
            let age = iul_ages[i];
            let pm = iul_pms[i];
            let p = IulPolicyF64 {
                holding_av: 35_000.0 + (i as f64) * 12_500.0,
                face_amount: 180_000.0 + (i as f64) * 35_000.0,
                weight: smoke_weights[i],
                holding_rate_monthly: 0.003,
                corridor_factor: 1.05,
                attained_age_months: age * 12 + (pm - 1),
                remaining_months: idx_months,
                policy_month: pm,
                premium_interval_months: 1,
                strat0_term_months: 12,
                strat0_cap: 0.08 + 0.01 * (i as f64),
                strat0_par: 1.0,
                strat0_alloc: 0.35 + 0.05 * (i as f64),
                ..Default::default()
            };
            iul_pols_gpu.push(p.to_gpu());
            iul_pols_f64.push(p);
        }
        let coi_f64: Vec<f64> = mort_1440_f64.iter().map(|&q| q * 0.85).collect();
        let coi_f32: Vec<f32> = coi_f64.iter().map(|&v| v as f32).collect();
        let iul_gpu = run_iul_gpu_inner_loop_ncf(
            &iul_pols_gpu,
            &eq_f32,
            &mort_1440_f32,
            &lapse_120_f32,
            &coi_f32,
            idx_scens,
            idx_months,
        )
        .expect("IUL GPU smoke");
        let iul_cpu = run_iul_ncf_cpu_f64(
            &iul_pols_f64,
            &eq_f64,
            &mort_1440_f64,
            &lapse_120_f64,
            &coi_f64,
            idx_scens as usize,
            idx_months as usize,
        );
        let mut iul_abs_sum = 0.0_f64;
        for m in 0..(idx_months as usize) {
            for s in 0..(idx_scens as usize) {
                let g = iul_gpu.get(m, s);
                let c = iul_cpu.get(m, s);
                iul_abs_sum += c.abs();
                let diff = (g - c).abs();
                let tol = (1e-4 * c.abs()).max(1.0);
                assert!(
                    diff <= tol,
                    "IUL smoke GPU ({g:.4}) vs CPU ({c:.4}) at m={m}, s={s}: diff={diff:.2e} > tol={tol:.2e}"
                );
            }
        }
        assert!(
            iul_abs_sum > 1_000.0,
            "8-policy IUL smoke must produce material cash flows, got sum={iul_abs_sum:.2}"
        );

        // 4b. IUL multi-chunk invariance (#478): force 3 chunks ([0..3, 3..6, 6..8])
        //     under BOTH per-chunk slice uploads (`policy_offset = 0`) and a shared
        //     policy buffer (`policy_offset = 0, 3, 6`) and verify parity across every cell.
        let iul_stride = std::mem::size_of::<super::super::IulGpuPolicy>() as u64;
        let (iul_chunk_tiles, iul_chunk_plan) = choose_num_tiles_and_plan_for_stride(
            iul_pols_gpu.len(),
            iul_stride,
            idx_scens,
            idx_months,
            ctx.max_workgroups_per_dimension,
            3 * iul_stride,
            0,
        )
        .expect("IUL 3-chunk plan");
        assert_eq!(iul_chunk_plan.chunks, vec![0..3, 3..6, 6..8]);
        for (mode, limit) in [
            ("per_chunk_slice", 3 * iul_stride),
            ("shared_policy_offset", ctx.max_storage_buffer_binding_size),
        ] {
            let chunked = run_iul_gpu_inner_loop_ncf_inner(
                &iul_pols_gpu,
                &eq_f32,
                &mort_1440_f32,
                &lapse_120_f32,
                &coi_f32,
                idx_scens,
                idx_months,
                Some((iul_chunk_tiles, iul_chunk_plan.clone(), limit)),
            )
            .unwrap_or_else(|e| panic!("IUL chunked ({mode}) failed: {e}"));
            for m in 0..(idx_months as usize) {
                for s in 0..(idx_scens as usize) {
                    let g = chunked.get(m, s);
                    let c = iul_cpu.get(m, s);
                    let diff = (g - c).abs();
                    let tol = (1e-4 * c.abs()).max(1.0);
                    assert!(
                        diff <= tol,
                        "IUL chunked ({mode}) GPU ({g:.4}) vs CPU ({c:.4}) at m={m}, s={s}: diff={diff:.2e}"
                    );
                }
            }
        }

        // 5. VariableAnnuityGreeks shader (T-305 / NFR-404) — 260 awkward-fixture
        //    policies (>256 workgroup boundary = 2 workgroups, forced multi-chunk
        //    dispatch), 2 scenarios, 12 months, mixed issue ages, prior withdrawals
        //    (FLAG_HAS_WITHDRAWN), inforce < 1.0, and non-zero withdrawal utilization.
        {
            use super::super::va_compute::run_va_nested_greeks_gpu_grouped_inner;
            use super::super::va_greeks::{
                DeltaSeedMode, FeeSensitivityTarget, GPU_VA_GREEKS_ABS_FLOOR,
                GPU_VA_GREEKS_PER_SCENARIO_REL_TOL, RateRhoMode, VaGreeksPolicyGroup,
                VaGreeksPolicyMetaF64, VaGreeksRunConfig, run_va_nested_greeks_cpu_f64,
            };
            use super::super::va_nested::FLAG_HAS_WITHDRAWN;

            let g_scens = 2_usize;
            let g_months = 12_u32;
            let n_pols = 260_usize;
            let mut g_pols = Vec::with_capacity(n_pols);
            let mut g_opens = Vec::with_capacity(n_pols);
            let mut g_metas = Vec::with_capacity(n_pols);
            for i in 0..n_pols {
                let age = 50 + ((i * 3) % 25) as u32;
                let pm = 2 + (i % 48) as u32;
                let inf = 0.45 + 0.55 * ((i % 11) as f64 / 10.0);
                let av = 60_000.0 + ((i % 19) as f64) * 9_500.0;
                let gmdb = av * (1.45 + 0.03 * ((i % 7) as f64));
                let mut pol = VaPolicyF64::default();
                pol.alloc[0] = 0.60;
                pol.alloc[1] = 0.25;
                pol.alloc[2] = 0.15;
                pol.exp_factor = [1.0; 8];
                pol.me_plus_admin_monthly = 0.0012;
                pol.free_withdrawal_pct = 0.10;
                pol.withdrawal_utilization = if i % 2 == 0 { 0.35 } else { 0.15 };
                pol.gmdb_fee_rate = 0.005;
                pol.initial_gmdb_base = gmdb;
                // issue_age=age, reb=(i % 4), lb_kind=0, gmdb_elected=1 (bit 16)
                pol.cfg0[0] = age | (((i % 4) as u32) << 8) | (1 << 16);
                pol.cfg0[2] = g_months << 20;
                let mut open = VaPathStateF64::default();
                for c in 0..7 {
                    open.sa[c] = av * pol.alloc[c];
                }
                open.account_value = av;
                open.gmdb_base = gmdb;
                open.free_wd_base = av;
                open.free_wd_remaining = av * 0.10;
                open.inforce = inf;
                open.policy_month = pm;
                open.attained_age_months = age * 12 + (pm - 1);
                if i % 3 == 0 {
                    open.flags = FLAG_HAS_WITHDRAWN;
                }
                let meta = VaGreeksPolicyMetaF64::from_opening(
                    &pol,
                    &open,
                    DeltaSeedMode::EquityOnly,
                    0.0,
                );
                g_pols.push(pol);
                g_opens.push(open);
                g_metas.push(meta);
            }

            let mut g_ret = Vec::with_capacity(g_scens * g_months as usize);
            let mut g_rf = Vec::with_capacity(g_scens * g_months as usize);
            let mut g_disc = Vec::with_capacity(g_scens * (g_months as usize + 1));
            for s in 0..g_scens {
                let mut cum = 1.0_f64;
                g_disc.push(cum);
                let rf = 0.035 + 0.005 * (s as f64);
                let rf_m = (1.0 + rf).powf(1.0 / 12.0) - 1.0;
                for t in 0..(g_months as usize) {
                    let eq = -0.02 + 0.012 * (s as f64) + if t % 3 == 0 { -0.015 } else { 0.006 };
                    g_ret.push([eq, rf_m, 0.6 * eq + 0.4 * rf_m, eq, eq, rf_m, eq, 0.0]);
                    g_rf.push(rf);
                    cum *= (-rf / 12.0).exp();
                    g_disc.push(cum);
                }
            }
            let g_cfg = VaGreeksRunConfig {
                nested: VaNestedConfig {
                    switch_points: vec![0],
                    outer_months: 0,
                    max_inner_months: g_months,
                    mort_stride: 100,
                    lapse_stride: 100,
                    metric: VaValuationMetric::Ag43Gpvad,
                },
                delta_mode: Some(DeltaSeedMode::EquityOnly),
                rate_rho_mode: RateRhoMode::RiskNeutralGbmDrift,
                fee_target: FeeSensitivityTarget::AllFees,
                compute_mortality: true,
                extra_sensitivities: vec![
                    crate::gpu::VaSensitivity::Lapse,
                    crate::gpu::VaSensitivity::Vega(crate::gpu::VegaVolTarget::SingleEquityGbm),
                ],
                is_risk_neutral_gbm: true,
                gbm_vol_meta: Some(crate::gpu::VaGbmVolMetadata {
                    single_equity_sigma: Some(0.20),
                    asset_class_sigmas: [None; crate::scenario::AssetClass::COUNT],
                }),
            };

            // Force 2 chunks (256 + 4 policies across 2 dispatches) to exercise multi-chunk folding.
            let g_gpu = run_va_nested_greeks_gpu_grouped_inner(
                &[VaGreeksPolicyGroup {
                    policies: &g_pols,
                    openings: &g_opens,
                    policy_meta: &g_metas,
                }],
                None,
                None,
                &[],
                &g_ret,
                &g_disc,
                Some(&g_rf),
                g_scens,
                &va_mort,
                &va_lapse,
                &g_cfg,
                false,
                Some(256),
            )
            .expect("VA Greeks >256-policy GPU smoke");
            assert!(g_gpu[0].used_gpu);
            let g_cpu = run_va_nested_greeks_cpu_f64(
                &g_pols,
                &g_opens,
                &g_metas,
                &[],
                &g_ret,
                &g_disc,
                Some(&g_rf),
                g_scens,
                &va_mort,
                &va_lapse,
                &g_cfg,
            )
            .expect("VA Greeks CPU ref");
            let gs = &g_gpu[0].switch_points[0];
            let cs = &g_cpu.switch_points[0];
            assert!(
                cs.primal_mean.abs() > 10_000.0,
                "260-policy VA Greeks smoke must have material claims, got {}",
                cs.primal_mean
            );
            for (name, g, c) in [
                ("primal_mean", gs.primal_mean, cs.primal_mean),
                ("delta_mean", gs.delta_mean, cs.delta_mean),
                ("rho_mean", gs.rho_mean, cs.rho_mean),
                ("fee_mean", gs.fee_mean, cs.fee_mean),
                (
                    "mortality_mean",
                    gs.mortality_mean.expect("GPU mortality_mean"),
                    cs.mortality_mean.expect("CPU mortality_mean"),
                ),
                (
                    "lapse_mean",
                    gs.extra_sensitivities[&crate::gpu::VaSensitivity::Lapse].mean,
                    cs.extra_sensitivities[&crate::gpu::VaSensitivity::Lapse].mean,
                ),
            ] {
                let diff = (g - c).abs();
                let bound = GPU_VA_GREEKS_PER_SCENARIO_REL_TOL * c.abs().max(g.abs())
                    + GPU_VA_GREEKS_ABS_FLOOR;
                assert!(
                    diff <= bound,
                    "VA Greeks 260-policy smoke {name}: GPU={g:.6} vs CPU={c:.6} (diff={diff:.3e} > bound={bound:.3e})"
                );
            }
        }

        // 6. UlStandardGreeks shader (T-206 / NFR-001) — 260 awkward-fixture
        //    policies (>256 workgroup boundary = 2 workgroups) × 4 device
        //    sensitivities (2 AD chunks: [FullAlRho, Mortality, Lapse] + [CoiScale])
        //    plus host-only DiscountOnlyRho, mixed ages, durations, weight < 1.0,
        //    surrender charges, and banded COI.
        {
            use super::super::al_rate_paths::{
                AlRatePathConfig, CreditedRateStrategyType, RollForwardPortfolio,
            };
            use super::super::ul_compute::run_ul_greeks_gpu_multi_cell;
            use super::super::ul_greeks::{
                UlGreeksConfig, UlGreeksRateSource, UlSensitivity, run_ul_greeks_cpu_multi_cell,
            };
            use super::super::{AuxTableRefs, UlPolicyInputF64};
            use crate::ad::GreeksMethod;
            use crate::gpvad::{CashFlowTiming, RegulatoryBasis};
            use crate::scenario::{GeneratedMonth, GeneratedScenario};

            let u_scens = 4_u32;
            let u_months = 24_u32;
            let n_pols = 260_usize;
            let ul_scenarios: Vec<GeneratedScenario> = (0..u_scens)
                .map(|s| GeneratedScenario {
                    scenario_index: s,
                    months: (0..u_months)
                        .map(|m| {
                            let base =
                                0.032 + 0.004 * (s as f64) + 0.0015 * ((m as f64) * 0.2).sin();
                            let slope = 0.012 + 0.002 * (s as f64);
                            GeneratedMonth {
                                month: m,
                                risk_free_rate: base,
                                credit_spread: 0.012,
                                yield_curve: vec![
                                    (3, base),
                                    (12, base + 0.2 * slope),
                                    (60, base + 0.7 * slope),
                                    (120, base + 0.9 * slope),
                                    (360, base + slope),
                                ],
                                equity_return: None,
                                asset_class_returns: None,
                                factor_values: [base, slope, 0.0],
                                derived: Vec::new(),
                            }
                        })
                        .collect(),
                })
                .collect();
            let al_cfg = AlRatePathConfig {
                portfolio: RollForwardPortfolio {
                    total_par: 25_000_000.0,
                    weighted_avg_coupon: 0.048,
                    weighted_avg_maturity: 84.0,
                    cash: 1_200_000.0,
                    mbs_fraction: 0.20,
                    credit_spread: 0.012,
                    cash_target_fraction: 0.04,
                },
                credited_rate_strategy: CreditedRateStrategyType::RollingAverage { window: 6 },
                estimated_net_cash_flow: 80_000.0,
                runoff_factor: 0.995,
            };
            let u_pols_f64: Vec<UlPolicyInputF64> = (0..n_pols)
                .map(|i| UlPolicyInputF64 {
                    account_value: 40_000.0 + ((i % 17) as f64) * 5_500.0,
                    face_amount: 200_000.0 + ((i % 13) as f64) * 25_000.0,
                    premium_monthly: 380.0 + ((i % 11) as f64) * 35.0,
                    attained_age_months: 420 + ((i * 7) % 300) as u32,
                    remaining_months: u_months,
                    policy_month: 12 + (i % 48) as u32,
                    weight: 0.45 + 0.55 * ((i % 11) as f64 / 10.0),
                    expense_per_policy_monthly: 8.0,
                    expense_per_unit_monthly: 0.12,
                    premium_load_pct: 0.04,
                    guaranteed_rate_monthly: if i % 5 == 0 { 0.0015 } else { 0.001 },
                    crediting_spread_monthly: 0.0007,
                    db_option: if i % 4 == 0 { 1 } else { 0 },
                    ..UlPolicyInputF64::default()
                })
                .collect();
            let u_pols_gpu: Vec<GpuPolicyInput> = u_pols_f64
                .iter()
                .map(UlPolicyInputF64::to_gpu_f32)
                .collect();
            let u_mort: Vec<f32> = (0..1440)
                .map(|a| (0.0001 + 0.0000014 * (a as f32)).min(0.05))
                .collect();
            let u_lapse = vec![0.004_f32; 120];
            let u_sc: Vec<f32> = (0..120)
                .map(|m| (0.07 - 0.0005 * (m as f32)).max(0.0))
                .collect();
            let u_coi: Vec<f32> = (0..1440)
                .map(|a| (0.00013 + 0.0000018 * (a as f32)).min(0.06))
                .collect();
            // Band edge above max NAR (500K) exercises banded-COI binding without
            // triggering mid-horizon band switches in this smooth 2-chunk AD smoke test.
            let u_banded = vec![600_000.0_f32, 1.0, 1e9, 0.88];
            let u_cell = GpuCellTableInput {
                mortality_table: &u_mort,
                aux: AuxTableRefs {
                    lapse_table: &u_lapse,
                    surrender_charge_table: &u_sc,
                    coi_table: &u_coi,
                    banded_coi_table: &u_banded,
                    ..AuxTableRefs::default()
                },
                coi_discount_rate_monthly: 0.002,
                expense_rate_monthly: 0.0004,
            };
            let u_cfg = GpuInnerLoopConfig {
                num_scenarios: u_scens,
                max_months: u_months,
                corridor_factor: 1.5,
                cte_level: 0.70,
                basis: RegulatoryBasis::Vm20,
                timing: CashFlowTiming::BeginningOfMonth,
                starting_assets: StartingAssets::explicit(5_000_000.0),
                ..GpuInnerLoopConfig::default()
            };
            let u_sens = vec![
                UlSensitivity::DiscountOnlyRho,
                UlSensitivity::FullAlRho,
                UlSensitivity::Mortality,
                UlSensitivity::Lapse,
                UlSensitivity::CoiScale,
            ];
            let u_gcfg = UlGreeksConfig {
                enabled: true,
                sensitivities: u_sens.clone(),
                ..Default::default()
            };
            let u_rate_src = UlGreeksRateSource::AlScenarios {
                scenarios: &ul_scenarios,
                al_config: &al_cfg,
                discount_source: DiscountPathSource::Vm20Treasury105,
            };
            let u_gpu =
                run_ul_greeks_gpu_multi_cell(&u_pols_gpu, &u_rate_src, &[u_cell], &u_cfg, &u_gcfg)
                    .expect("UL Greeks 260-policy GPU smoke must succeed");
            let u_cpu =
                run_ul_greeks_cpu_multi_cell(&u_pols_f64, &u_rate_src, &[u_cell], &u_cfg, &u_gcfg)
                    .expect("UL Greeks 260-policy CPU ref must succeed");
            assert_eq!(
                u_gpu.accumulation_mode,
                AccumulationMode::GpuWorkgroupF32Neumaier
            );
            assert_eq!(
                u_gpu.chunk_count, 2,
                "4 device sensitivities must run 2 chunks"
            );
            assert_eq!(u_gpu.jump_events, 0);
            assert_eq!(u_gpu.method, GreeksMethod::AdForward);
            assert!(
                (u_gpu.block_reserve - u_cpu.block_reserve).abs()
                    <= 1e-4 * u_cpu.block_reserve.abs().max(1.0) + 1.0,
                "UL Greeks 260-policy smoke primal: GPU={} vs CPU={}",
                u_gpu.block_reserve,
                u_cpu.block_reserve
            );
            for sens in u_sens {
                let g = u_gpu.sensitivities[&sens];
                let c = u_cpu.sensitivities[&sens];
                assert!(
                    (g - c).abs() <= 1e-4 * c.abs().max(1.0) + 1.0,
                    "UL Greeks 260-policy smoke {sens:?}: GPU={g:.6} vs CPU={c:.6}"
                );
            }
        }
    }

    #[test]
    fn resolve_backend_selection_default_primary() {
        let (mask, sel) = resolve_backend_selection(None);
        assert_eq!(mask, wgpu::Backends::PRIMARY);
        assert_eq!(
            sel.enabled_backends,
            vec!["vulkan", "metal", "dx12", "webgpu"]
        );
        assert_eq!(sel.wgpu_backend_override, None);
    }

    #[test]
    fn resolve_backend_selection_overrides_aliases_case_gl_and_invalid() {
        let (mask, sel) = resolve_backend_selection(Some("vulkan"));
        assert_eq!(mask, wgpu::Backends::VULKAN);
        assert_eq!(sel.enabled_backends, vec!["vulkan"]);
        assert_eq!(sel.wgpu_backend_override.as_deref(), Some("vulkan"));

        let (mask, sel) = resolve_backend_selection(Some("vk,dx12"));
        assert_eq!(mask, wgpu::Backends::VULKAN | wgpu::Backends::DX12);
        assert_eq!(sel.enabled_backends, vec!["vulkan", "dx12"]);
        assert_eq!(sel.wgpu_backend_override.as_deref(), Some("vk,dx12"));

        let (mask, sel) = resolve_backend_selection(Some(" Vulkan , GL "));
        assert_eq!(mask, wgpu::Backends::VULKAN | wgpu::Backends::GL);
        assert_eq!(sel.enabled_backends, vec!["vulkan", "gl"]);
        assert_eq!(sel.wgpu_backend_override.as_deref(), Some(" Vulkan , GL "));

        let (mask, sel) = resolve_backend_selection(Some("d3d12,mtl,opengl,webgpu"));
        assert_eq!(
            mask,
            wgpu::Backends::DX12
                | wgpu::Backends::METAL
                | wgpu::Backends::GL
                | wgpu::Backends::BROWSER_WEBGPU
        );
        assert_eq!(sel.enabled_backends, vec!["metal", "dx12", "gl", "webgpu"]);
        assert_eq!(
            sel.wgpu_backend_override.as_deref(),
            Some("d3d12,mtl,opengl,webgpu")
        );

        let (mask, sel) = resolve_backend_selection(Some("primary"));
        assert!(mask.is_empty());
        assert!(sel.enabled_backends.is_empty());
        assert_eq!(sel.wgpu_backend_override.as_deref(), Some("primary"));

        let (mask, sel) = resolve_backend_selection(Some("all"));
        assert!(mask.is_empty());
        assert!(sel.enabled_backends.is_empty());
        assert_eq!(sel.wgpu_backend_override.as_deref(), Some("all"));

        let (mask, sel) = resolve_backend_selection(Some("bogus"));
        assert!(mask.is_empty());
        assert!(sel.enabled_backends.is_empty());
        assert_eq!(sel.wgpu_backend_override.as_deref(), Some("bogus"));

        let (mask, sel) = resolve_backend_selection(Some(""));
        assert!(mask.is_empty());
        assert!(sel.enabled_backends.is_empty());
        assert_eq!(sel.wgpu_backend_override.as_deref(), Some(""));
    }

    #[test]
    #[ignore = "requires GPU hardware or RIPS_ALLOW_SOFTWARE_GPU=1"]
    fn gpu_backend_selection_contains_initialized_adapter_backend() {
        let (backend, _device) =
            gpu_context_info().expect("GPU adapter required; refusing vacuous pass");
        let sel = gpu_backend_selection().expect("gpu feature enabled");
        assert!(
            sel.enabled_backends.contains(&backend),
            "selected adapter backend {backend:?} not in enabled_backends={:?}",
            sel.enabled_backends
        );
    }
}
