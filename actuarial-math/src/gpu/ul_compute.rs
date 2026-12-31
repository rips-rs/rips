//! wgpu chunked compute dispatch for Universal Life forward-mode AD Greeks
//! (`KernelId::UlStandardGreeks`, `spec/ad-chunking-and-ul-greeks` Phase 2).
//!
//! Uploads `policies`, `mortality_table`, `aux_tables`, and `cell_tables` once
//! per block and iterates `AdChunkPlan::chunks()`, updating only the 64-byte
//! uniform `UlGreeksUniformParams` and month-major `vec4<f32>` `scenario_rates`
//! buffer per chunk. Enforces unconditional production cross-chunk primal
//! invariance (`REQ-002`), reads back atomic `jump_flags[0]` for discontinuity
//! gating (`REQ-204`), and falls back to GPU `KernelId::UlStandard` central-FD
//! bumping when `DiscontinuityPolicy::FallbackToBumpAndRevalue` is triggered.

use std::collections::BTreeMap;

use crate::ad::{AdChunk, AdChunkAccumulator, Dual, GPU_DUAL_LANES, GreeksMethod};
use crate::gpvad::{AccumulationMode, ReserveModelTier};

use super::aggregate::{
    AggregateReservePaths, accumulator_bytes, aggregate_reserve_from_ncf, choose_num_tiles_and_plan,
};
use super::compute::{
    GpuErrorScopes, check_storage_binding_size, gpu_context_ref, run_gpu_inner_loop_ncf_multi_cell,
};
use super::ul_greeks::{
    BumpedUlInputs, DiscontinuityPolicy, UlBlockGreeks, UlGreeksConfig, UlGreeksRateSource,
    UlGreeksUniformParams, UlSensitivity, build_bumped_ul_rates_and_cells,
    build_ul_chunk_dual_rates, chunk_lane_uniforms, compute_ul_discount_only_rho_host,
    fold_ul_chunk_gpvad_cte,
};
use super::wgpu_helpers::{
    create_bind_group, create_staging_read_buffer, create_storage_init, create_storage_rw,
    create_uniform_buffer, dispatch_compute, map_and_read_two_staging,
};
use super::{
    AuxTableRefs, GpuCellTableInput, GpuInnerLoopConfig, GpuPolicyInput, pack_multi_cell_tables,
};

#[inline]
fn neumaier_add_f64(sum: &mut f64, comp: &mut f64, x: f64) {
    let t = *sum + x;
    if sum.abs() >= x.abs() {
        *comp += (*sum - t) + x;
    } else {
        *comp += (x - t) + *sum;
    }
    *sum = t;
}

/// Fold one policy-chunk's `[month][tile][scenario]` `vec4<f32>` GPU readback
/// into month-major `Dual<f64, 3>` sums with Neumaier compensation, rejecting
/// any non-finite `f32` component loudly (`REQ-004`).
fn accumulate_dual_readback_vec4(
    sums: &mut [Dual<f64, GPU_DUAL_LANES>],
    comps: &mut [Dual<f64, GPU_DUAL_LANES>],
    values: &[[f32; 4]],
    num_tiles: u32,
    num_scenarios: u32,
) -> Result<(), String> {
    let tiles = num_tiles as usize;
    let s = num_scenarios as usize;
    if s == 0 || values.is_empty() {
        return Ok(());
    }
    let expected = sums.len() * tiles;
    if values.len() != expected {
        return Err(format!(
            "UL Greeks GPU readback len {} != expected {} (months*tiles*scenarios)",
            values.len(),
            expected
        ));
    }
    let months = sums.len() / s;
    for m in 0..months {
        for tile in 0..tiles {
            let base = (m * tiles + tile) * s;
            for si in 0..s {
                let v = values[base + si];
                if !v[0].is_finite() || !v[1].is_finite() || !v[2].is_finite() || !v[3].is_finite()
                {
                    return Err(format!(
                        "non-finite UL Greeks GPU readback at month={m}, tile={tile}, scenario={si}: {v:?}"
                    ));
                }
                let dst = m * s + si;
                neumaier_add_f64(&mut sums[dst].val, &mut comps[dst].val, v[0] as f64);
                for lane in 0..GPU_DUAL_LANES {
                    neumaier_add_f64(
                        &mut sums[dst].d[lane],
                        &mut comps[dst].d[lane],
                        v[lane + 1] as f64,
                    );
                }
            }
        }
    }
    Ok(())
}

/// Evaluate primal UL block CTE reserve on GPU `KernelId::UlStandard` under a
/// single bumped sensitivity `±dh` (for `DiscontinuityPolicy::FallbackToBumpAndRevalue`).
fn eval_bumped_ul_reserve_gpu(
    policies: &[GpuPolicyInput],
    rate_source: &UlGreeksRateSource<'_>,
    cells: &[GpuCellTableInput<'_>],
    config: &GpuInnerLoopConfig,
    sens: UlSensitivity,
    dh: f64,
) -> Result<f64, String> {
    let BumpedUlInputs {
        cred_f64,
        earn_f64,
        disc_f64,
        disc_src,
        cells: owned,
    } = build_bumped_ul_rates_and_cells(
        rate_source,
        cells,
        config.num_scenarios,
        config.max_months,
        sens,
        dh,
    )?;

    let factor = (1.0 + dh) as f32;
    let pols_owned: Vec<GpuPolicyInput>;
    let pols_ref = if matches!(sens, UlSensitivity::ExpenseScale) {
        pols_owned = policies
            .iter()
            .map(|p| {
                let mut q = *p;
                q.expense_per_policy_monthly *= factor;
                q.expense_per_unit_monthly *= factor;
                q.premium_load_pct *= factor;
                q
            })
            .collect();
        pols_owned.as_slice()
    } else {
        policies
    };

    let cell_refs: Vec<GpuCellTableInput<'_>> = cells
        .iter()
        .zip(owned.iter())
        .map(|(orig, o)| GpuCellTableInput {
            mortality_table: &o.mort,
            aux: AuxTableRefs {
                lapse_table: &o.lapse,
                coi_table: &o.coi,
                charge_per_policy_table: &o.chg_pol,
                charge_per_unit_table: &o.chg_unit,
                premium_load_table: &o.prem_load,
                expense_rate_av_table: &o.exp_av,
                ..orig.aux
            },
            coi_discount_rate_monthly: orig.coi_discount_rate_monthly,
            expense_rate_monthly: o.exp_rate,
        })
        .collect();

    let paths = AggregateReservePaths::from_month_major(
        cred_f64.into_iter().map(|v| v as f32).collect(),
        earn_f64.into_iter().map(|v| v as f32).collect(),
        disc_f64,
        disc_src,
        config.num_scenarios,
        config.max_months,
    );
    let ncf_res = run_gpu_inner_loop_ncf_multi_cell(pols_ref, &paths, &cell_refs, config)?;
    Ok(aggregate_reserve_from_ncf(&ncf_res.aggregate_ncf, &paths, config).stochastic_reserve)
}

/// Run chunked GPU forward-mode AD Greeks (`KernelId::UlStandardGreeks`) across
/// all requested sensitivities, reusing policy & table buffers across chunks,
/// enforcing unconditional production cross-chunk primal invariance (`REQ-002`),
/// evaluating host-only `DiscountOnlyRho` (`REQ-203`), and gating jump
/// discontinuities via `DiscontinuityPolicy` (`REQ-204`).
pub fn run_ul_greeks_gpu_multi_cell(
    policies: &[GpuPolicyInput],
    rate_source: &UlGreeksRateSource<'_>,
    cells: &[GpuCellTableInput<'_>],
    config: &GpuInnerLoopConfig,
    greeks_cfg: &UlGreeksConfig,
) -> Result<UlBlockGreeks, String> {
    config.validate()?;
    if cells.is_empty() {
        return Err("run_ul_greeks_gpu_multi_cell requires at least one cell".to_string());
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

    let plan = greeks_cfg.chunk_plan()?;
    let num_policies = policies.len();
    let num_scenarios = config.num_scenarios;
    let max_months = config.max_months;
    let s = num_scenarios as usize;
    let m_max = max_months as usize;

    // Host-only-only plan (e.g., only DiscountOnlyRho): run primal UlStandard once (`0` dual passes).
    if plan.chunks().is_empty() {
        let dummy = AdChunk {
            chunk_index: 0,
            slots: [None; GPU_DUAL_LANES],
            active_lanes: 0,
            captures_primal: true,
        };
        let rates = build_ul_chunk_dual_rates(rate_source, &dummy, num_scenarios, max_months)?;
        let ncf_res =
            run_gpu_inner_loop_ncf_multi_cell(policies, &rates.primal_paths, cells, config)?;
        let agg_ncf = &ncf_res.aggregate_ncf;
        let primal_mm: Vec<f64> = (0..m_max)
            .flat_map(|m| (0..s).map(move |si| agg_ncf.get(m, si)))
            .collect();
        let earned_f64: Vec<f64> = rates
            .primal_paths
            .earned_rates
            .iter()
            .map(|&e| e as f64)
            .collect();
        let (block_reserve, scenario_reserves, rho, boundary_tie, binding_tie_scenarios) =
            compute_ul_discount_only_rho_host(
                &primal_mm,
                &earned_f64,
                &rates.primal_paths.discount_rates_annual,
                rates.primal_paths.discount_source,
                config,
            )?;
        let mut sensitivities = BTreeMap::new();
        for &hk in plan.host_only() {
            sensitivities.insert(hk, rho);
        }
        return Ok(UlBlockGreeks {
            block_reserve,
            scenario_reserves,
            sensitivities,
            jump_events: 0,
            binding_tie_scenarios,
            cte_boundary_tie: boundary_tie,
            chunk_count: 0,
            reserve_model_tier: ReserveModelTier::SimplifiedKernel,
            greeks_model_tier: ReserveModelTier::SimplifiedKernel,
            method: GreeksMethod::AdForward,
            accumulation_mode: ncf_res.provenance.accumulation_mode,
        });
    }

    let ctx = gpu_context_ref()
        .ok_or_else(|| "GPU unavailable for KernelId::UlStandardGreeks".to_string())?;
    ctx.check_device_ready()?;
    let (bgl, pipeline) = ctx.ul_greeks_pipeline();
    let device = &ctx.device;
    let queue = &ctx.queue;
    let max_binding = ctx.max_storage_buffer_binding_size;

    // Account for 16-byte `vec4<f32>` accumulator elements (4× primal `f32`).
    let (num_tiles, policy_plan) = choose_num_tiles_and_plan(
        num_policies,
        num_scenarios,
        max_months,
        ctx.max_workgroups_per_dimension,
        (max_binding / 4).max(16),
        config.num_tiles,
    )?;
    let acc_bytes = accumulator_bytes(max_months, num_scenarios, num_tiles)
        .checked_mul(4)
        .ok_or_else(|| "UL Greeks accumulator byte size overflow".to_string())?;
    let rates_bytes = ((m_max as u64) * (s as u64) * 16).max(16);

    let (packed_mortality, packed_aux, cell_entries) = pack_multi_cell_tables(cells);
    check_storage_binding_size("UL Greeks Aggregate NCF (vec4)", acc_bytes, max_binding)?;
    check_storage_binding_size("UL Greeks Scenario Rates (vec4)", rates_bytes, max_binding)?;
    check_storage_binding_size(
        "UL Greeks Mortality Tables",
        std::mem::size_of_val(packed_mortality.as_slice()) as u64,
        max_binding,
    )?;
    check_storage_binding_size(
        "UL Greeks Aux Tables",
        std::mem::size_of_val(packed_aux.as_slice()) as u64,
        max_binding,
    )?;
    check_storage_binding_size(
        "UL Greeks Cell Table Directory",
        std::mem::size_of_val(cell_entries.as_slice()) as u64,
        max_binding,
    )?;

    let err_scopes = GpuErrorScopes::push(device);
    let num_cells = cell_entries.len() as u32;

    // Shared immutable buffers uploaded ONCE and reused across all AD chunks.
    let mortality_buf = create_storage_init(device, "UL Greeks Mortality", &packed_mortality);
    let aux_buf = create_storage_init(device, "UL Greeks Aux Tables", &packed_aux);
    let cell_buf = create_storage_init(device, "UL Greeks Cell Directory", &cell_entries);
    let single_policy_buf =
        if !policies.is_empty() && (std::mem::size_of_val(policies) as u64) <= max_binding {
            Some(create_storage_init(
                device,
                "UL Greeks Policies (all chunks)",
                policies,
            ))
        } else {
            None
        };

    // Reusable per-chunk buffers.
    let rates_buf = create_storage_rw(
        device,
        "UL Greeks Scenario Rates (vec4)",
        rates_bytes,
        false,
    );
    let acc_buf = create_storage_rw(
        device,
        "UL Greeks Aggregate NCF (vec4)",
        acc_bytes.max(16),
        true,
    );
    let comp_buf = create_storage_rw(
        device,
        "UL Greeks Aggregate Comp (vec4)",
        acc_bytes.max(16),
        false,
    );
    let staging_acc_buf =
        create_staging_read_buffer(device, "UL Greeks Staging NCF", acc_bytes.max(16));
    let jump_buf = create_storage_rw(device, "UL Greeks Jump Flags", 4, true);
    let staging_jump_buf = create_staging_read_buffer(device, "UL Greeks Staging Jump Flags", 4);
    let params_buf = create_uniform_buffer(
        device,
        "UL Greeks Uniform Params",
        std::mem::size_of::<UlGreeksUniformParams>() as u64,
    );

    let make_bind_group = |policy_buf: &wgpu::Buffer| {
        create_bind_group(
            device,
            "UL Greeks Bind Group",
            bgl,
            &[
                policy_buf,
                &rates_buf,
                &mortality_buf,
                &acc_buf,
                &params_buf,
                &aux_buf,
                &cell_buf,
                &comp_buf,
                &jump_buf,
            ],
        )
    };
    let shared_bg = single_policy_buf.as_ref().map(make_bind_group);

    let mut acc: AdChunkAccumulator<'_, UlSensitivity, f64> = AdChunkAccumulator::new(&plan);
    let mut scenario_reserves = Vec::new();
    let mut binding_tie_scenarios = 0_usize;
    let mut cte_boundary_tie = false;
    let mut total_jump_events = 0_u64;
    let mut chunk0_host_inputs = None;
    let mut rates_vec4 = vec![[0.0_f32; 4]; m_max * s];

    for chunk in plan.chunks() {
        let rates = build_ul_chunk_dual_rates(rate_source, chunk, num_scenarios, max_months)?;
        for (dst, src) in rates_vec4.iter_mut().zip(rates.credited_mm.iter()) {
            *dst = [
                src.val as f32,
                src.d[0] as f32,
                src.d[1] as f32,
                src.d[2] as f32,
            ];
        }
        if !rates_vec4.is_empty() {
            queue.write_buffer(&rates_buf, 0, bytemuck::cast_slice(&rates_vec4));
        }

        let (lane_kind, lane_param) = chunk_lane_uniforms(chunk);
        let mut ncf_sums = vec![Dual::<f64, GPU_DUAL_LANES>::zero(); m_max * s];
        let mut ncf_comps = vec![Dual::<f64, GPU_DUAL_LANES>::zero(); m_max * s];
        let mut chunk_jumps = 0_u64;

        for range in &policy_plan.chunks {
            let slice = &policies[range.clone()];
            let policy_offset = if single_policy_buf.is_some() {
                range.start as u32
            } else {
                0
            };
            let params = UlGreeksUniformParams {
                num_policies: slice.len() as u32,
                num_scenarios,
                max_months,
                corridor_factor: config.corridor_factor as f32,
                num_tiles,
                policy_offset,
                num_cells,
                proximity_eps: greeks_cfg.proximity_eps as f32,
                lane_kind,
                lane_param,
            };
            queue.write_buffer(&params_buf, 0, bytemuck::bytes_of(&params));

            let per_chunk_bg;
            let bg = if let Some(ref shared) = shared_bg {
                shared
            } else {
                let pbuf = create_storage_init(device, "UL Greeks Policies (chunk)", slice);
                per_chunk_bg = make_bind_group(&pbuf);
                &per_chunk_bg
            };

            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("UL Greeks Chunk Encoder"),
            });
            encoder.clear_buffer(&acc_buf, 0, None);
            encoder.clear_buffer(&comp_buf, 0, None);
            encoder.clear_buffer(&jump_buf, 0, None);
            dispatch_compute(
                &mut encoder,
                "UL Greeks Pass",
                pipeline,
                bg,
                (num_tiles, num_scenarios, 1),
            );
            if acc_bytes > 0 {
                encoder.copy_buffer_to_buffer(&acc_buf, 0, &staging_acc_buf, 0, acc_bytes);
            }
            encoder.copy_buffer_to_buffer(&jump_buf, 0, &staging_jump_buf, 0, 4);
            queue.submit(std::iter::once(encoder.finish()));

            map_and_read_two_staging(
                device,
                (&staging_acc_buf, acc_bytes.max(16)),
                (&staging_jump_buf, 4),
                "UL Greeks",
                |raw, raw_j| {
                    if acc_bytes > 0 {
                        let vec4s: &[[f32; 4]] = bytemuck::cast_slice(&raw[..acc_bytes as usize]);
                        accumulate_dual_readback_vec4(
                            &mut ncf_sums,
                            &mut ncf_comps,
                            vec4s,
                            num_tiles,
                            num_scenarios,
                        )?;
                    }
                    let jump_u32: &[u32] = bytemuck::cast_slice(raw_j);
                    chunk_jumps += jump_u32[0] as u64;
                    Ok(())
                },
            )?;
        }

        for (sum, comp) in ncf_sums.iter_mut().zip(ncf_comps.iter()) {
            *sum += *comp;
        }
        total_jump_events = if chunk.captures_primal {
            chunk_jumps
        } else {
            total_jump_events.max(chunk_jumps)
        };

        let (cte_dual, sc_res, b_ties, cte_tie) =
            fold_ul_chunk_gpvad_cte(&ncf_sums, &rates, config)?;
        // Unconditional production primal invariance check (`REQ-002`): GPU tolerance.
        let lane_opts = std::array::from_fn(|j| chunk.slots[j].map(|_| cte_dual.d[j]));
        acc.record_chunk(chunk, cte_dual.val, lane_opts, 1e-6, 1e-4)?;
        if chunk.captures_primal {
            scenario_reserves = sc_res;
            binding_tie_scenarios = b_ties;
            cte_boundary_tie = cte_tie;
            if !plan.host_only().is_empty() {
                chunk0_host_inputs = Some((
                    ncf_sums.iter().map(|d| d.val).collect::<Vec<_>>(),
                    rates.earned_mm.iter().map(|d| d.val).collect::<Vec<_>>(),
                    rates.discount_ym.iter().map(|d| d.val).collect::<Vec<_>>(),
                    rates.primal_paths.discount_source,
                ));
            }
        }
    }

    err_scopes.finish("KernelId::UlStandardGreeks")?;

    if !plan.host_only().is_empty() {
        let (primal_mm, earned_f64, disc_f64, disc_src) =
            chunk0_host_inputs.as_ref().expect("chunk 0 recorded");
        let (_primal_check, _, rho, _, _) =
            compute_ul_discount_only_rho_host(primal_mm, earned_f64, disc_f64, *disc_src, config)?;
        for &hk in plan.host_only() {
            acc.record_host_only(hk, rho)?;
        }
    }

    let (block_reserve_opt, mut sensitivities) = acc.finish()?;
    let block_reserve =
        block_reserve_opt.ok_or_else(|| "missing primal reserve from chunk 0".to_string())?;

    let mut method = GreeksMethod::AdForward;
    if total_jump_events > 0 {
        match greeks_cfg.discontinuity_policy {
            DiscontinuityPolicy::Refuse => {
                return Err(format!(
                    "UL AD Greeks GPU refused: detected {total_jump_events} discontinuous \
                     (policy, scenario) jump event(s) (av<=0 termination or NLG toggle)"
                ));
            }
            DiscontinuityPolicy::FallbackToBumpAndRevalue => {
                let h = greeks_cfg.bump_step;
                for &sens in plan.chunks().iter().flat_map(|c| c.slots.iter().flatten()) {
                    let up =
                        eval_bumped_ul_reserve_gpu(policies, rate_source, cells, config, sens, h)?;
                    let dn =
                        eval_bumped_ul_reserve_gpu(policies, rate_source, cells, config, sens, -h)?;
                    sensitivities.insert(sens, (up - dn) / (2.0 * h));
                }
                method = GreeksMethod::BumpAndRevalueFallback;
            }
        }
    }

    Ok(UlBlockGreeks {
        block_reserve,
        scenario_reserves,
        sensitivities,
        jump_events: total_jump_events,
        binding_tie_scenarios,
        cte_boundary_tie,
        chunk_count: plan.chunks().len(),
        reserve_model_tier: ReserveModelTier::SimplifiedKernel,
        greeks_model_tier: ReserveModelTier::SimplifiedKernel,
        method,
        accumulation_mode: AccumulationMode::GpuWorkgroupF32Neumaier,
    })
}

/// Evaluate chunked GPU `vec4<f32>` (`KernelId::UlStandardGreeks`) aggregate
/// monthly NCFs and key-rate crediting tangents for a curve-coupled UL block
/// (`spec/ad-chunking-and-ul-greeks` T-208: `2` GPU passes for 6 tenors vs. `13`
/// bump-and-revalue passes).
///
/// Uploads `policies`, `mortality`, `aux`, and `cell_tables` once, loops
/// `AdChunkPlan::chunks()`, enforces unconditional production cross-chunk primal
/// invariance (`REQ-002`), and returns `jump_events` for discontinuity gating.
pub fn run_ul_krd_dual_ncf_gpu(
    policies: &[GpuPolicyInput],
    cells: &[GpuCellTableInput<'_>],
    max_months: u32,
    corridor_factor: f64,
    credited_rate_monthly_base: f64,
    tenor_credited_tangents: &[(u32, f64)],
    proximity_eps: f64,
) -> Result<super::ul_greeks::UlKrdDualNcfResult, String> {
    use crate::ad::AdChunkPlan;

    if cells.is_empty() {
        return Err("run_ul_krd_dual_ncf_gpu requires at least one cell".to_string());
    }
    if max_months == 0 || tenor_credited_tangents.is_empty() {
        return Err("run_ul_krd_dual_ncf_gpu requires max_months > 0 and >= 1 tenor".to_string());
    }
    for (idx, cell) in cells.iter().enumerate() {
        super::validate_banded_coi_table(cell.aux.banded_coi_table)
            .map_err(|e| format!("cell {idx}: {e}"))?;
    }
    let keys: Vec<UlSensitivity> = tenor_credited_tangents
        .iter()
        .map(|&(t, _)| UlSensitivity::KeyRateTenor(t))
        .collect();
    let plan = AdChunkPlan::new(&keys, |_| false)?;
    let tangent_by_tenor: BTreeMap<u32, f64> = tenor_credited_tangents.iter().copied().collect();

    let ctx = gpu_context_ref()
        .ok_or_else(|| "GPU unavailable for KernelId::UlStandardGreeks(KRD)".to_string())?;
    ctx.check_device_ready()?;
    let (bgl, pipeline) = ctx.ul_greeks_pipeline();
    let device = &ctx.device;
    let queue = &ctx.queue;
    let max_binding = ctx.max_storage_buffer_binding_size;

    let m_max = max_months as usize;
    let num_scenarios = 1_u32;
    let num_policies = policies.len();
    let (num_tiles, chunk_plan) = choose_num_tiles_and_plan(
        num_policies,
        num_scenarios,
        max_months,
        ctx.max_workgroups_per_dimension,
        (max_binding / 4).max(16),
        super::DEFAULT_NUM_TILES,
    )?;

    let (packed_mortality, packed_aux, cell_entries) = pack_multi_cell_tables(cells);
    let mort_slice: &[f32] = if packed_mortality.is_empty() {
        &[0.0]
    } else {
        &packed_mortality
    };
    let aux_slice: &[f32] = if packed_aux.is_empty() {
        &[0.0]
    } else {
        &packed_aux
    };
    let mortality_buf = create_storage_init(device, "UL KRD Greeks Mortality", mort_slice);
    let aux_buf = create_storage_init(device, "UL KRD Greeks Aux", aux_slice);
    let cell_buf = create_storage_init(device, "UL KRD Greeks Cell Tables", &cell_entries);

    let rates_bytes = (m_max * 16).max(16) as u64;
    let acc_bytes = accumulator_bytes(max_months, num_scenarios, num_tiles)
        .checked_mul(4)
        .ok_or("UL KRD Greeks accumulator byte size overflow")?;
    check_storage_binding_size("ul_krd_acc_buf", acc_bytes, max_binding)?;

    let rates_buf = create_storage_rw(device, "UL KRD Greeks Rates (vec4)", rates_bytes, false);
    let acc_buf = create_storage_rw(device, "UL KRD Greeks Acc (vec4)", acc_bytes.max(16), true);
    let comp_buf = create_storage_rw(
        device,
        "UL KRD Greeks Comp (vec4)",
        acc_bytes.max(16),
        false,
    );
    let staging_acc_buf =
        create_staging_read_buffer(device, "UL KRD Greeks Staging Acc", acc_bytes.max(16));
    let jump_buf = create_storage_rw(device, "UL KRD Greeks Jump Flags", 4, true);
    let staging_jump_buf =
        create_staging_read_buffer(device, "UL KRD Greeks Staging Jump Flags", 4);
    let params_buf = create_uniform_buffer(
        device,
        "UL KRD Greeks Params",
        std::mem::size_of::<UlGreeksUniformParams>() as u64,
    );

    let policy_chunks: Vec<(u32, u32, wgpu::Buffer, wgpu::BindGroup)> = chunk_plan
        .chunks
        .iter()
        .map(|range| {
            let slice = &policies[range.clone()];
            let pbuf = create_storage_init(device, "UL KRD Greeks Policies", slice);
            let bg = create_bind_group(
                device,
                "UL KRD Greeks Bind Group",
                bgl,
                &[
                    &pbuf,
                    &rates_buf,
                    &mortality_buf,
                    &acc_buf,
                    &params_buf,
                    &aux_buf,
                    &cell_buf,
                    &comp_buf,
                    &jump_buf,
                ],
            );
            (0_u32, slice.len() as u32, pbuf, bg)
        })
        .collect();

    let err_scopes = GpuErrorScopes::push(device);
    let mut primal_ncf: Option<Vec<f64>> = None;
    let mut primal_sum_ref: Option<f64> = None;
    let mut d_by_tenor: BTreeMap<u32, Vec<f64>> = BTreeMap::new();
    let mut total_jumps = 0_u64;

    for chunk in plan.chunks() {
        let mut r_vec4 = [credited_rate_monthly_base as f32, 0.0, 0.0, 0.0];
        for j in 0..GPU_DUAL_LANES {
            if let Some(UlSensitivity::KeyRateTenor(t)) = chunk.slots[j] {
                r_vec4[j + 1] = tangent_by_tenor[&t] as f32;
            }
        }
        let rates_f32: Vec<[f32; 4]> = vec![r_vec4; m_max];
        queue.write_buffer(&rates_buf, 0, bytemuck::cast_slice(&rates_f32));

        let mut ncf_sums = vec![Dual::<f64, GPU_DUAL_LANES>::zero(); m_max];
        let mut ncf_comps = vec![Dual::<f64, GPU_DUAL_LANES>::zero(); m_max];
        let mut chunk_jumps = 0_u64;

        for (p_offset, p_count, _pbuf, bg) in &policy_chunks {
            let uniforms = UlGreeksUniformParams {
                num_policies: *p_count,
                num_scenarios,
                max_months,
                corridor_factor: corridor_factor as f32,
                num_tiles,
                policy_offset: *p_offset,
                num_cells: cell_entries.len() as u32,
                proximity_eps: proximity_eps as f32,
                lane_kind: [super::kernel_ir::UL_LANE_NONE; 4],
                lane_param: [0; 4],
            };
            queue.write_buffer(&params_buf, 0, bytemuck::bytes_of(&uniforms));

            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("UL KRD Greeks Encoder"),
            });
            encoder.clear_buffer(&acc_buf, 0, None);
            encoder.clear_buffer(&comp_buf, 0, None);
            encoder.clear_buffer(&jump_buf, 0, None);
            dispatch_compute(
                &mut encoder,
                "UL KRD Greeks Pass",
                pipeline,
                bg,
                (num_tiles, num_scenarios, 1),
            );
            if acc_bytes > 0 {
                encoder.copy_buffer_to_buffer(&acc_buf, 0, &staging_acc_buf, 0, acc_bytes);
            }
            encoder.copy_buffer_to_buffer(&jump_buf, 0, &staging_jump_buf, 0, 4);
            queue.submit(std::iter::once(encoder.finish()));

            map_and_read_two_staging(
                device,
                (&staging_acc_buf, acc_bytes.max(16)),
                (&staging_jump_buf, 4),
                "UL KRD Greeks",
                |raw, raw_j| {
                    if acc_bytes > 0 {
                        let vec4s: &[[f32; 4]] = bytemuck::cast_slice(&raw[..acc_bytes as usize]);
                        accumulate_dual_readback_vec4(
                            &mut ncf_sums,
                            &mut ncf_comps,
                            vec4s,
                            num_tiles,
                            num_scenarios,
                        )?;
                    }
                    let jump_u32: &[u32] = bytemuck::cast_slice(raw_j);
                    chunk_jumps += jump_u32[0] as u64;
                    Ok(())
                },
            )?;
        }

        for (sum, comp) in ncf_sums.iter_mut().zip(ncf_comps.iter()) {
            *sum += *comp;
        }
        total_jumps = if chunk.captures_primal {
            chunk_jumps
        } else {
            total_jumps.max(chunk_jumps)
        };
        let chunk_primal: Vec<f64> = ncf_sums.iter().map(|d| d.val).collect();
        let chunk_sum: f64 = chunk_primal.iter().sum();
        if let Some(ref_sum) = primal_sum_ref {
            crate::ad::verify_chunk_primal_invariance(
                chunk.chunk_index,
                ref_sum,
                chunk_sum,
                1e-6,
                1e-4,
            )?;
        } else {
            primal_sum_ref = Some(chunk_sum);
            primal_ncf = Some(chunk_primal);
        }
        for j in 0..GPU_DUAL_LANES {
            if let Some(UlSensitivity::KeyRateTenor(t)) = chunk.slots[j] {
                d_by_tenor.insert(t, ncf_sums.iter().map(|d| d.d[j]).collect());
            }
        }
    }

    err_scopes.finish("KernelId::UlStandardGreeks(KRD)")?;

    let d_ncf_by_tenor = tenor_credited_tangents
        .iter()
        .map(|&(t, _)| {
            d_by_tenor
                .remove(&t)
                .ok_or_else(|| format!("missing KRD dual NCF for tenor {t}"))
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(super::ul_greeks::UlKrdDualNcfResult {
        primal_ncf: primal_ncf.unwrap_or_default(),
        d_ncf_by_tenor,
        chunk_count: plan.chunks().len(),
        jump_events: total_jumps,
        used_gpu: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::UlPolicyInputF64;
    use crate::gpu::al_rate_paths::{
        AlRatePathConfig, CreditedRateStrategyType, RollForwardPortfolio,
    };
    use crate::gpu::ul_greeks::run_ul_greeks_cpu_multi_cell;
    use crate::gpvad::{CashFlowTiming, DiscountPathSource, RegulatoryBasis, StartingAssets};
    use crate::scenario::{GeneratedMonth, GeneratedScenario};

    fn gpu_test_scenarios(num_scenarios: u32, months: u32) -> Vec<GeneratedScenario> {
        (0..num_scenarios)
            .map(|s| GeneratedScenario {
                scenario_index: s,
                months: (0..months)
                    .map(|m| {
                        let base = 0.030 + 0.004 * (s as f64) + 0.002 * ((m as f64) * 0.17).sin();
                        let slope = 0.014 + 0.002 * ((s as f64) - 1.5);
                        GeneratedMonth {
                            month: m,
                            risk_free_rate: base,
                            credit_spread: 0.014,
                            yield_curve: vec![
                                (3, base),
                                (12, base + 0.18 * slope),
                                (24, base + 0.36 * slope),
                                (60, base + 0.68 * slope),
                                (120, base + 0.88 * slope),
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
            .collect()
    }

    fn gpu_test_al_config() -> AlRatePathConfig {
        AlRatePathConfig {
            portfolio: RollForwardPortfolio {
                total_par: 8_000_000.0,
                weighted_avg_coupon: 0.048,
                weighted_avg_maturity: 84.0,
                cash: 400_000.0,
                mbs_fraction: 0.20,
                credit_spread: 0.012,
                cash_target_fraction: 0.04,
            },
            credited_rate_strategy: CreditedRateStrategyType::RollingAverage { window: 6 },
            estimated_net_cash_flow: 30_000.0,
            runoff_factor: 0.995,
        }
    }

    #[test]
    fn ul_standard_and_banded_gpu_matches_cpu_and_gul_cliff_discontinuity() {
        if gpu_context_ref().is_none() {
            eprintln!("skipping UL Greeks GPU parity test: no GPU adapter available");
            return;
        }
        let scenarios = gpu_test_scenarios(6, 60);
        let al_cfg = gpu_test_al_config();
        let mort: Vec<f32> = (0..1440)
            .map(|a| (0.0001 + 0.0000015 * (a as f32)).min(0.05))
            .collect();
        let lapse: Vec<f32> = vec![0.004; 120];
        let sc: Vec<f32> = (0..120)
            .map(|m| (0.08 - 0.0006 * (m as f32)).max(0.0))
            .collect();
        let coi: Vec<f32> = (0..1440)
            .map(|a| (0.00014 + 0.000002 * (a as f32)).min(0.06))
            .collect();
        // Use band edges (220K / 550K) that exercise multiple bands across the 8 test
        // policies while keeping every policy strictly inside its opening COI band;
        // a dedicated band-crossing case below verifies banded-COI jump detection.
        let banded_coi: Vec<f32> = vec![220_000.0, 1.15, 550_000.0, 1.0, 1e9, 0.85];
        let rate_src = UlGreeksRateSource::AlScenarios {
            scenarios: &scenarios,
            al_config: &al_cfg,
            discount_source: DiscountPathSource::Vm20Treasury105,
        };

        // 1. Smooth `ul_standard` & `ul_banded`: all 13 sensitivities (4 GPU chunks + host DiscountOnlyRho).
        let all_sens = vec![
            UlSensitivity::DiscountOnlyRho,
            UlSensitivity::FullAlRho,
            UlSensitivity::CreditingSpread,
            UlSensitivity::Mortality,
            UlSensitivity::Lapse,
            UlSensitivity::CoiScale,
            UlSensitivity::ExpenseScale,
            UlSensitivity::KeyRateTenor(3),
            UlSensitivity::KeyRateTenor(12),
            UlSensitivity::KeyRateTenor(24),
            UlSensitivity::KeyRateTenor(60),
            UlSensitivity::KeyRateTenor(120),
            UlSensitivity::KeyRateTenor(360),
        ];
        for banded in [false, true] {
            let pols_f64: Vec<UlPolicyInputF64> = (0..8)
                .map(|i| UlPolicyInputF64 {
                    account_value: 45_000.0 + 10_000.0 * (i as f64),
                    face_amount: 250_000.0 + 40_000.0 * (i as f64),
                    premium_monthly: 420.0 + 50.0 * (i as f64),
                    attained_age_months: 480 + i * 24,
                    remaining_months: 60,
                    policy_month: 24 + i * 6,
                    weight: 0.75 + 0.05 * (i as f64),
                    expense_per_policy_monthly: 8.5,
                    expense_per_unit_monthly: 0.15,
                    premium_load_pct: 0.05,
                    guaranteed_rate_monthly: if i == 0 { 0.0015 } else { 0.001 },
                    crediting_spread_monthly: 0.0008,
                    db_option: if banded && i % 2 == 1 { 1 } else { 0 },
                    ..UlPolicyInputF64::default()
                })
                .collect();
            let pols_gpu: Vec<GpuPolicyInput> =
                pols_f64.iter().map(UlPolicyInputF64::to_gpu_f32).collect();
            let cell = GpuCellTableInput {
                mortality_table: &mort,
                aux: AuxTableRefs {
                    lapse_table: &lapse,
                    surrender_charge_table: &sc,
                    coi_table: if banded { &coi } else { &[] },
                    banded_coi_table: if banded { &banded_coi } else { &[] },
                    ..AuxTableRefs::default()
                },
                coi_discount_rate_monthly: 0.0025,
                expense_rate_monthly: 0.0004,
            };
            let cfg = GpuInnerLoopConfig {
                num_scenarios: 6,
                max_months: 60,
                corridor_factor: 1.5,
                cte_level: 0.70,
                basis: RegulatoryBasis::Vm20,
                timing: CashFlowTiming::BeginningOfMonth,
                starting_assets: StartingAssets::explicit(200_000.0),
                ..GpuInnerLoopConfig::default()
            };
            let gcfg = UlGreeksConfig {
                enabled: true,
                sensitivities: all_sens.clone(),
                ..Default::default()
            };
            let gpu =
                run_ul_greeks_gpu_multi_cell(&pols_gpu, &rate_src, &[cell], &cfg, &gcfg).unwrap();
            let cpu =
                run_ul_greeks_cpu_multi_cell(&pols_f64, &rate_src, &[cell], &cfg, &gcfg).unwrap();
            assert_eq!(
                gpu.accumulation_mode,
                AccumulationMode::GpuWorkgroupF32Neumaier
            );
            assert_eq!(gpu.chunk_count, 4);
            assert_eq!(gpu.jump_events, 0);
            assert_eq!(gpu.method, GreeksMethod::AdForward);
            assert!(
                (gpu.block_reserve - cpu.block_reserve).abs()
                    <= 1e-4 * cpu.block_reserve.abs().max(1.0),
                "banded={banded} primal GPU={} vs CPU={}",
                gpu.block_reserve,
                cpu.block_reserve
            );
            for &sens in &all_sens {
                let g = gpu.sensitivities[&sens];
                let c = cpu.sensitivities[&sens];
                assert!(
                    (g - c).abs() <= 1e-4 * c.abs().max(1.0) + 1.0,
                    "banded={banded} {sens:?}: GPU={g} vs CPU={c}"
                );
            }
            // GPU 6-tenor KRD partition of unity == GPU FullAlRho.
            let krd_sum: f64 = [3, 12, 24, 60, 120, 360]
                .iter()
                .map(|&t| gpu.sensitivities[&UlSensitivity::KeyRateTenor(t)])
                .sum();
            let rho = gpu.sensitivities[&UlSensitivity::FullAlRho];
            assert!(
                (krd_sum - rho).abs() <= 1e-5 * rho.abs().max(1.0) + 1.0,
                "banded={banded} GPU KRD sum {krd_sum} != FullAlRho {rho}"
            );
        }

        // 2. Thinly-funded shadow-account GUL cliff on GPU: jump_events > 0 triggers Refuse & FallbackToBumpAndRevalue.
        let gul_f64 = vec![UlPolicyInputF64 {
            account_value: 1_200.0,
            face_amount: 300_000.0,
            premium_monthly: 180.0,
            attained_age_months: 720,
            remaining_months: 48,
            policy_month: 12,
            weight: 1.0,
            has_nlg: 1,
            shadow_av: 2_500.0,
            shadow_rate_monthly: 0.002,
            expense_per_policy_monthly: 25.0,
            ..UlPolicyInputF64::default()
        }];
        let gul_gpu: Vec<GpuPolicyInput> =
            gul_f64.iter().map(UlPolicyInputF64::to_gpu_f32).collect();
        let gul_mort = vec![0.0025_f32; 1440];
        let gul_lapse = vec![0.015_f32; 120];
        let gul_cell = GpuCellTableInput {
            mortality_table: &gul_mort,
            aux: AuxTableRefs {
                lapse_table: &gul_lapse,
                ..AuxTableRefs::default()
            },
            coi_discount_rate_monthly: 0.0,
            expense_rate_monthly: 0.001,
        };
        let gul_scens = gpu_test_scenarios(4, 48);
        let gul_rate_src = UlGreeksRateSource::AlScenarios {
            scenarios: &gul_scens,
            al_config: &al_cfg,
            discount_source: DiscountPathSource::Vm20Treasury105,
        };
        let gul_cfg = GpuInnerLoopConfig {
            num_scenarios: 4,
            max_months: 48,
            corridor_factor: 1.2,
            cte_level: 0.70,
            basis: RegulatoryBasis::Vm20,
            timing: CashFlowTiming::BeginningOfMonth,
            starting_assets: StartingAssets::explicit(5_000.0),
            ..GpuInnerLoopConfig::default()
        };
        let refuse_err = run_ul_greeks_gpu_multi_cell(
            &gul_gpu,
            &gul_rate_src,
            &[gul_cell],
            &gul_cfg,
            &UlGreeksConfig {
                enabled: true,
                sensitivities: vec![UlSensitivity::Mortality, UlSensitivity::CoiScale],
                discontinuity_policy: DiscontinuityPolicy::Refuse,
                ..Default::default()
            },
        )
        .expect_err("GPU Refuse policy must fail on GUL cliff");
        assert!(refuse_err.contains("discontinuous"), "err={refuse_err}");

        let fb_cfg = UlGreeksConfig {
            enabled: true,
            sensitivities: vec![
                UlSensitivity::DiscountOnlyRho,
                UlSensitivity::Mortality,
                UlSensitivity::CoiScale,
            ],
            discontinuity_policy: DiscontinuityPolicy::FallbackToBumpAndRevalue,
            ..Default::default()
        };
        let gpu_fb =
            run_ul_greeks_gpu_multi_cell(&gul_gpu, &gul_rate_src, &[gul_cell], &gul_cfg, &fb_cfg)
                .expect("GPU FallbackToBumpAndRevalue must succeed on GUL cliff");
        let cpu_fb =
            run_ul_greeks_cpu_multi_cell(&gul_f64, &gul_rate_src, &[gul_cell], &gul_cfg, &fb_cfg)
                .expect("CPU FallbackToBumpAndRevalue must succeed on GUL cliff");
        assert_eq!(gpu_fb.jump_events, cpu_fb.jump_events);
        assert!(gpu_fb.jump_events > 0);
        assert_eq!(gpu_fb.method, GreeksMethod::BumpAndRevalueFallback);
        for sens in [
            UlSensitivity::DiscountOnlyRho,
            UlSensitivity::Mortality,
            UlSensitivity::CoiScale,
        ] {
            let g = gpu_fb.sensitivities[&sens];
            let c = cpu_fb.sensitivities[&sens];
            assert!(
                (g - c).abs() <= 1e-3 * c.abs().max(1.0) + 5.0,
                "GUL cliff fallback {sens:?}: GPU={g} vs CPU={c}"
            );
        }

        // Banded-COI band-crossing jump detection on GPU matches CPU (`jump_events > 0`).
        let cross_bands: Vec<f32> = vec![150_000.0, 1.15, 300_000.0, 1.0, 1e9, 0.85];
        let cross_cell = GpuCellTableInput {
            mortality_table: &mort,
            aux: AuxTableRefs {
                lapse_table: &lapse,
                coi_table: &coi,
                banded_coi_table: &cross_bands,
                ..AuxTableRefs::default()
            },
            coi_discount_rate_monthly: 0.0025,
            expense_rate_monthly: 0.0,
        };
        let cross_f64 = [UlPolicyInputF64 {
            account_value: 105_000.0,
            face_amount: 410_000.0,
            premium_monthly: 1_500.0,
            attained_age_months: 480,
            remaining_months: 48,
            policy_month: 24,
            weight: 1.0,
            ..UlPolicyInputF64::default()
        }];
        let cross_gpu: Vec<GpuPolicyInput> =
            cross_f64.iter().map(UlPolicyInputF64::to_gpu_f32).collect();
        let cross_cfg = UlGreeksConfig {
            enabled: true,
            sensitivities: vec![UlSensitivity::CoiScale],
            discontinuity_policy: DiscontinuityPolicy::Refuse,
            proximity_eps: 0.0,
            ..Default::default()
        };
        let gpu_band_err = run_ul_greeks_gpu_multi_cell(
            &cross_gpu,
            &gul_rate_src,
            &[cross_cell],
            &gul_cfg,
            &cross_cfg,
        )
        .expect_err("GPU must refuse banded-COI band switch under DiscontinuityPolicy::Refuse");
        assert!(gpu_band_err.contains("discontinuous"), "err={gpu_band_err}");
    }

    /// T-209 / NFR-002 hardware benchmark (`#[ignore]`): compares primal
    /// `KernelId::UlStandard` vs. 1-chunk (`<= 3` device lanes + host-only
    /// `DiscountOnlyRho`) `KernelId::UlStandardGreeks` at 10K and 100K policies
    /// × 1,000 scenarios × 360 months on local GPU (RTX 4090).
    ///
    /// Asserts 1-chunk GPU overhead `<= 2.2×` primal (`NFR-002`).
    #[test]
    #[ignore = "GPU hardware benchmark (10K/100K x 1,000s x 360m RTX 4090)"]
    fn benchmark_ul_greeks_10k_and_100k_1000s_rtx4090_overhead() {
        use std::time::Instant;

        let (adapter, backend) =
            crate::gpu::compute::gpu_context_info().expect("GPU adapter required for benchmark");
        let num_scenarios = 1_000_u32;
        let max_months = 360_u32;
        let total_ms = (max_months as usize) * (num_scenarios as usize);
        let years = AggregateReservePaths::num_years(max_months);
        let credited_mm: Vec<f32> = (0..total_ms)
            .map(|i| {
                let s = (i % num_scenarios as usize) as f64;
                let r_ann = 0.035 + 0.015 * ((s / 1_000.0) - 0.5);
                ((1.0 + r_ann).powf(1.0 / 12.0) - 1.0) as f32
            })
            .collect();
        let earned_mm = credited_mm.clone();
        let disc_ym = vec![0.042_f64; years * num_scenarios as usize];
        let paths = AggregateReservePaths::from_month_major(
            credited_mm,
            earned_mm,
            disc_ym,
            DiscountPathSource::Vm20Treasury105,
            num_scenarios,
            max_months,
        );
        let rate_src = UlGreeksRateSource::Prebuilt(&paths);
        let mort: Vec<f32> = (0..1440_u32)
            .map(|m| {
                let q = 0.0006 * 1.07_f64.powf(m as f64 / 12.0 - 30.0).clamp(0.2, 500.0);
                (1.0 - (1.0 - q.min(0.99)).powf(1.0 / 12.0)) as f32
            })
            .collect();
        let lapse = vec![(1.0 - (1.0 - 0.03_f64).powf(1.0 / 12.0)) as f32; 720];
        let cell = GpuCellTableInput {
            mortality_table: &mort,
            aux: AuxTableRefs {
                lapse_table: &lapse,
                ..AuxTableRefs::default()
            },
            coi_discount_rate_monthly: (1.03_f64).powf(1.0 / 12.0) - 1.0,
            expense_rate_monthly: 0.0005,
        };
        let one_chunk_cfg = UlGreeksConfig {
            enabled: true,
            sensitivities: vec![
                UlSensitivity::DiscountOnlyRho,
                UlSensitivity::FullAlRho,
                UlSensitivity::Mortality,
                UlSensitivity::Lapse,
            ],
            ..Default::default()
        };

        for num_policies in [10_000_usize, 100_000_usize] {
            let policies: Vec<GpuPolicyInput> = (0..num_policies)
                .map(|i| {
                    let age = 30 + (i % 35) as u32;
                    UlPolicyInputF64 {
                        account_value: 45_000.0 + (i % 50) as f64 * 1_500.0,
                        face_amount: 250_000.0,
                        premium_monthly: 400.0,
                        attained_age_months: age * 12,
                        remaining_months: (121 - age) * 12,
                        policy_month: (i % 60) as u32,
                        weight: 1.0,
                        table_cell_index: 0,
                        guaranteed_rate_monthly: (1.02_f64).powf(1.0 / 12.0) - 1.0,
                        premium_interval_months: 1,
                        ..Default::default()
                    }
                    .to_gpu_f32()
                })
                .collect();
            let config = GpuInnerLoopConfig {
                num_scenarios,
                max_months,
                corridor_factor: 1.5,
                cte_level: 0.70,
                basis: RegulatoryBasis::Vm20,
                timing: CashFlowTiming::BeginningOfMonth,
                starting_assets: StartingAssets::explicit(num_policies as f64 * 50_000.0),
                ..GpuInnerLoopConfig::default()
            };

            // Warmup both pipelines.
            let _ = run_gpu_inner_loop_ncf_multi_cell(&policies[..1024], &paths, &[cell], &config)
                .unwrap();
            let _ = run_ul_greeks_gpu_multi_cell(
                &policies[..1024],
                &rate_src,
                &[cell],
                &config,
                &one_chunk_cfg,
            )
            .unwrap();

            let t0 = Instant::now();
            let ncf_p = run_gpu_inner_loop_ncf_multi_cell(&policies, &paths, &[cell], &config)
                .expect("primal GPU run");
            let primal_res = aggregate_reserve_from_ncf(&ncf_p.aggregate_ncf, &paths, &config);
            let primal_ms = t0.elapsed().as_secs_f64() * 1_000.0;

            let t1 = Instant::now();
            let greeks_res = run_ul_greeks_gpu_multi_cell(
                &policies,
                &rate_src,
                &[cell],
                &config,
                &one_chunk_cfg,
            )
            .expect("1-chunk UL Greeks GPU run");
            let greeks_ms = t1.elapsed().as_secs_f64() * 1_000.0;

            let ratio = greeks_ms / primal_ms;
            println!(
                "T-209 UL GPU benchmark ({adapter} / {backend}) {num_policies}p x {num_scenarios}s x {max_months}m: \
                 primal={primal_ms:.1} ms, 1-chunk(4 sens)={greeks_ms:.1} ms, ratio={ratio:.2}x \
                 (res_primal={:.2}, res_greeks={:.2}, jumps={})",
                primal_res.stochastic_reserve, greeks_res.block_reserve, greeks_res.jump_events
            );
            assert!(
                ratio <= 2.2,
                "NFR-002 violated at {num_policies}p x {num_scenarios}s: ratio {ratio:.2}x > 2.2x"
            );
        }
    }
}
