//! Single-scenario projection orchestration pipeline.
//!
//! This is the main `run` subcommand: parse config, load data, build ALM
//! infrastructure, run projection, write results + ClickHouse transactions.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use actuarial_math::attribution::prebake_lapse_adjustments;
use actuarial_math::common::manifest::{write_manifest, write_monthly_results};
use actuarial_math::decrement::{LapseAdjustment, LapseTable};

use actuarial_math::product::ProductMappingConfig;
use insurance_core::alm::{AlmOrchestrator, AlmRunConfig};
use insurance_core::clickhouse_client::ClickhouseClient;
use insurance_core::clickhouse_streaming::{StreamingConfig, StreamingSender, TableSet};
use insurance_core::{ChartOfAccounts, PolicyMetadata, generated_to_clickhouse_transactions};

use rips::engine::{
    ProgressEvent, ProgressEventHandler, ProgressWriter, RunConfig,
    register_direction_change_detector,
};

use super::alm_setup::{apply_stochastic_factor_state, build_economic_scenario};
use super::contracts::Contract;
use super::engine_cache::EngineCache;
use super::pipeline::{
    ClickhouseSession, ManifestOutcome, PhaseTimings, PostMarchEvidence, PreReplayControlInput,
    PrepareAlmRunRequest, PreparedManifestContext, PreparedRun, RunAssuranceOutcome,
    SingleScenarioEvidenceInput, build_single_run_accounting_verification,
    collect_single_scenario_post_march_evidence, finalize_post_march_controls,
    fold_pre_march_warnings_into_rollup, load_and_validate_run_config_with_raw,
    prepare_pre_replay_controls, report_error_diagnostics_from_rollup, timing_breakdown,
    validate_economic_scenario_equity_returns, with_prepared_alm_run,
};
use actuarial_math::product::add_months_to_date;

use super::util::{self, build_alm_account_mappings, build_product_account_mappings};
use insurance_core::alm::transaction_generator::reserve_entries;

/// Apply `RunConfig` outer-loop assumption overrides into the composable
/// (assembled) assumptions so they actually reach the ALM block projection
/// (issues #93 / #95). The legacy `build_alm_setup` path applies
/// `mortality_multiplier` / `credited_rate_override` via its `outer_mortality` /
/// `credited_rate` args already; this closes the same gap on the composable path
/// (the default for inforce + bundle runs). `lapse_scale` is applied here via the
/// shared `scale_lapse_table` helper, the same helper the legacy outer path uses
/// when wiring its outer lapse — so both paths scale lapse identically.
///
/// `mortality` and `lapse` are behind `Arc`, so each override rebuilds the `Arc`
/// rather than mutating in place. Applied to the OUTER assumptions only —
/// inner-loop reserve bases keep their own mortality (matching legacy scope).
/// Scale a lapse table by `lapse_scale` (multiplicative prebake) — the lapse-side
/// parallel to `MortalityAssumptionSet::with_overall_factor`. Shared by the
/// composable (`apply_outer_assumption_overrides`) and legacy (`build_alm_setup`) outer
/// paths so both scale lapse identically. Returns `None` on prebake failure
/// (logged), leaving the caller's lapse unscaled.
pub(crate) fn scale_lapse_table(table: &LapseTable, scale: f64) -> Option<LapseTable> {
    let adj = LapseAdjustment::multiplicative("lapse_scale".to_string(), scale);
    match prebake_lapse_adjustments(table, &[adj]) {
        Ok(baked) => Some(baked),
        Err(e) => {
            tracing::warn!(error = %e, "lapse_scale prebake failed; lapse left unscaled");
            None
        }
    }
}

/// Report a ClickHouse persistence failure that does not fail the run.
///
/// A failed insert is deliberately non-fatal: a projection can take a long time
/// and a transient ClickHouse outage should not discard the compute. But it must
/// not be invisible either. Before this existed, the failure went only to
/// `tracing::warn!` on stderr, while the structured event stream showed
/// "Writing N transactions to ClickHouse" followed by a clean `run_completed` —
/// so a coordinator consuming the JSONL recorded a successful run whose rows do
/// not exist. That happened for real: 19,620 entries were lost to a stale
/// `CLICKHOUSE_URL` while the engine reported success and exited 0.
///
/// Emitting `ValidationError` puts it in the stream without changing the run's
/// outcome. The Go side writes a `run_errors` row for it (REQ-010) and logs it,
/// but does not fail the job, and `run_completed`'s status string is untouched —
/// the portal compares it literally.
pub(crate) fn report_persistence_failure(
    writer: &ProgressWriter,
    sink: &str,
    rows: usize,
    error: &str,
) {
    tracing::warn!(sink, rows, error, "ClickHouse insert failed");
    writer.validation_error(&format!(
        "ClickHouse insert failed for {sink}: {rows} row(s) were generated but not \
         persisted, so they are absent from the ledger. The run itself completed. \
         Error: {error}"
    ));
}

/// Variant of [`report_persistence_failure`] for streaming initialization or
/// drainer task failures where an exact row count is not available.
fn report_provenance_result(
    res: Result<
        std::collections::BTreeMap<String, actuarial_math::gpvad::AggregateReserveProvenance>,
        insurance_core::alm::EvidenceLockPoisoned,
    >,
    writer: &ProgressWriter,
) -> Result<std::collections::BTreeMap<String, actuarial_math::gpvad::AggregateReserveProvenance>, u8>
{
    res.map_err(|err| {
        writer.validation_error(&format!("stochastic reserve provenance unavailable: {err}"));
        1
    })
}

fn report_persistence_failure_uncounted(writer: &ProgressWriter, sink: &str, error: &str) {
    tracing::warn!(sink, error, "ClickHouse persistence failed");
    writer.validation_error(&format!(
        "ClickHouse persistence failed for {sink}: rows were generated but not \
         persisted, so they are absent from the ledger. The run itself completed. \
         Error: {error}"
    ));
}

/// Wire per-month tracestore streaming handlers onto `orchestrator` using an
/// injected [`ClickhouseClient`] (shared `Arc<ClickhouseClientImpl>` in
/// production, mock client in unit tests). Routes initialization errors
/// through [`report_persistence_failure_uncounted`] so a broken tracestore
/// setup is never silent on the JSONL progress stream.
#[cfg(test)]
#[expect(clippy::too_many_arguments)]
fn init_tracestore_streaming<C>(
    client_result: anyhow::Result<Arc<C>>,
    rt_handle: &tokio::runtime::Handle,
    ts_cfg: &rips::engine::TracestoreConfig,
    streaming_cfg: StreamingConfig,
    ch_trace_active: bool,
    run_uuid: uuid::Uuid,
    orchestrator: &mut AlmOrchestrator,
    policy_to_block: &Arc<HashMap<String, String>>,
    trace_collector: Option<&actuarial_math::trace::TraceCollector>,
    writer: &ProgressWriter,
) -> Option<StreamingSender>
where
    C: ClickhouseClient + Send + Sync + 'static,
{
    init_tracestore_streaming_with_audit(
        client_result,
        rt_handle,
        ts_cfg,
        streaming_cfg,
        ch_trace_active,
        run_uuid,
        orchestrator,
        policy_to_block,
        trace_collector,
        writer,
        None,
    )
}

#[expect(clippy::too_many_arguments)]
fn init_tracestore_streaming_with_audit<C>(
    client_result: anyhow::Result<Arc<C>>,
    rt_handle: &tokio::runtime::Handle,
    ts_cfg: &rips::engine::TracestoreConfig,
    streaming_cfg: StreamingConfig,
    ch_trace_active: bool,
    run_uuid: uuid::Uuid,
    orchestrator: &mut AlmOrchestrator,
    policy_to_block: &Arc<HashMap<String, String>>,
    trace_collector: Option<&actuarial_math::trace::TraceCollector>,
    writer: &ProgressWriter,
    valuation_audit: Option<(
        Arc<crate::valuation_cohorts::ValuationVerificationSeed>,
        Arc<std::sync::Mutex<crate::valuation_cohorts::BreakdownAuditAccumulator>>,
    )>,
) -> Option<StreamingSender>
where
    C: ClickhouseClient + Send + Sync + 'static,
{
    let client = match client_result {
        Ok(c) => c,
        Err(err) => {
            report_persistence_failure_uncounted(writer, "tracestore", &err.to_string());
            return None;
        }
    };

    let sender = StreamingSender::new(rt_handle, client, streaming_cfg);

    if ts_cfg.write_block_asset_monthly {
        orchestrator.add_event_handler(Arc::new(
            crate::tracestore_handler::BlockAssetStreamingHandler::new(run_uuid, sender.handle()),
        ));
    }

    if ts_cfg.write_block_liability_monthly {
        orchestrator.add_event_handler(Arc::new(
            crate::tracestore_handler::BlockLiabilityStreamingHandler::new(
                run_uuid,
                sender.handle(),
            ),
        ));
    }

    if ts_cfg.write_monthly_periods || ts_cfg.write_reserve_breakdowns {
        let mut handler = crate::tracestore_handler::AuditPeriodStreamingHandler::new(
            run_uuid,
            sender.handle(),
            ts_cfg.write_monthly_periods,
            ts_cfg.write_reserve_breakdowns,
            Arc::clone(&orchestrator.audit_periods),
            Arc::clone(&orchestrator.audit_reserve_breakdowns),
            Arc::clone(&orchestrator.audit_reserve_provenance),
            Arc::clone(policy_to_block),
        );
        if let Some((seed, acc)) = valuation_audit {
            handler = handler.with_valuation_audit(seed, acc);
        }
        orchestrator.add_event_handler(Arc::new(handler));
    }

    if ch_trace_active && let Some(collector) = trace_collector {
        let engine_version = {
            use crate::build_info::BuildInfoExt as _;
            crate::build_info::BuildInfo::current().engine_version_key()
        };
        orchestrator.add_event_handler(Arc::new(
            crate::tracestore_handler::TraceValueStreamingHandler::new(
                run_uuid,
                engine_version,
                sender.handle(),
                collector.clone(),
            ),
        ));
    }

    Some(sender)
}

/// Drive `StreamingSender::finish_counted` to completion and surface any
/// drainer failure onto `writer` as a `ValidationError` event.
fn finish_tracestore_streaming(
    rt: &tokio::runtime::Runtime,
    sender: StreamingSender,
    writer: &ProgressWriter,
    run_id: &str,
) {
    let drain_started = Instant::now();
    match rt.block_on(sender.finish_counted()) {
        Ok(()) => tracing::info!(
            target: "tracestore",
            run_id = %run_id,
            duration_ms = drain_started.elapsed().as_millis() as u64,
            "tracestore streaming flush completed"
        ),
        Err((failed_rows, e)) => {
            let err_str = e.to_string();
            if failed_rows > 0 {
                report_persistence_failure(writer, "tracestore", failed_rows, &err_str);
            } else {
                report_persistence_failure_uncounted(writer, "tracestore", &err_str);
            }
        }
    }
}

/// Shared run-level metadata passed to each projection pipeline stage.
struct RunContext {
    run_id: String,
    run_uuid: uuid::Uuid,
    raw_run_config_json: String,
    run_config: RunConfig,
    data_dir: PathBuf,
    output_dir: PathBuf,
    dry_run: bool,
    write_monthly_json: bool,
    total_start: Instant,
    writer: Arc<ProgressWriter>,
}

/// Release dominant owned observation and diagnostic buffers in parallel when
/// `parallel` is explicitly enabled by `run_config.parallel` (`#760`).
///
/// Called outside the serial `ComponentTimer` so wall and worker-CPU samples
/// remain disjoint when merged into `teardown_post_output`.
fn teardown_post_output_evidence(
    parallel: bool,
    result: &mut insurance_core::alm::AlmRunResult,
    telemetry: &TelemetryHandles,
) -> insurance_core::alm::ComponentTiming {
    let mut timing = insurance_core::alm::ComponentTiming::skipped();
    if parallel {
        timing.merge(&insurance_core::alm::drop_evidence_in_parallel(
            std::mem::take(&mut result.population_observations),
        ));
        timing.merge(&insurance_core::alm::drop_evidence_in_parallel(
            std::mem::take(&mut result.contract_value_observations),
        ));
        timing.merge(&insurance_core::alm::drop_evidence_in_parallel(
            std::mem::take(&mut result.reinsurance_observations),
        ));
        timing.merge(&insurance_core::alm::drop_evidence_in_parallel(
            telemetry.diagnostics_collector.take_diagnostics(),
        ));
    }
    timing
}

/// Telemetry & audit handles collected during the ALM march and flushed at end-of-run.
struct TelemetryHandles {
    direction_change_emitter: Option<Arc<rips::engine::WriterDirectionChangeEmitter>>,
    diagnostics_collector: insurance_core::diagnostics::DiagnosticCollector,
    trace_collector: Option<actuarial_math::trace::TraceCollector>,
}

/// Setup-time warnings collected before the ALM march starts.
struct SetupDiagnostics<'a> {
    admin_mismatches: &'a [String],
    naer_divergences: &'a [crate::assets::NaerDivergence],
    phny: &'a [insurance_core::alm::reinvestment::PhnyFlag],
}

/// Stage 3b: Record setup-time diagnostics (fixed-annuity admin mismatches,
/// NAER divergences, AG 53 PHNY review flags) onto the run's collector.
fn record_setup_diagnostics(
    setup_diags: SetupDiagnostics<'_>,
    diagnostics_collector: &insurance_core::diagnostics::DiagnosticCollector,
) {
    for m in setup_diags.admin_mismatches {
        diagnostics_collector.record(insurance_core::diagnostics::Diagnostic {
            severity: insurance_core::diagnostics::Severity::Warning,
            category: insurance_core::diagnostics::DiagnosticCategory::AdminValueMismatch,
            context: insurance_core::diagnostics::DiagnosticContext {
                component: Some(insurance_core::diagnostics::Component::ProjectionEngine),
                ..Default::default()
            },
            message: m.clone(),
        });
    }

    for d in setup_diags.naer_divergences {
        diagnostics_collector.record(insurance_core::diagnostics::Diagnostic {
            severity: insurance_core::diagnostics::Severity::Warning,
            category: insurance_core::diagnostics::DiagnosticCategory::AssumptionOutOfRange,
            context: insurance_core::diagnostics::DiagnosticContext {
                component: Some(insurance_core::diagnostics::Component::AlmAssetModel),
                ..Default::default()
            },
            message: d.warning_message(),
        });
    }

    for f in setup_diags.phny {
        diagnostics_collector.record(insurance_core::diagnostics::Diagnostic {
            severity: insurance_core::diagnostics::Severity::Warning,
            category: insurance_core::diagnostics::DiagnosticCategory::PhnyReviewThreshold,
            context: insurance_core::diagnostics::DiagnosticContext {
                component: Some(insurance_core::diagnostics::Component::AlmAssetModel),
                ..Default::default()
            },
            message: format!("{}: {} — AG 53 review threshold", f.key(), f.summary()),
        });
    }
}

/// Stage 4: Build and write the run manifest (plus optional monthly results JSON)
/// via the shared [`PreparedManifestContext::build_manifest`] assembly.
#[expect(clippy::too_many_arguments)]
fn write_manifest_and_monthly_results(
    ctx: &RunContext,
    result: &insurance_core::alm::AlmRunResult,
    manifest_ctx: &mut PreparedManifestContext<'_>,
    total_policies: usize,
    blocks_processed: usize,
    audit_count: usize,
    threshold_breaches: Vec<actuarial_math::common::manifest::ThresholdBreach>,
    aggregate_stochastic_reserve: std::collections::BTreeMap<
        String,
        actuarial_math::gpvad::AggregateReserveProvenance,
    >,
    post_march_evidence: &PostMarchEvidence,
    replay_provenance: Option<&actuarial_math::common::ReplayProvenance>,
    assurance: &RunAssuranceOutcome,
) -> Result<(), u8> {
    ctx.writer
        .phase("writing_results", "Writing manifest and monthly results");

    let captured_tables = ctx.run_config.tracestore.as_ref().map(|t| {
        let mut names = Vec::new();
        if t.write_monthly_periods {
            names.push("policy_monthly_period".to_string());
        }
        if t.write_reserve_breakdowns {
            names.push("policy_reserve_breakdown".to_string());
        }
        if t.write_block_asset_monthly {
            names.push("block_asset_monthly".to_string());
        }
        if t.write_block_liability_monthly {
            names.push("block_liability_monthly".to_string());
        }
        if t.write_block_scenario_reserve {
            names.push("block_scenario_reserve".to_string());
        }
        if t.write_calculation_trace {
            names.push("policy_calculation_trace".to_string());
        }
        names
    });

    let manifest = match manifest_ctx.build_manifest(ManifestOutcome {
        total_policies,
        blocks_processed,
        captured_tables,
        threshold_breaches,
        aggregate_stochastic_reserve,
        phny_diagnostics: vec![(0, result.diagnostics.as_slice())],
        va_greeks: result
            .block_results
            .values()
            .flatten()
            .filter_map(|m| m.va_greeks.as_ref())
            .flat_map(|map| map.values())
            .collect(),
        ul_greeks: result
            .block_results
            .values()
            .flatten()
            .filter_map(|m| m.ul_greeks.as_ref())
            .flat_map(|map| map.values())
            .collect(),
        krd_optimization: result.krd_optimization.clone(),
        hedge_summary: actuarial_math::common::HedgeSummaryOutcome::SingleScenario(
            result.hedge_summary.clone(),
        ),
        reinsurance_summary: actuarial_math::common::ReinsuranceSummaryOutcome::SingleScenario(
            result.reinsurance_summary.clone(),
        ),
        include_setup_warning_counts: false,
        post_march_evidence,
        replay_provenance,
        assurance: Some(assurance.clone()),
    }) {
        Ok(m) => m,
        Err(e) => {
            ctx.writer.emit(&ProgressEvent::RunFailed {
                run_id: ctx.run_id.clone(),
                error: format!("Failed to build manifest inputs: {}", e),
                elapsed_ms: ctx.total_start.elapsed().as_millis() as u64,
            });
            return Err(2);
        }
    };

    if let Err(e) = write_manifest(&manifest, &ctx.output_dir) {
        ctx.writer.emit(&ProgressEvent::RunFailed {
            run_id: ctx.run_id.clone(),
            error: format!("Failed to write manifest: {}", e),
            elapsed_ms: ctx.total_start.elapsed().as_millis() as u64,
        });
        return Err(2);
    }

    if ctx.write_monthly_json
        && let Err(e) = write_monthly_results(&ctx.run_id, &result.block_results, &ctx.output_dir)
    {
        ctx.writer.emit(&ProgressEvent::RunFailed {
            run_id: ctx.run_id.clone(),
            error: format!("Failed to write monthly results: {}", e),
            elapsed_ms: ctx.total_start.elapsed().as_millis() as u64,
        });
        return Err(2);
    }

    if audit_count > 0 {
        ctx.writer.phase(
            "audit",
            &format!("Writing audit detail for {} policies", audit_count),
        );
    }

    Ok(())
}

/// Whether `rips-engine` should probe for a local GPU and attach a
/// [`insurance_core::alm::LocalDispatcher`].
///
/// Explicit opt-in (`use_gpu == Some(true)`) so an identical `RunConfig` with
/// `use_gpu` omitted produces identical `FullEngine` reserves on both GPU and
/// CPU-only machines.
pub(crate) fn should_auto_attach_local_gpu(run_config: &RunConfig) -> bool {
    run_config.remote_workers.is_none()
        && run_config
            .inner_loop
            .as_ref()
            .and_then(|il| il.stochastic.as_ref())
            .is_some()
        && run_config.use_gpu == Some(true)
}

fn build_gpu_dispatch_provenance(
    probe: Option<actuarial_math::gpu::GpuDeviceInfo>,
    selection: Option<actuarial_math::gpu::GpuBackendSelection>,
    full_mechanics_horizon_months: Option<u32>,
) -> actuarial_math::common::GpuDispatchProvenance {
    let (enabled_backends, wgpu_backend_override) = match selection {
        Some(sel) => (Some(sel.enabled_backends), sel.wgpu_backend_override),
        None => (None, None),
    };
    let (attached, backend, device) = match probe {
        Some(info) => (true, Some(info.backend), Some(info.device)),
        None => (false, None, None),
    };
    actuarial_math::common::GpuDispatchProvenance {
        requested: true,
        attached,
        backend,
        device,
        full_mechanics_horizon_months,
        enabled_backends,
        wgpu_backend_override,
    }
}

/// Probe local GPU hardware and return [`GpuDispatchProvenance`] for an explicit
/// `use_gpu == Some(true)` request.
pub(crate) fn probe_local_gpu_provenance(
    full_mechanics_horizon_months: Option<u32>,
) -> actuarial_math::common::GpuDispatchProvenance {
    build_gpu_dispatch_provenance(
        actuarial_math::gpu::gpu_probe(),
        actuarial_math::gpu::gpu_backend_selection(),
        full_mechanics_horizon_months,
    )
}

/// Probe for a local hardware GPU and attach a [`insurance_core::alm::LocalDispatcher`]
/// when `use_gpu: true` was explicitly requested, returning the
/// [`actuarial_math::common::GpuDispatchProvenance`] to record on `RunManifest`.
pub(crate) fn maybe_attach_local_gpu_dispatcher(
    orchestrator: insurance_core::alm::AlmOrchestrator,
    full_mechanics_horizon_months: Option<u32>,
) -> (
    insurance_core::alm::AlmOrchestrator,
    actuarial_math::common::GpuDispatchProvenance,
) {
    let probe = actuarial_math::gpu::gpu_probe();
    let prov = build_gpu_dispatch_provenance(
        probe,
        actuarial_math::gpu::gpu_backend_selection(),
        full_mechanics_horizon_months,
    );
    if prov.attached {
        tracing::info!(
            backend = prov.backend.as_deref().unwrap_or(""),
            device = prov.device.as_deref().unwrap_or(""),
            "local GPU reserve dispatch enabled",
        );
        (
            orchestrator.with_reserve_dispatcher(std::sync::Arc::new(
                insurance_core::alm::LocalDispatcher::default().with_use_gpu(true),
            )),
            prov,
        )
    } else {
        tracing::warn!(
            "use_gpu=true requested, but no GPU adapter was detected (or binary was \
             built without --features gpu); stochastic reserves will use CPU FullEngine",
        );
        (orchestrator, prov)
    }
}

pub(crate) fn run_projection(
    config_path: PathBuf,
    data_dir: PathBuf,
    output_dir: PathBuf,
    dry_run: bool,
    write_monthly_json: bool,
    job_id: Option<String>,
    reconciliation_mode_override: Option<actuarial_math::common::ReconciliationMode>,
) -> ExitCode {
    let mut cache = EngineCache::new_single_shot();
    ExitCode::from(run_projection_with_cache(
        config_path,
        data_dir,
        output_dir,
        dry_run,
        write_monthly_json,
        job_id,
        reconciliation_mode_override,
        &mut cache,
    ))
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn run_projection_with_cache(
    config_path: PathBuf,
    data_dir: PathBuf,
    output_dir: PathBuf,
    dry_run: bool,
    write_monthly_json: bool,
    job_id: Option<String>,
    reconciliation_mode_override: Option<actuarial_math::common::ReconciliationMode>,
    cache: &mut EngineCache,
) -> u8 {
    let total_start = Instant::now();
    let writer = Arc::new(ProgressWriter::new());

    // ── Stage 0: Parse & validate config (shared pipeline) ────────
    let (mut run_config, raw_run_config_json) =
        match load_and_validate_run_config_with_raw(&config_path) {
            Ok(pair) => pair,
            Err(e) => {
                writer.validation_error(&format!("{e:#}"));
                return 1;
            }
        };
    if let Some(mode) = reconciliation_mode_override {
        run_config.reconciliation_mode = Some(mode);
    }

    let run_uuid = uuid::Uuid::new_v4();
    let run_id = run_uuid.to_string();
    let ctx = RunContext {
        run_id: run_id.clone(),
        run_uuid,
        raw_run_config_json,
        run_config,
        data_dir,
        output_dir,
        dry_run,
        write_monthly_json,
        total_start,
        writer,
    };

    // ── Shared ALM preparation (Stages 1..3 + validation) ─────────
    with_prepared_alm_run(
        PrepareAlmRunRequest {
            run_id: ctx.run_id.clone(),
            run_config: &ctx.run_config,
            data_dir: &ctx.data_dir,
            job_id,
            total_start: ctx.total_start,
            writer: &ctx.writer,
            load_audit_set: true,
            month0_curve: None,
            emit_orchestrator_phase: true,
            is_multi_scenario: false,
        },
        cache,
        |prepared| execute_prepared_projection(&ctx, prepared),
    )
}

fn execute_prepared_projection(ctx: &RunContext, prepared: PreparedRun<'_>) -> u8 {
    let PreparedRun {
        contracts,
        audit_set,
        product_codes_by_product,
        blocks,
        asset_models,
        strategies,
        assumptions_by_product,
        inner_loop_configs,
        inner_stochastic,
        mut orchestrator,
        use_bonds,
        fallback_seed,
        data_loading_elapsed,
        projection_start,
        admin_mismatches,
        naer_divergences,
        phny,
        chart,
        policy_coverage,
        block_policies,
        mut manifest_ctx,
        product_mapping_config,
        recorded_inputs,
        narrow_static_blobs,
        static_load_metrics,
    } = prepared;

    let run_config = &ctx.run_config;
    let writer = &ctx.writer;
    let dry_run = ctx.dry_run;
    let write_monthly_json = ctx.write_monthly_json;
    let audit_count = audit_set.len();

    let mut config = AlmRunConfig {
        projection_months: run_config.projection_months,
        seed_credited_rate: fallback_seed,
        economic_scenario: build_economic_scenario(run_config.projection_months, use_bonds),
        projection_start_date: run_config.projection_date,
    };
    if let Err(err) = validate_economic_scenario_equity_returns(
        run_config,
        "deterministic projection",
        &config.economic_scenario,
    ) {
        writer.validation_error(&err);
        return 1;
    }
    // VR-6 wiring: anchor outer CIR factor state at the template's
    // initial factors (no-op when no stochastic config).
    apply_stochastic_factor_state(&mut config.economic_scenario, inner_stochastic);

    if !audit_set.is_empty() {
        orchestrator.set_audit_policies(audit_set.clone());
    }

    // Determine whether to attach a TraceCollector for this run (B8: single
    // ClickHouse tracestore writer; legacy JSONL trace writer retired).
    let trace_plan = derive_trace_gate_plan(run_config.tracestore.as_ref(), dry_run);

    // Hoist policy -> block_id lookup once from the assembled BlockStates so
    // CH trace filters and AuditPeriodStreamingHandler agree on real block_ids (#295).
    let policy_to_block = std::sync::Arc::new(insurance_core::build_policy_to_block_map(&blocks));

    // CH trace: strict opt-in gate (write_calculation_trace == true and !dry_run).
    let trace_collector = if trace_plan.attach_collector {
        build_trace_collector(run_config, &contracts, &audit_set, &policy_to_block)
    } else {
        None
    };

    if let Some(ref collector) = trace_collector {
        orchestrator.set_trace_collector(collector.clone());

        for s in &manifest_ctx.solved_premiums {
            let mut rec = actuarial_math::trace::CalculationRecord::leaf(
                s.policy_id.clone(),
                1,
                "solved_endowment_premium",
                s.solved_premium,
                actuarial_math::trace::CyclePhase::Assumption,
                actuarial_math::ProjectionBasis::Current,
            );
            rec.note = Some(format!(
                "SolveToMaturity bisection: {} iterations, bracket [{:.2}, {:.2}], final residual {:.4}{}",
                s.iterations,
                s.lower_bound,
                s.upper_bound,
                s.final_residual,
                if s.achieved_endowment {
                    ""
                } else {
                    " — NOT achieved within §7702 cap"
                },
            ));
            collector.record(rec);
        }
    }

    let progress_handler = Arc::new(ProgressEventHandler::new(writer.clone()));
    orchestrator.add_event_handler(progress_handler);

    let direction_change_emitter =
        register_direction_change_detector(run_config, writer.clone(), &mut orchestrator);

    // ── Tracestore streaming setup (Plan 2 Phase 2a/2b) ───────────
    let ch_session = match ClickhouseSession::connect_preflight(ctx.dry_run, &ctx.writer) {
        Ok(s) => s,
        Err(code) => return code,
    };

    let breakdown_audit_acc = Arc::new(std::sync::Mutex::new(
        crate::valuation_cohorts::BreakdownAuditAccumulator::default(),
    ));
    let mut ts_sender: Option<StreamingSender> = match (
        run_config.tracestore.as_ref(),
        trace_plan.streaming_tables,
        ch_session.as_ref(),
    ) {
        (Some(ts_cfg), Some(tables), Some(ch)) => {
            let cfg = StreamingConfig {
                tables,
                ..StreamingConfig::default()
            };
            init_tracestore_streaming_with_audit(
                Ok(Arc::clone(&ch.client)),
                ch.rt.handle(),
                ts_cfg,
                cfg,
                trace_plan.ch_trace_active,
                ctx.run_uuid,
                &mut orchestrator,
                &policy_to_block,
                trace_collector.as_ref(),
                writer,
                Some((
                    Arc::clone(&manifest_ctx.valuation_seed),
                    Arc::clone(&breakdown_audit_acc),
                )),
            )
        }
        _ => None,
    };

    // ── Run projection ────────────────────────────────────────────
    writer.phase(
        "projection",
        &format!(
            "Starting ALM projection ({} months, {} blocks, {} policies)",
            run_config.projection_months,
            blocks.len(),
            contracts.len()
        ),
    );

    let diagnostics_collector = insurance_core::diagnostics::DiagnosticCollector::new();
    for (category, &count) in &manifest_ctx.setup_degradations {
        diagnostics_collector.record(insurance_core::diagnostics::Diagnostic {
            severity: insurance_core::diagnostics::Severity::Warning,
            category: insurance_core::diagnostics::DiagnosticCategory::AssumptionsMissing,
            context: insurance_core::diagnostics::DiagnosticContext::alm("setup", 0),
            message: format!(
                "in-force setup fallback '{category}' triggered for {count} contract(s)"
            ),
        });
    }
    record_setup_diagnostics(
        SetupDiagnostics {
            admin_mismatches: &admin_mismatches,
            naer_divergences: &naer_divergences,
            phny: &phny,
        },
        &diagnostics_collector,
    );

    let setup_elapsed = projection_start.elapsed();
    let result = orchestrator.run_with_diagnostics_consuming(
        blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        inner_loop_configs.as_ref(),
        None,
        &diagnostics_collector,
    );
    let post_march_timer = insurance_core::alm::ComponentTimer::start();
    let march_elapsed = result.elapsed;
    let reserve_firing_elapsed = result.reserve_elapsed;
    let reserve_timing_split = result.reserve_timing_split;
    let block_month_elapsed = result.block_month_elapsed;
    let liability_step_elapsed = result.liability_step_elapsed;
    let assurance_capture_elapsed = result.assurance_capture_elapsed;

    let total_policies = contracts.len();
    let blocks_processed = result.block_results.len();

    let threshold_breaches = if let Some(thresholds_cfg) = run_config.error_thresholds.as_ref() {
        compute_threshold_breaches(
            &diagnostics_collector,
            thresholds_cfg,
            total_policies,
            run_config.projection_months,
        )
    } else {
        Vec::new()
    };

    // ── Shared post-march rollup, threshold monitor & control evaluation ──
    let post_threshold_diags = diagnostics_collector.snapshot();
    let (mut diagnostic_rollup, failed_policy_ids) =
        insurance_core::diagnostics::rollup_scenario_diagnostics(
            &post_threshold_diags,
            Some(&block_policies),
        );
    insurance_core::diagnostics::apply_monthly_diagnostic_counts(
        &mut diagnostic_rollup,
        &result.monthly_diagnostic_counts,
    );
    fold_pre_march_warnings_into_rollup(
        &mut diagnostic_rollup,
        &manifest_ctx.load_degradations,
        &manifest_ctx.unsupported_warnings,
        &manifest_ctx.setup_degradations,
        &admin_mismatches,
        &naer_divergences,
        &phny,
        false,
    );
    let failed_policies = if diagnostic_rollup.has_errors() && failed_policy_ids.is_empty() {
        total_policies
    } else {
        failed_policy_ids.len().min(total_policies)
    };
    let successful_policies = total_policies.saturating_sub(failed_policies);

    // Unconditionally surface Error/Critical diagnostics before any persistence
    // (covering --dry-run, non-ClickHouse runs, and ClickHouse runs alike).
    report_error_diagnostics_from_rollup(writer, &diagnostic_rollup);

    let _audit_periods = std::mem::take(
        &mut *orchestrator
            .audit_periods
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    );
    let audit_reserve_breakdowns = std::mem::take(
        &mut *orchestrator
            .audit_reserve_breakdowns
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    );
    let aggregate_stochastic_reserve =
        match report_provenance_result(orchestrator.take_stochastic_reserve_provenance(), writer) {
            Ok(prov) => prov,
            Err(code) => return code,
        };
    let drained_acc = std::mem::take(
        &mut *breakdown_audit_acc
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    );
    let acc_run = match build_single_run_accounting_verification(
        &result,
        product_mapping_config.as_deref(),
        &chart,
        0,
        run_config.projection_date,
        &product_codes_by_product,
        &manifest_ctx.numerical_policy,
    ) {
        Ok(run) => run,
        Err(e) => {
            writer.validation_error(&format!("accounting verification failed: {e}"));
            return 1;
        }
    };
    let post_march_evidence =
        match collect_single_scenario_post_march_evidence(SingleScenarioEvidenceInput {
            run_config,
            result: &result,
            valuation_seed: &manifest_ctx.valuation_seed,
            breakdown_audit_acc: drained_acc,
            audit_reserve_breakdowns: &audit_reserve_breakdowns,
            numerical_policy: &manifest_ctx.numerical_policy,
            accounting_report: acc_run.report,
        }) {
            Ok(ev) => ev,
            Err(msg) => {
                writer.validation_error(&msg);
                return 1;
            }
        };
    let rec_mode = run_config.reconciliation_mode.unwrap_or_default();
    let accounting_mode = post_march_evidence.accounting_mode();
    let accounting_evaluated = if accounting_mode.is_some() {
        acc_run.retained.clone()
    } else {
        Vec::new()
    };
    let gpu_routing = post_march_evidence.gpu_routing.clone();
    let family_modes = post_march_evidence.family_reconciliation_modes.clone();
    let scenario_coverage = {
        let mut ledger = actuarial_math::common::IdCoverageLedger::freeze([0u32])
            .expect("single-scenario ID [0] is unique");
        ledger.record_completed(0u32);
        ledger.finalize()
    };
    let pre_controls = prepare_pre_replay_controls(PreReplayControlInput {
        run_config,
        total_policies,
        policy_coverage: &policy_coverage,
        scenario_coverage: &scenario_coverage,
        diagnostic_rollup: &diagnostic_rollup,
        threshold_breaches: &threshold_breaches,
        failed_policies,
        incomplete_scenario_ids: &[],
        has_reinsurance_provenance: manifest_ctx.reinsurance.is_some(),
        assumption_dispositions: manifest_ctx.assumption_dispositions.as_mut(),
        resolved_valuation_rules: &manifest_ctx.resolved_valuation_rules,
        valuation_seed: &manifest_ctx.valuation_seed,
        numerical_policy: Some(&manifest_ctx.numerical_policy),
        post_march_evidence: &post_march_evidence,
    });

    let persist_manifest = !dry_run || write_monthly_json;
    let mut replay_provenance = None;
    let mut replay_capture_metrics = None;
    if persist_manifest {
        let out_sum = crate::replay::output_summary_from_projection(
            total_policies,
            successful_policies,
            failed_policies,
            0,
            blocks_processed,
            &result.block_results,
        );
        match crate::replay::capture_carrier_replay_bundle(crate::replay::CaptureReplayBundleArgs {
            run_id: &ctx.run_id,
            run_mode: "projection",
            raw_run_config_json: &ctx.raw_run_config_json,
            run_config,
            data_dir: &ctx.data_dir,
            output_dir: &ctx.output_dir,
            scenario_dir: None,
            contracts: &contracts,
            db_vul_alloc_map: None,
            recorded_inputs,
            narrow_static_blobs,
            numerical_policy: &manifest_ctx.numerical_policy,
            gpu_dispatch: manifest_ctx.gpu_dispatch.as_ref(),
            post_march_evidence: &post_march_evidence,
            scenario_credit_spread: None,
            control_evidence_digest: Some(pre_controls.control_evidence_digest.clone()),
            output_summary: out_sum,
            static_load_metrics: Some(&static_load_metrics),
        }) {
            Ok(captured) => {
                replay_provenance = Some(captured.provenance);
                replay_capture_metrics = Some(Box::new(captured.metrics));
            }
            Err(e) => {
                writer.emit(&ProgressEvent::RunFailed {
                    run_id: ctx.run_id.clone(),
                    error: format!("Failed to capture replay bundle: {e}"),
                    elapsed_ms: ctx.total_start.elapsed().as_millis() as u64,
                });
                return 2;
            }
        }
    }

    let (result_quality, publication_status, control_report) = finalize_post_march_controls(
        pre_controls,
        replay_provenance.as_ref(),
        !persist_manifest,
        run_config.research_exception.as_ref(),
    );
    let assurance = RunAssuranceOutcome {
        successful_policies,
        failed_policies,
        result_quality,
        publication_status,
        diagnostic_rollup,
        policy_coverage,
        scenario_coverage,
        control_report,
        completeness_disclosure: None,
    };

    let post_march_timing = post_march_timer.finish();
    let reconcile_elapsed = result.reconcile_elapsed + post_march_timing.wall;

    // ── Teardown (part 1: drop orchestrator before streaming drain so the channel sender sees EOF)
    let teardown_p1_timer = insurance_core::alm::ComponentTimer::start();
    drop(orchestrator);
    let teardown_p1_timing = teardown_p1_timer.finish();
    let mut teardown_elapsed = teardown_p1_timing.wall;

    // ── Write results ─────────────────────────────────────────────
    let output_start = Instant::now();

    if (!dry_run || write_monthly_json)
        && let Err(code) = write_manifest_and_monthly_results(
            ctx,
            &result,
            &mut manifest_ctx,
            total_policies,
            blocks_processed,
            audit_count,
            threshold_breaches,
            aggregate_stochastic_reserve,
            &post_march_evidence,
            replay_provenance.as_ref(),
            &assurance,
        )
    {
        return code;
    }

    // ── Write transactions & telemetry to ClickHouse ────────────────
    let mut total_transactions = 0;
    let mut ledger_write_elapsed = Duration::ZERO;
    let telemetry = TelemetryHandles {
        direction_change_emitter,
        diagnostics_collector,
        trace_collector,
    };

    if let Some(ch) = ch_session.as_ref() {
        match persist_clickhouse_transactions(
            ctx,
            ch,
            &chart,
            &result,
            &product_codes_by_product,
            product_mapping_config.as_deref(),
        ) {
            Ok((tx_count, elapsed)) => {
                total_transactions = tx_count;
                ledger_write_elapsed = elapsed;
            }
            Err(code) => return code,
        }
        persist_clickhouse_telemetry_and_catalog(ctx, ch, &result, &telemetry);
    }

    // ── Drain the streaming sender (after if !dry_run) ─────────────
    if let (Some(ch), Some(sender)) = (ch_session.as_ref(), ts_sender.take()) {
        finish_tracestore_streaming(&ch.rt, sender, writer, &ctx.run_id);
    }

    // ── Emit completion ───────────────────────────────────────────
    let output_elapsed = output_start.elapsed();
    let result_quality = assurance.result_quality;
    let publication_status = assurance.publication_status;
    let successful_policies = assurance.successful_policies;
    let failed_policies = assurance.failed_policies;
    let manifest_path = ctx
        .output_dir
        .join("runs")
        .join(format!("{}.json", ctx.run_id))
        .to_string_lossy()
        .to_string();

    // ── Teardown (part 2: release owned run state before completion emission)
    let orch_assurance_timing = result.assurance_timing.clone();
    let mut result = result;
    let mut teardown_p2_timing =
        teardown_post_output_evidence(run_config.parallel, &mut result, &telemetry);
    let teardown_p2_serial_timer = insurance_core::alm::ComponentTimer::start();
    drop(result);
    drop(telemetry);
    drop(audit_reserve_breakdowns);
    drop(_audit_periods);
    drop(ch_session);
    drop(contracts);
    drop(assurance);
    drop(replay_provenance);
    drop(post_march_evidence);
    drop(manifest_ctx);
    teardown_p2_timing.merge(&teardown_p2_serial_timer.finish());
    teardown_elapsed += teardown_p2_timing.wall;

    let timing = timing_breakdown(&PhaseTimings {
        data_loading: data_loading_elapsed,
        setup: setup_elapsed,
        march: march_elapsed,
        reserve_firing: reserve_firing_elapsed,
        block_month: block_month_elapsed,
        reconcile: reconcile_elapsed,
        output: output_elapsed,
        ledger_write: ledger_write_elapsed,
        teardown: teardown_elapsed,
    });
    tracing::info!(
        firing_ms = reserve_timing_split.firing.as_secs_f64() * 1000.0,
        carry_ms = reserve_timing_split.carry.as_secs_f64() * 1000.0,
        no_work_ms = reserve_timing_split.no_work.as_secs_f64() * 1000.0,
        reserve_ms = reserve_firing_elapsed.as_secs_f64() * 1000.0,
        carry_fast_policies = reserve_timing_split.carry_fast_path_policies,
        carry_fallback_policies = reserve_timing_split.carry_fallback_path_policies,
        "alm reserve timing split",
    );
    if std::env::var_os("RIPS_RESERVE_TIMING_DIAG").is_some_and(|v| v != "0" && !v.is_empty()) {
        eprintln!(
            "RIPS_RESERVE_TIMING_DIAG firing_ms={:.3} carry_ms={:.3} no_work_ms={:.3} reserve_ms={:.3} block_month_ms={:.3} liability_step_ms={:.3} assurance_capture_ms={:.3} reconcile_ms={:.3} carry_fast_policies={} carry_fallback_policies={}",
            reserve_timing_split.firing.as_secs_f64() * 1000.0,
            reserve_timing_split.carry.as_secs_f64() * 1000.0,
            reserve_timing_split.no_work.as_secs_f64() * 1000.0,
            reserve_firing_elapsed.as_secs_f64() * 1000.0,
            block_month_elapsed.as_secs_f64() * 1000.0,
            liability_step_elapsed.as_secs_f64() * 1000.0,
            assurance_capture_elapsed.as_secs_f64() * 1000.0,
            reconcile_elapsed.as_secs_f64() * 1000.0,
            reserve_timing_split.carry_fast_path_policies,
            reserve_timing_split.carry_fallback_path_policies,
        );
    }
    let assurance_timing =
        crate::pipeline::assurance_timing_breakdown(&crate::pipeline::AssuranceTimingInputs {
            orchestrator: orch_assurance_timing,
            accounting_timing: acc_run.timing,
            accounting_evaluated,
            accounting_retained: acc_run.retained,
            accounting_mode,
            post_march: post_march_timing,
            teardown_pre_output: teardown_p1_timing,
            teardown_post_output: teardown_p2_timing,
        });

    writer.emit(&ProgressEvent::RunCompleted {
        run_id: ctx.run_id.clone(),
        status: "completed".to_string(),
        result_quality: Some(result_quality),
        publication_status: Some(publication_status),
        total_policies,
        successful_policies,
        failed_policies,
        blocks_processed,
        total_transactions,
        elapsed_ms: ctx.total_start.elapsed().as_millis() as u64,
        manifest_path,
        timing: Some(timing),
        gpu_routing,
        assurance_timing: Some(Box::new(assurance_timing)),
        reconciliation_mode: Some(rec_mode),
        family_reconciliation_modes: family_modes,
        replay_capture_metrics,
    });

    0
}

/// Generate accounting transactions from ALM block results and insert them
/// into ClickHouse. Returns `(total_transactions, ledger_write_elapsed)`.
fn persist_clickhouse_transactions(
    ctx: &RunContext,
    ch: &ClickhouseSession,
    chart: &ChartOfAccounts,
    result: &insurance_core::alm::AlmRunResult,
    product_codes_by_product: &HashMap<String, String>,
    mapping_config: Option<&ProductMappingConfig>,
) -> Result<(usize, Duration), u8> {
    let run_config = &ctx.run_config;
    let writer = &ctx.writer;
    let ch_rt = &ch.rt;
    let ch_client = &ch.client;
    let run_id = ctx.run_id.as_str();
    let run_uuid = ctx.run_uuid;
    let total_start = ctx.total_start;
    let mut ledger_write_elapsed = Duration::ZERO;
    writer.phase(
        "writing_results",
        "Generating transactions from ALM results",
    );

    // Tokio runtime created earlier (before orchestrator.run) so the
    // streaming sender could register its event handler before the
    // ALM run starts. Same runtime services everything that follows
    // (transactions, direction-changes, end-of-run tracestore flush).

    // Build account mappings for ALM cash flow categories.
    //
    // Which account a category posts to is configuration, not code. When
    // `product_mappings` names a file, it is the declaration; otherwise the
    // hardcoded fallback applies for one release (R7) so payloads predating
    // the field keep working.
    let (alm_accounts, product_account_sections, item_mappings) = match mapping_config {
        Some(mapping_config) => {
            // Every declared code must exist in the chart. Catching this
            // here means a stale mapping fails the run instead of quietly
            // dropping the category at transaction time.
            if let Err(problems) = insurance_core::validate_account_mappings(mapping_config, chart)
            {
                let label = run_config
                    .product_mappings
                    .as_deref()
                    .unwrap_or("config/product_mappings.toml");
                writer.validation_error(&format!(
                    "product_mappings {label} references accounts absent from the chart:\n  {}",
                    problems.join("\n  ")
                ));
                return Err(1);
            }
            // Each product's own accounts, kept so a block can be posted
            // through its product's section rather than the global map.
            let product_account_sections: HashMap<String, HashMap<String, String>> = mapping_config
                .products
                .iter()
                .map(|(code, section)| (code.clone(), section.accounts.clone()))
                .collect();
            // The sub-account tags. Keyed by ITEM and applied to every
            // resolved mapping below, because the tag describes the
            // quantity rather than the account it lands in.
            let item_mappings = mapping_config.items.clone();
            (
                mapping_config.alm.accounts.clone(),
                product_account_sections,
                item_mappings,
            )
        }
        None => {
            writer.validation_error(
                "run config has no `product_mappings` and no default \
                 `config/product_mappings.toml` was found beside data_dir",
            );
            return Err(1);
        }
    };

    let alm_mappings = match build_alm_account_mappings(chart, &alm_accounts)
        .and_then(|m| util::apply_item_accounts(m, &item_mappings, chart))
    {
        Ok(m) => util::apply_sub_accounts(m, &item_mappings),
        Err(e) => {
            writer.validation_error(&format!("ALM account mappings unusable: {e}"));
            return Err(1);
        }
    };

    // Resolved per product code, built ONCE EACH AND UP FRONT. A product's
    // flows post through its own accounts when it names an accounting home
    // and the mapping file carries that section; otherwise through the
    // global map, which is what every block did before.
    let mut mappings_by_code: HashMap<String, _> = HashMap::new();
    {
        let mut codes: Vec<&String> = product_codes_by_product.values().collect();
        codes.sort();
        codes.dedup();
        for code in codes {
            let Some(section) = product_account_sections.get(code) else {
                continue;
            };
            let built = match build_product_account_mappings(
                chart,
                &alm_accounts,
                code,
                section,
                &item_mappings,
            ) {
                Ok(m) => util::apply_sub_accounts(m, &item_mappings),
                Err(e) => {
                    writer.validation_error(&format!(
                        "account mappings for product '{code}' unusable: {e}"
                    ));
                    return Err(1);
                }
            };
            mappings_by_code.insert(code.clone(), built);
        }
    }

    // Convert each block's generated transactions into ClickHouse rows right
    // away (dropping `block_generated` per block so we never buffer both
    // `all_generated` and `ch_rows` at once), but defer all ClickHouse INSERTs
    // until every block has succeeded generation and conversion so a late-block
    // failure cannot leave a partial ledger in ClickHouse.
    const TXN_FLUSH_ROW_THRESHOLD: usize = 100_000;
    let policy_metadata: HashMap<uuid::Uuid, PolicyMetadata> = HashMap::new();
    let mut ch_rows: Vec<insurance_core::ClickhouseTransaction> = Vec::new();
    let mut total_transactions = 0usize;

    for (block_id_str, block_results) in &result.block_results {
        let block_uuid = uuid::Uuid::new_v4();
        let mut block_generated = Vec::new();

        // Resolve one product's accounts, building them on first use.
        // Returns the global map when the product names no accounting home
        // or the mapping file carries no section for it — which is what
        // every block did before per-product sections existed.
        let mappings_for_product = |product_id: &str| {
            product_codes_by_product
                .get(product_id)
                .and_then(|code| mappings_by_code.get(code))
                .unwrap_or(&alm_mappings)
        };

        // The block's own accounts, for what belongs to the BLOCK rather
        // than to a product: overhead, realized gains, and the memo levels.
        // A block spanning products has no single product code, so this is
        // the global map unless every product in it agrees — which, with
        // one product, it trivially does.
        let block_products: Vec<&str> = block_results
            .iter()
            .flat_map(|r| r.by_product.keys())
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let block_mappings = match block_products.as_slice() {
            [only] => mappings_for_product(only),
            _ => &alm_mappings,
        };

        // Convert MonthlyBlockResult cash flows → PeriodCashFlows.
        //
        // Through the SHARED conversion in insurance-core. This used to be
        // an inlined copy of it, and the copy is the one production ran:
        // both carried the same hardcoded list of five categories, so
        // widening the library's list moved nothing in the real ledger and
        // the engine went on posting four accounts. One function now, two
        // callers, no way for them to drift.
        // ONE STREAM PER PRODUCT, each posted through its own product's
        // accounts (issue #101 phase 3), plus one block-level stream for
        // what belongs to no product. While a block holds one product this
        // is the same postings as the single stream it replaces: the
        // product's items are the block's items, and the extras follow
        // through the same map.
        //
        // The extras — block overhead, realized gains — are emitted ONCE
        // and never per product. A two-product block that reported its
        // overhead twice would balance, and be wrong.
        let mut streams: Vec<(Vec<actuarial_math::product::PeriodCashFlows>, &_)> = Vec::new();
        {
            let mut per_product: std::collections::BTreeMap<String, Vec<_>> =
                std::collections::BTreeMap::new();
            for r in block_results.iter() {
                let date = add_months_to_date(run_config.projection_date, r.month);
                for (product_id, period) in
                    insurance_core::alm::transaction_generator::product_period_cash_flows(
                        r,
                        date,
                        block_id_str,
                    )
                {
                    per_product.entry(product_id).or_default().push(period);
                }
            }
            for (product_id, periods) in per_product {
                streams.push((periods, mappings_for_product(&product_id)));
            }

            let block_level: Vec<_> = block_results
                .iter()
                .filter_map(|r| {
                    insurance_core::alm::transaction_generator::block_level_period_cash_flows(
                        r,
                        add_months_to_date(run_config.projection_date, r.month),
                        block_id_str,
                    )
                })
                .collect();
            if !block_level.is_empty() {
                streams.push((block_level, block_mappings));
            }

            // No per-product split at all — a result built before this
            // existed. The whole block as one stream, exactly as before.
            if streams.is_empty() {
                let whole: Vec<_> = block_results
                    .iter()
                    .filter_map(|r| {
                        insurance_core::alm::transaction_generator::period_cash_flows_for(
                            r,
                            add_months_to_date(run_config.projection_date, r.month),
                            block_id_str,
                        )
                    })
                    .collect();
                if !whole.is_empty() {
                    streams.push((whole, block_mappings));
                }
            }

            // Cash-settled reinsurance legs (`EmitterKind::Reinsurance`, treaty_id,
            // plus Month-0 opening transfer when applicable; `REQ-302`/`REQ-303`).
            let reins_periods: Vec<_> = block_results
                .iter()
                .filter_map(|r| {
                    insurance_core::alm::transaction_generator::reinsurance_period_cash_flows(
                        r,
                        add_months_to_date(run_config.projection_date, r.month),
                    )
                })
                .collect();
            if !reins_periods.is_empty() {
                streams.push((reins_periods, block_mappings));
            }
        }

        for (period_cash_flows, mappings) in streams {
            let generated = match actuarial_math::integration::transaction_generator::generate_transactions_from_cash_flows(
                block_uuid,
                None, // block-aggregate
                &period_cash_flows,
                mappings,
                &format!("rips-engine:alm:{}", block_id_str),
                Some(run_uuid),
            ) {
                Ok(g) => g,
                Err(e) => {
                    // Non-finite cash flow — corrupt projection output, not a
                    // write failure; fail the run loudly (REQ-104).
                    writer.validation_error(&format!(
                        "Transaction generation failed for block {}: {}",
                        block_id_str, e
                    ));
                    return Err(1);
                }
            };
            block_generated.extend(generated);
        }

        // Memo / statistical postings. Their own pass, and their own
        // transactions, because a memo quantity is a LEVEL rather than a
        // cash flow — it needs the PREVIOUS month to compute a change, and
        // `period_cash_flows_for` sees one month at a time. Routing a level
        // through the cash-flow machinery would be a category error dressed
        // as reuse.
        let memo_emitter = actuarial_math::product::Emitter::new(
            actuarial_math::product::EmitterKind::AlmBlock,
            block_id_str,
        );
        for (i, r) in block_results.iter().enumerate() {
            let previous = i.checked_sub(1).and_then(|p| block_results.get(p));
            let entries = match insurance_core::alm::transaction_generator::memo_entries(
                r,
                previous,
                block_mappings,
                &memo_emitter,
            ) {
                Ok(e) => e,
                Err(e) => {
                    writer.validation_error(&format!(
                        "Memo transaction generation failed for block {}: {}",
                        block_id_str, e
                    ));
                    return Err(1);
                }
            };
            if entries.is_empty() {
                continue;
            }
            let mut txn =
                actuarial_math::integration::transaction_generator::GeneratedTransaction::new(
                    block_uuid,
                    None,
                    add_months_to_date(run_config.projection_date, r.month),
                    format!("rips-engine:alm:{}", block_id_str),
                    format!("Period {} memo", r.month + 1),
                )
                .with_projection_run_id(run_uuid);
            for e in entries {
                txn.add_entry(e);
            }
            block_generated.push(txn);
        }
        // The reserve movement (issue #133 PR-3): posts only where the
        // block's mapping declares ReserveChange, which the fixed
        // sections do and the UL sections do not.
        for (i, r) in block_results.iter().enumerate() {
            let previous = i.checked_sub(1).and_then(|p| block_results.get(p));
            let mut entries = match reserve_entries(r, previous, block_mappings, &memo_emitter) {
                Ok(e) => e,
                Err(e) => {
                    writer.validation_error(&format!(
                        "Reserve transaction generation failed for block {}: {}",
                        block_id_str, e
                    ));
                    return Err(1);
                }
            };
            // Par WL's dividend liability, a level posted by its change
            // as the reserve is (`spec/par-wl` T-301).
            let div_entries =
                match insurance_core::alm::transaction_generator::dividend_liability_entries(
                    r,
                    previous,
                    block_mappings,
                    &memo_emitter,
                ) {
                    Ok(e) => e,
                    Err(e) => {
                        writer.validation_error(&format!(
                            "Dividend liability transaction generation failed for block {}: {}",
                            block_id_str, e
                        ));
                        return Err(1);
                    }
                };
            entries.extend(div_entries);
            if entries.is_empty() {
                continue;
            }
            let mut txn =
                actuarial_math::integration::transaction_generator::GeneratedTransaction::new(
                    block_uuid,
                    None,
                    add_months_to_date(run_config.projection_date, r.month),
                    format!("rips-engine:alm:{}", block_id_str),
                    format!("Period {} reserve", r.month + 1),
                )
                .with_projection_run_id(run_uuid);
            for e in entries {
                txn.add_entry(e);
            }
            block_generated.push(txn);
        }
        // An ISWL side fund's opening balance (spec/iswl T-301), and par
        // WL's opening deposits (spec/par-wl T-301), on the block's first
        // row, so the liability's running balance is the fund or the
        // deposits. Only an ISWL section names `fund_opening`, only a par
        // WL section `deposit_opening`.
        if let Some(first) = block_results.first() {
            let entries = match insurance_core::alm::transaction_generator::fund_opening_entries(
                first,
                None,
                block_mappings,
                &memo_emitter,
            ) {
                Ok(e) => e,
                Err(e) => {
                    writer.validation_error(&format!(
                        "Fund opening transaction generation failed for block {}: {}",
                        block_id_str, e
                    ));
                    return Err(1);
                }
            };
            if !entries.is_empty() {
                let mut txn =
                    actuarial_math::integration::transaction_generator::GeneratedTransaction::new(
                        block_uuid,
                        None,
                        add_months_to_date(run_config.projection_date, first.month),
                        format!("rips-engine:alm:{}", block_id_str),
                        format!("Period {} side fund opening", first.month + 1),
                    )
                    .with_projection_run_id(run_uuid);
                for e in entries {
                    txn.add_entry(e);
                }
                block_generated.push(txn);
            }
        }

        total_transactions += block_generated.len();
        if !block_generated.is_empty() {
            let mut block_ch_rows = match generated_to_clickhouse_transactions(
                &block_generated,
                chart,
                &policy_metadata,
                run_config.projection_date,
            ) {
                Ok(rows) => rows,
                Err(e) => {
                    writer.emit(&ProgressEvent::RunFailed {
                        run_id: run_id.to_string(),
                        error: format!("Failed to convert transactions for ClickHouse: {}", e),
                        elapsed_ms: total_start.elapsed().as_millis() as u64,
                    });
                    return Err(2);
                }
            };
            ch_rows.append(&mut block_ch_rows);
        }
    }

    if !ch_rows.is_empty() {
        writer.phase(
            "writing_results",
            &format!("Writing {} transactions to ClickHouse", total_transactions),
        );
        let insert_res = insert_transaction_chunks(&ch_rows, TXN_FLUSH_ROW_THRESHOLD, |chunk| {
            let insert_started = Instant::now();
            let res = ch_rt.block_on(async {
                ch_client
                    .insert_projection_transactions(chunk)
                    .await
                    .map_err(|e| format!("ClickHouse insert error: {}", e))
            });
            ledger_write_elapsed += insert_started.elapsed();
            res
        });
        match insert_res {
            Ok(persisted) => {
                writer.phase(
                    "writing_results",
                    &format!(
                        "Inserted {} rows to ClickHouse in {} ms",
                        persisted,
                        ledger_write_elapsed.as_millis()
                    ),
                );
            }
            Err((unpersisted, err)) => {
                report_persistence_failure(writer, "projection_transactions", unpersisted, &err);
            }
        }
    }

    Ok((total_transactions, ledger_write_elapsed))
}

/// Insert `rows` in bounded `chunk_size` batches, stopping on the first error
/// and returning the **total unpersisted row count** (failed chunk plus every
/// remaining un-attempted chunk) so callers never under-report dropped rows.
fn insert_transaction_chunks<T, F>(
    rows: &[T],
    chunk_size: usize,
    mut insert_chunk: F,
) -> Result<usize, (usize, String)>
where
    F: FnMut(&[T]) -> Result<(), String>,
{
    let step = chunk_size.max(1);
    let mut persisted = 0usize;
    for chunk in rows.chunks(step) {
        if let Err(err) = insert_chunk(chunk) {
            return Err((rows.len() - persisted, err));
        }
        persisted += chunk.len();
    }
    Ok(persisted)
}

/// Flush direction-change events, block-aggregated diagnostics, scenario-based
/// reserves, and the formula catalog after transactions are persisted.
fn persist_clickhouse_telemetry_and_catalog(
    ctx: &RunContext,
    ch: &ClickhouseSession,
    result: &insurance_core::alm::AlmRunResult,
    telemetry: &TelemetryHandles,
) {
    let run_config = &ctx.run_config;
    let writer = &ctx.writer;
    let ch_rt = &ch.rt;
    let ch_client = &ch.client;
    let run_id = ctx.run_id.as_str();
    let direction_change_emitter = &telemetry.direction_change_emitter;
    let diagnostics_collector = &telemetry.diagnostics_collector;
    let trace_collector = &telemetry.trace_collector;
    // ── Flush direction-change events to ClickHouse ─────────────
    // Drain the buffer accumulated by the WriterDirectionChangeEmitter
    // during the run and batch-insert. Same non-fatal pattern as the
    // transactions insert above — events are also on stdout for the
    // live SSE stream, so a ClickHouse failure here just loses the
    // cross-run history for this run.
    if let Some(emitter) = direction_change_emitter {
        let buffered = emitter.take_buffer();
        if !buffered.is_empty() {
            let run_uuid = uuid::Uuid::parse_str(run_id).ok();
            if let Some(run_uuid) = run_uuid {
                use insurance_core::clickhouse_client::ClickhouseDirectionChange;
                let dc_rows: Vec<ClickhouseDirectionChange> = buffered
                    .iter()
                    .map(|change| ClickhouseDirectionChange::from_change(run_uuid, change))
                    .collect();
                let dc_count = dc_rows.len();
                let dc_result = ch_rt.block_on(async {
                    ch_client
                        .insert_direction_changes(&dc_rows)
                        .await
                        .map_err(|e| format!("ClickHouse insert error: {}", e))
                });
                match dc_result {
                    Ok(()) => {
                        tracing::info!(
                            rows = dc_count,
                            "Inserted direction-change events to ClickHouse"
                        );
                    }
                    Err(e) => {
                        report_persistence_failure(writer, "direction_change_events", dc_count, &e);
                    }
                }
            } else {
                tracing::warn!(
                    run_id = %run_id,
                    "Could not parse run_id as UUID; skipping direction-change persistence",
                );
            }
        }
    }

    // ── Flush block-aggregated per-policy diagnostics to ClickHouse ──
    // Same non-fatal pattern as the direction-change insert above.
    // The aggregator filters to per-policy categories that fit the
    // (block, month, category) natural key (NegativeAccountValue,
    // ReserveCalculationFailed, PolicyStepFailed, etc. — see
    // `persistable_category` in clickhouse_client.rs); other
    // categories are dropped.
    let diagnostics = diagnostics_collector.take_diagnostics();
    if (!diagnostics.is_empty() || !result.monthly_diagnostic_counts.is_empty())
        && let Ok(run_uuid) = uuid::Uuid::parse_str(run_id)
    {
        use insurance_core::clickhouse_client::ClickhouseBlockDiagnosticCount;
        let diag_rows = ClickhouseBlockDiagnosticCount::aggregate_with_monthly(
            run_uuid,
            &diagnostics,
            &result.monthly_diagnostic_counts,
        );
        if !diag_rows.is_empty() {
            let diag_count = diag_rows.len();
            let diag_result = ch_rt.block_on(async {
                ch_client
                    .insert_block_diagnostics(&diag_rows)
                    .await
                    .map_err(|e| format!("ClickHouse insert error: {}", e))
            });
            match diag_result {
                Ok(()) => {
                    tracing::info!(
                        rows = diag_count,
                        total_diagnostics = diagnostics.len(),
                        "Inserted block-aggregated diagnostics to ClickHouse"
                    );
                }
                Err(e) => {
                    report_persistence_failure(writer, "block_diagnostic_counts", diag_count, &e);
                }
            }
        }
    }

    // ── Flush computed scenario-based reserves (CALM / SBA) ─────────
    // Post-process (spec/scenario-based-reserve/): for each configured
    // block, PV the net liability cash-flow tail at the binding prescribed
    // adverse net earned rate, over the valuation window. A CANDIDATE value
    // — read-only over `result.block_results`, never alters projected
    // reserves. Non-fatal; gated on configuration + the tracestore flag.
    let want_scenario_reserve = !run_config.scenario_based_reserves.is_empty()
        && run_config
            .tracestore
            .as_ref()
            .is_none_or(|t| t.write_block_scenario_reserve);
    if want_scenario_reserve {
        if let Ok(run_uuid) = uuid::Uuid::parse_str(run_id) {
            // Validate; drop invalid specs with a warning (non-fatal).
            let mut valid: HashMap<String, Vec<insurance_core::alm::ScenarioBasedReserve>> =
                HashMap::new();
            for (block_id, specs) in &run_config.scenario_based_reserves {
                for spec in specs {
                    match spec.validate(block_id) {
                        Ok(()) => valid
                            .entry(block_id.clone())
                            .or_default()
                            .push(spec.clone()),
                        Err(errs) => {
                            for e in errs {
                                tracing::warn!(
                                    target: "scenario_reserve",
                                    error = %e,
                                    "invalid scenario_based_reserve config; skipping",
                                );
                            }
                        }
                    }
                }
            }

            let sr_rows = insurance_core::clickhouse_client::build_block_scenario_reserve_rows(
                run_uuid,
                &result.block_results,
                &valid,
            );

            // Truncation surfacing (REQ-023): warn once per affected block.
            let truncated_blocks: std::collections::BTreeSet<String> = sr_rows
                .iter()
                .filter(|r| r.truncated == 1)
                .map(|r| r.block_id.clone())
                .collect();
            for block_id in &truncated_blocks {
                tracing::warn!(
                    target: "scenario_reserve",
                    block_id = %block_id,
                    "scenario-based reserve PV truncated at projection horizon \
                     (liability did not run off; extend the projection for a complete value)",
                );
            }

            if !sr_rows.is_empty() {
                let sr_count = sr_rows.len();
                let sr_result = ch_rt.block_on(async {
                    ch_client
                        .insert_block_scenario_reserve(&sr_rows)
                        .await
                        .map_err(|e| format!("ClickHouse insert error: {}", e))
                });
                match sr_result {
                    Ok(()) => {
                        tracing::info!(
                            target: "scenario_reserve",
                            rows = sr_count,
                            "Inserted scenario-based reserves to ClickHouse"
                        );
                    }
                    Err(e) => {
                        report_persistence_failure(writer, "block_scenario_reserve", sr_count, &e);
                    }
                }
            }
        } else {
            tracing::warn!(
                run_id = %run_id,
                "Could not parse run_id as UUID; skipping scenario-based reserve persistence",
            );
        }
    }

    // ── End-of-run tracestore flush ────────────────────────────────
    // Phase 2b: all four tracestore tables stream during the run
    // via per-month event handlers. Nothing to send through the
    // sender here. The only end-of-run tracestore work that
    // remains is the formula CATALOG write (sync file IO, not
    // streamed) — must precede any trace values landing in CH so
    // the audit endpoint can resolve formulas. Catalog data is
    // small and accumulated globally across the run.
    //
    // T-1.9: Gate on is_catalog_enabled() rather than
    // write_calculation_trace. Both the all-policies and audit-set-scoped
    // paths build the collector via new_with_catalog, so catalog
    // accumulation happens in both states. The prior gate
    // (write_calculation_trace) missed audit-set-scoped runs, which
    // write policy_calculation_trace rows but never flushed the catalog,
    // causing CatalogStatus = Missing in the audit viewer for those runs.
    if let Some(collector) = trace_collector.as_ref()
        && collector.is_catalog_enabled()
    {
        let engine_version = {
            use crate::build_info::BuildInfoExt as _;
            crate::build_info::BuildInfo::current().engine_version_key()
        };

        let catalog = collector.unique_catalog_entries();
        if !catalog.entries.is_empty() {
            match catalog.merge_and_write_for_version(&engine_version) {
                Ok(()) => tracing::info!(
                    target: "tracestore",
                    run_id = %run_id,
                    engine_version = %engine_version,
                    entries = catalog.entries.len(),
                    "formula catalog written"
                ),
                Err(e) => tracing::error!(
                    target: "tracestore",
                    run_id = %run_id,
                    engine_version = %engine_version,
                    error = %e,
                    "catalog write failed; trace values will be persisted with sentinel formula at audit time"
                ),
            }
        }
    }
}

/// Compute per-category rate-threshold breaches at run completion.
///
/// For each persistable diagnostic category that has a threshold
/// configured, counts the diagnostics in that category, computes
/// `rate = count / policy_months`, and emits a `ThresholdBreach`
/// when `rate > threshold`. Also records a Critical-severity
/// `ThresholdExceeded` diagnostic onto the collector so the breach
/// shows up in the existing diagnostics summary too.
///
/// Returns a Vec of breaches in deterministic order (sorted by
/// category name) — empty when no thresholds are exceeded or
/// `policy_months == 0` (defensive: an empty run can't breach).
fn compute_threshold_breaches(
    collector: &insurance_core::diagnostics::DiagnosticCollector,
    cfg: &rips::engine::ErrorThresholdsConfig,
    total_policies: usize,
    projection_months: u32,
) -> Vec<actuarial_math::common::manifest::ThresholdBreach> {
    use actuarial_math::common::manifest::ThresholdBreach;
    use insurance_core::diagnostics::DiagnosticCategory;

    let policy_months = (total_policies as u64) * (projection_months as u64);
    if policy_months == 0 {
        return Vec::new();
    }

    // Count diagnostics per category under the lock without cloning the Vec.
    let counts = collector.counts_by_category();

    // Categories we monitor — same shape as `for_category` on the
    // config struct. Listed explicitly here (rather than iterating
    // the enum) so adding a new category requires a deliberate edit
    // in both places.
    let monitored = [
        DiagnosticCategory::NegativeAccountValue,
        DiagnosticCategory::NlgFailure,
        DiagnosticCategory::Tax7702Violation,
        DiagnosticCategory::ReserveCalculationFailed,
        DiagnosticCategory::PolicyStepFailed,
        DiagnosticCategory::UnexpectedCalculationResult,
        DiagnosticCategory::AssumptionOutOfRange,
        DiagnosticCategory::ProjectionTruncated,
    ];

    let mut breaches = Vec::new();
    for category in monitored {
        let Some(threshold) = cfg.for_category(category) else {
            continue;
        };
        let count = *counts.get(&category).unwrap_or(&0);
        let rate = count as f64 / policy_months as f64;
        if rate > threshold {
            // Record the Critical diagnostic for downstream visibility.
            collector.alm_threshold_exceeded(category, count, policy_months, threshold);
            breaches.push(ThresholdBreach {
                category: format!("{}", category),
                count,
                policy_months,
                rate,
                threshold,
            });
        }
    }

    // Deterministic order for the manifest output.
    breaches.sort_by(|a, b| a.category.cmp(&b.category));
    breaches
}

// ============================================================================
// Strict Opt-In TraceCollector & TableSet Gate (Single ClickHouse Writer, B8)
// ============================================================================

/// Pure derivation of ClickHouse streaming `TableSet` and `TraceCollector`
/// activation flags so `TraceCollector` is never attached without an active
/// `TraceValueStreamingHandler` consumer.
#[derive(Debug, Clone)]
pub(crate) struct TraceGatePlan {
    pub streaming_tables: Option<TableSet>,
    pub ch_trace_active: bool,
    pub attach_collector: bool,
}

pub(crate) fn derive_trace_gate_plan(
    tracestore: Option<&rips::engine::TracestoreConfig>,
    dry_run: bool,
) -> TraceGatePlan {
    if dry_run {
        return TraceGatePlan {
            streaming_tables: None,
            ch_trace_active: false,
            attach_collector: false,
        };
    }

    let ch_trace_active = tracestore.is_some_and(|ts| ts.write_calculation_trace);
    let streaming_tables = tracestore.and_then(|ts| {
        let tables = TableSet {
            monthly_periods: ts.write_monthly_periods,
            reserve_components: ts.write_reserve_breakdowns,
            block_asset_monthly: ts.write_block_asset_monthly,
            block_liability_monthly: ts.write_block_liability_monthly,
            trace_values: ts.write_calculation_trace,
        };
        if tables.monthly_periods
            || tables.reserve_components
            || tables.block_asset_monthly
            || tables.block_liability_monthly
            || tables.trace_values
        {
            Some(tables)
        } else {
            None
        }
    });

    TraceGatePlan {
        streaming_tables,
        ch_trace_active,
        attach_collector: ch_trace_active,
    }
}

/// Builds the ClickHouse [`actuarial_math::trace::TraceCollector`] when
/// `tracestore.write_calculation_trace` is strictly opted in (`true`).
///
/// - `tracestore` absent or `write_calculation_trace == false` → `None`
///   (callers wanting on-disk JSONL traces via `capture_calculation_trace`
///   fall through to the JSONL-only `TraceCollector::new` branch without
///   accumulating undrained ClickHouse/catalog state).
/// - `tracestore.write_calculation_trace == true` →
///   `Some(TraceCollector::new_with_catalog(all_policy_ids + audit_set + block_keys))`.
pub(crate) fn build_trace_collector(
    run_config: &RunConfig,
    contracts: &[Contract],
    audit_set: &HashSet<String>,
    policy_to_block: &HashMap<String, String>,
) -> Option<actuarial_math::trace::TraceCollector> {
    let ts_cfg = run_config.tracestore.as_ref()?;
    if !ts_cfg.write_calculation_trace {
        return None;
    }

    let mut filter = audit_set.clone();
    filter.reserve(contracts.len());
    let mut seen_blocks: HashSet<&str> = HashSet::new();
    for c in contracts {
        let pid = c.policy_id.to_string();
        let block_id = policy_to_block
            .get(&pid)
            .map(String::as_str)
            .unwrap_or(c.product_id.as_str());
        filter.insert(pid);
        if seen_blocks.insert(block_id) {
            filter.insert(format!("block:{block_id}"));
        }
    }
    Some(actuarial_math::trace::TraceCollector::new_with_catalog(
        filter,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use insurance_core::diagnostics::DiagnosticCollector;
    use rips::engine::ErrorThresholdsConfig;

    /// Build a simple per-policy-year lapse table for override tests.
    fn simple_lapse_table(rates: Vec<f64>) -> LapseTable {
        use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata};
        let len = rates.len() as u32;
        LapseTable::new_simple(
            rates,
            LapseMetadata::new(
                "Test_Lapse".to_string(),
                "Unit Test".to_string(),
                "1.0".to_string(),
                LapseBasis::HealthyLife,
            ),
            1,
            len,
        )
        .unwrap()
    }

    /// `scale_lapse_table` — the shared `lapse_scale` operation used by both the
    /// legacy and composable outer paths — multiplies every base rate by the
    /// scale factor (the lapse-side parallel to mortality's `with_overall_factor`).
    #[test]
    fn scale_lapse_table_scales_base_rates() {
        use actuarial_math::decrement::lapse::LapseKey;
        let table = simple_lapse_table(vec![0.10, 0.08, 0.06]);
        let scaled = scale_lapse_table(&table, 0.8).expect("prebake should succeed");
        let expected = [0.08, 0.064, 0.048];
        for (i, &exp) in expected.iter().enumerate() {
            let rate = scaled
                .get_base_rate(&LapseKey::simple((i + 1) as u32))
                .unwrap();
            assert!(
                (rate - exp).abs() < 1e-12,
                "year {}: expected {}, got {}",
                i + 1,
                exp,
                rate
            );
        }
    }

    /// A scale of 1.0 is the identity — base rates are unchanged.
    #[test]
    fn scale_lapse_table_identity_at_one() {
        use actuarial_math::decrement::lapse::LapseKey;
        let table = simple_lapse_table(vec![0.10, 0.08, 0.06]);
        let scaled = scale_lapse_table(&table, 1.0).expect("prebake should succeed");
        for (i, &orig) in [0.10, 0.08, 0.06].iter().enumerate() {
            let rate = scaled
                .get_base_rate(&LapseKey::simple((i + 1) as u32))
                .unwrap();
            assert!((rate - orig).abs() < 1e-12);
        }
    }

    /// Helper: populate a collector with N NegativeAccountValue
    /// diagnostics carrying valid (block, month, policy_id) context.
    /// Records raw `Diagnostic`s directly because the projection
    /// engine's NegAV helper takes UUID ids — for these tests we
    /// just need the count + category to flow through the rate
    /// computation, so synthetic string ids are fine.
    fn fill_negav(collector: &DiagnosticCollector, n: usize) {
        use insurance_core::diagnostics::{
            Component, Diagnostic, DiagnosticCategory, DiagnosticContext, Severity,
        };
        for i in 0..n {
            collector.record(Diagnostic {
                severity: Severity::Warning,
                category: DiagnosticCategory::NegativeAccountValue,
                context: DiagnosticContext {
                    component: Some(Component::AlmOrchestrator),
                    block_id: Some("BLK_A".to_string()),
                    policy_id: Some(format!("P{i}")),
                    month: Some(12),
                    ..Default::default()
                },
                message: String::new(),
            });
        }
    }

    #[test]
    fn breach_detected_when_rate_exceeds_threshold() {
        // 100 policies × 600 months = 60,000 policy-months.
        // 5,000 NegAV events = 8.33% rate > 5% threshold → breach.
        let collector = DiagnosticCollector::new();
        fill_negav(&collector, 5_000);

        let cfg = ErrorThresholdsConfig {
            negative_account_value: Some(0.05),
            ..Default::default()
        };
        let breaches = compute_threshold_breaches(&collector, &cfg, 100, 600);
        assert_eq!(breaches.len(), 1);
        let b = &breaches[0];
        assert_eq!(b.category, "NegativeAccountValue");
        assert_eq!(b.count, 5_000);
        assert_eq!(b.policy_months, 60_000);
        assert!((b.rate - 5_000.0 / 60_000.0).abs() < 1e-9);
        assert_eq!(b.threshold, 0.05);

        // The breach also recorded a Critical ThresholdExceeded
        // diagnostic onto the collector.
        let snap = collector.snapshot();
        let crit_count = snap
            .iter()
            .filter(|d| {
                d.category == insurance_core::diagnostics::DiagnosticCategory::ThresholdExceeded
            })
            .count();
        assert_eq!(crit_count, 1);
    }

    #[test]
    fn no_breach_when_rate_below_threshold() {
        // 100 × 600 = 60,000 policy-months. 1,000 NegAV events =
        // 1.67% < 5% threshold → no breach.
        let collector = DiagnosticCollector::new();
        fill_negav(&collector, 1_000);

        let cfg = ErrorThresholdsConfig {
            negative_account_value: Some(0.05),
            ..Default::default()
        };
        let breaches = compute_threshold_breaches(&collector, &cfg, 100, 600);
        assert!(breaches.is_empty());
    }

    #[test]
    fn no_breach_when_rate_equals_threshold() {
        // Exactly at threshold should NOT breach (strict greater-than).
        // 100 × 100 = 10,000 policy-months. 500 NegAV events = 5%.
        let collector = DiagnosticCollector::new();
        fill_negav(&collector, 500);

        let cfg = ErrorThresholdsConfig {
            negative_account_value: Some(0.05),
            ..Default::default()
        };
        let breaches = compute_threshold_breaches(&collector, &cfg, 100, 100);
        assert!(breaches.is_empty(), "exact-threshold should not breach");
    }

    #[test]
    fn empty_run_produces_no_breaches() {
        // policy_months = 0 short-circuits regardless of diagnostics.
        let collector = DiagnosticCollector::new();
        fill_negav(&collector, 1_000);
        let cfg = ErrorThresholdsConfig {
            negative_account_value: Some(0.0),
            ..Default::default()
        };
        let breaches = compute_threshold_breaches(&collector, &cfg, 0, 600);
        assert!(breaches.is_empty());
    }

    #[test]
    fn unmonitored_categories_skipped() {
        // 1,000 NegAV diagnostics, but the threshold for NegAV is None.
        // Other categories have thresholds set but no diagnostics
        // recorded — neither produces a breach.
        let collector = DiagnosticCollector::new();
        fill_negav(&collector, 1_000);

        let cfg = ErrorThresholdsConfig {
            nlg_failure: Some(0.001),
            tax_7702_violation: Some(0.001),
            ..Default::default()
        };
        let breaches = compute_threshold_breaches(&collector, &cfg, 100, 600);
        assert!(breaches.is_empty());
    }

    #[test]
    fn multiple_breaches_sorted_by_category() {
        let collector = DiagnosticCollector::new();
        fill_negav(&collector, 5_000);
        for i in 0..1_000 {
            collector.alm_nlg_failure("BLK_A", &format!("P{i}"), 12);
        }

        let cfg = ErrorThresholdsConfig {
            negative_account_value: Some(0.05),
            nlg_failure: Some(0.01),
            ..Default::default()
        };
        // 100 × 600 = 60,000 policy-months. 5K NegAV (8.33%) > 5% AND
        // 1K NlgFailure (1.67%) > 1% → two breaches.
        let breaches = compute_threshold_breaches(&collector, &cfg, 100, 600);
        assert_eq!(breaches.len(), 2);
        // Sorted alphabetically by category name.
        assert_eq!(breaches[0].category, "NegativeAccountValue");
        assert_eq!(breaches[1].category, "NlgFailure");
    }

    // ── build_trace_collector unit tests ──────────────────────────────────
    //
    // T-1.1 (TDD): These tests specify the tri-state contract for
    // build_trace_collector. They were written before the function existed,
    // per the TDD ordering in tasks.md. REQ-017..REQ-022, REQ-039.

    /// Helper: build a minimal RunConfig with a tracestore block.
    fn make_run_config_with_tracestore(write_calculation_trace: bool) -> RunConfig {
        let mut cfg: RunConfig = serde_json::from_str(
            r#"{"projection_date":"2025-01-01","projection_months":12,"parallel":false}"#,
        )
        .unwrap();
        cfg.tracestore = Some(rips::engine::TracestoreConfig {
            write_monthly_periods: true,
            write_reserve_breakdowns: true,
            write_block_asset_monthly: true,
            write_block_liability_monthly: true,
            write_block_scenario_reserve: true,
            write_calculation_trace,
            audit_source: rips::engine::AuditSource::Trace,
        });
        cfg
    }

    /// Helper: build a minimal RunConfig with NO tracestore block.
    fn make_run_config_no_tracestore() -> RunConfig {
        let mut cfg: RunConfig = serde_json::from_str(
            r#"{"projection_date":"2025-01-01","projection_months":12,"parallel":false}"#,
        )
        .unwrap();
        cfg.tracestore = None;
        cfg
    }

    /// Helper: build three contracts with distinct block keys.
    fn make_contracts() -> Vec<Contract> {
        vec![
            Contract {
                policy_id: 1,
                product_id: "prodA".to_string(),
                gender: "M".to_string(),
                risk_class: "STD".to_string(),
                issue_age: 35,
                face_amount: 500_000.0,
                annual_premium: 3_000.0,
                premium_mode: Some(12),
                issue_date: "2020-01-01".to_string(),
                loan_balance: 0.0,
                audit: false,
                db_option: None,
                minimum_monthly_premium: None,
                fund_value: 0.0,
                premium_offset: false,
                par_wl: None,
                loan_accrued_interest: 0.0,
                loan_rate: None,
                loaned_fund_spread: None,
                fixed_annuity: None,
                va_inforce: None,
                rila_inforce: None,
                inforce: None,
            },
            Contract {
                policy_id: 2,
                product_id: "prodA".to_string(),
                gender: "F".to_string(),
                risk_class: "STD".to_string(),
                issue_age: 40,
                face_amount: 250_000.0,
                annual_premium: 2_000.0,
                premium_mode: Some(12),
                issue_date: "2021-01-01".to_string(),
                loan_balance: 0.0,
                audit: false,
                db_option: None,
                minimum_monthly_premium: None,
                fund_value: 0.0,
                premium_offset: false,
                par_wl: None,
                loan_accrued_interest: 0.0,
                loan_rate: None,
                loaned_fund_spread: None,
                fixed_annuity: None,
                va_inforce: None,
                rila_inforce: None,
                inforce: None,
            },
            Contract {
                policy_id: 3,
                product_id: "prodB".to_string(),
                gender: "M".to_string(),
                risk_class: "STD".to_string(),
                issue_age: 50,
                face_amount: 750_000.0,
                annual_premium: 5_000.0,
                premium_mode: Some(12),
                issue_date: "2022-01-01".to_string(),
                loan_balance: 0.0,
                audit: false,
                db_option: None,
                minimum_monthly_premium: None,
                fund_value: 0.0,
                premium_offset: false,
                par_wl: None,
                loan_accrued_interest: 0.0,
                loan_rate: None,
                loaned_fund_spread: None,
                fixed_annuity: None,
                va_inforce: None,
                rila_inforce: None,
                inforce: None,
            },
        ]
    }

    fn make_policy_to_block() -> HashMap<String, String> {
        HashMap::from([
            ("1".to_string(), "retail_life".to_string()),
            ("2".to_string(), "retail_life".to_string()),
            ("3".to_string(), "institutional_annuity".to_string()),
        ])
    }

    /// Strict opt-in: tracestore present with `write_calculation_trace = false`
    /// returns `None` even when `audit_set` is non-empty, preventing an
    /// undrained ClickHouse `TraceCollector` from accumulating in memory and
    /// allowing `capture_calculation_trace` callers to fall through to JSONL-only.
    #[test]
    fn write_calculation_trace_false_returns_none_even_with_non_empty_audit_set() {
        let cfg = make_run_config_with_tracestore(false);
        let contracts = make_contracts();
        let policy_to_block = make_policy_to_block();
        let audit_set: HashSet<String> = ["1".to_string(), "2".to_string()].into();

        assert!(
            build_trace_collector(&cfg, &contracts, &audit_set, &policy_to_block).is_none(),
            "write_calculation_trace=false must return None even when audit_set is non-empty"
        );

        // DisabledServerTracestore (all Write* = false) must also return None.
        let mut disabled_cfg = make_run_config_no_tracestore();
        disabled_cfg.tracestore = Some(rips::engine::TracestoreConfig {
            write_monthly_periods: false,
            write_reserve_breakdowns: false,
            write_block_asset_monthly: false,
            write_block_liability_monthly: false,
            write_block_scenario_reserve: false,
            write_calculation_trace: false,
            audit_source: rips::engine::AuditSource::Trace,
        });
        assert!(
            build_trace_collector(&disabled_cfg, &contracts, &audit_set, &policy_to_block)
                .is_none(),
            "DisabledServerTracestore must never allocate a CH TraceCollector"
        );
    }

    /// T-1.1 case 2 (REQ-021, REQ-039):
    /// Off path: tracestore present, write_calculation_trace false, audit set empty.
    /// Must return None.
    #[test]
    fn off_path_when_audit_set_empty_and_trace_flag_false() {
        let cfg = make_run_config_with_tracestore(false);
        let contracts = make_contracts();
        let policy_to_block = make_policy_to_block();
        let audit_set: HashSet<String> = HashSet::new();

        let result = build_trace_collector(&cfg, &contracts, &audit_set, &policy_to_block);
        assert!(
            result.is_none(),
            "should return None when audit set empty and write_calculation_trace false"
        );
    }

    /// T-1.1 case 3 (REQ-020, REQ-039):
    /// All-policies path: tracestore present, write_calculation_trace true, any audit set.
    /// Filter must contain all contract policy IDs and declared `block_id`s
    /// (never stale demographic `product_gender_risk_age` keys).
    #[test]
    fn all_policies_path_when_write_calculation_trace_true() {
        let cfg = make_run_config_with_tracestore(true);
        let contracts = make_contracts();
        let policy_to_block = make_policy_to_block();
        let audit_set: HashSet<String> = HashSet::new();

        let collector = build_trace_collector(&cfg, &contracts, &audit_set, &policy_to_block)
            .expect("should return Some when write_calculation_trace true");

        assert!(
            collector.is_catalog_enabled(),
            "all-policies path must use new_with_catalog"
        );

        assert!(collector.should_record("1"), "P1 must be in filter");
        assert!(collector.should_record("2"), "P2 must be in filter");
        assert!(collector.should_record("3"), "P3 must be in filter");
        assert!(
            collector.should_record_block("retail_life"),
            "declared block_id 'retail_life' must be recorded"
        );
        assert!(
            collector.should_record_block("institutional_annuity"),
            "declared block_id 'institutional_annuity' must be recorded"
        );
        assert!(
            !collector.should_record_block("prodA_M_STD_age35"),
            "stale demographic key must NOT be in filter"
        );
    }

    /// T-1.1 case 4 (REQ-022, REQ-039):
    /// Off path: tracestore block absent. Must return None regardless of audit set.
    #[test]
    fn off_path_when_tracestore_block_absent() {
        let cfg = make_run_config_no_tracestore();
        let contracts = make_contracts();
        let policy_to_block = make_policy_to_block();
        let audit_set: HashSet<String> = ["1".to_string()].into();

        let result = build_trace_collector(&cfg, &contracts, &audit_set, &policy_to_block);
        assert!(
            result.is_none(),
            "must return None when tracestore block is absent (REQ-022)"
        );
    }

    #[test]
    fn catalog_flush_gate_fires_only_when_write_calculation_trace_true() {
        let contracts = make_contracts();
        let policy_to_block = make_policy_to_block();
        let audit_set: HashSet<String> = ["1".to_string()].into();

        // Opt-in CH path (write_calculation_trace = true): Some + catalog enabled.
        {
            let cfg = make_run_config_with_tracestore(true);
            let collector = build_trace_collector(&cfg, &contracts, &audit_set, &policy_to_block)
                .expect("write_calculation_trace=true must return Some");
            assert!(collector.is_catalog_enabled());
        }

        // Default server tracestore (write_calculation_trace = false): None -> no catalog flush.
        {
            let cfg = make_run_config_with_tracestore(false);
            assert!(
                build_trace_collector(&cfg, &contracts, &audit_set, &policy_to_block).is_none()
            );
        }

        // JSONL-only path (no tracestore block): None -> no catalog flush.
        {
            let cfg = make_run_config_no_tracestore();
            assert!(
                build_trace_collector(&cfg, &contracts, &audit_set, &policy_to_block).is_none()
            );
        }
    }

    #[test]
    fn should_auto_attach_local_gpu_respects_stochastic_remote_and_opt_out() {
        use rips::engine::{InnerLoopRunConfig, RemoteWorkersConfig, StochasticRunConfig};

        let stoch_il = InnerLoopRunConfig {
            frequency: "annual".to_string(),
            bases: vec!["statutory".to_string()],
            monthly_until: None,
            stochastic: Some(StochasticRunConfig {
                num_scenarios: 100,
                seed: 42,
                common_random_numbers: false,
                cte_level: 0.70,
                scenario_template_file: "scenarios/cir_test_set.toml".to_string(),
            }),
            inner_loop_scenarios: None,
            gpvad: None,
        };

        // Deterministic run (no stochastic inner loop): never probes GPU.
        let det = RunConfig::default();
        assert!(!should_auto_attach_local_gpu(&det));

        // Stochastic inner loop with default use_gpu (None): stays on CPU FullEngine
        // so identical configs give identical reserves across GPU and non-GPU hosts.
        let default_cfg = RunConfig {
            inner_loop: Some(stoch_il.clone()),
            ..RunConfig::default()
        };
        assert!(!should_auto_attach_local_gpu(&default_cfg));

        // Explicit opt-in (use_gpu: Some(true)): probes and attaches local GPU.
        let opt_in = RunConfig {
            use_gpu: Some(true),
            ..default_cfg.clone()
        };
        assert!(should_auto_attach_local_gpu(&opt_in));

        // Explicit opt-out (use_gpu: Some(false)): stays on CPU FullEngine.
        let opt_out = RunConfig {
            use_gpu: Some(false),
            ..default_cfg.clone()
        };
        assert!(!should_auto_attach_local_gpu(&opt_out));

        // Explicit remote_workers present: handled by HybridDispatcher branch even with use_gpu=true.
        let remote = RunConfig {
            remote_workers: Some(RemoteWorkersConfig {
                worker_urls: vec!["http://127.0.0.1:9090".to_string()],
                local_stochastic_limit: 5000,
            }),
            ..opt_in
        };
        assert!(!should_auto_attach_local_gpu(&remote));

        // JSON deserialization defaults `use_gpu` to `None` and honors explicit false.
        let parsed_default: RunConfig = serde_json::from_str(
            r#"{"run_name":"t","owner":"o","projection_date":"2025-01-01","contract_file":"c.csv"}"#,
        )
        .expect("parse default RunConfig");
        assert_eq!(parsed_default.use_gpu, None);
        let parsed_false: RunConfig = serde_json::from_str(
            r#"{"run_name":"t","owner":"o","projection_date":"2025-01-01","contract_file":"c.csv","use_gpu":false}"#,
        )
        .expect("parse use_gpu=false RunConfig");
        assert_eq!(parsed_false.use_gpu, Some(false));
    }

    #[test]
    fn derive_trace_gate_plan_never_attaches_collector_without_consumer() {
        let default_ts = rips::engine::TracestoreConfig::default();
        let opt_in_ts = rips::engine::TracestoreConfig {
            write_calculation_trace: true,
            ..rips::engine::TracestoreConfig::default()
        };
        let disabled_ts = rips::engine::TracestoreConfig {
            write_monthly_periods: false,
            write_reserve_breakdowns: false,
            write_block_asset_monthly: false,
            write_block_liability_monthly: false,
            write_block_scenario_reserve: false,
            write_calculation_trace: false,
            audit_source: rips::engine::AuditSource::Trace,
        };

        let ts_variants: [Option<&rips::engine::TracestoreConfig>; 4] = [
            None,
            Some(&default_ts),
            Some(&opt_in_ts),
            Some(&disabled_ts),
        ];

        for ts in ts_variants {
            for dry_run in [false, true] {
                let plan = derive_trace_gate_plan(ts, dry_run);

                if dry_run {
                    assert!(!plan.attach_collector);
                    assert!(!plan.ch_trace_active);
                    assert!(plan.streaming_tables.is_none());
                }

                if plan.attach_collector {
                    let has_ch_streaming_handler = plan.ch_trace_active
                        && plan
                            .streaming_tables
                            .as_ref()
                            .is_some_and(|t| t.trace_values);
                    assert!(
                        has_ch_streaming_handler,
                        "TraceCollector attached without ClickHouse streaming consumer: {plan:?}"
                    );
                }
            }
        }

        // DisabledServerTracestore opens no streaming sender and attaches no collector.
        let disabled_plan = derive_trace_gate_plan(Some(&disabled_ts), false);
        assert!(disabled_plan.streaming_tables.is_none());
        assert!(!disabled_plan.attach_collector);

        // DefaultServerTracestore streams monthly periods without attaching a calc-trace collector.
        let default_plan = derive_trace_gate_plan(Some(&default_ts), false);
        assert!(!default_plan.ch_trace_active);
        assert!(!default_plan.attach_collector);
        assert!(
            default_plan
                .streaming_tables
                .as_ref()
                .is_some_and(|t| !t.trace_values && t.monthly_periods)
        );
    }

    #[derive(Clone, Default)]
    struct SharedByteSink(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for SharedByteSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl SharedByteSink {
        fn events(&self) -> Vec<serde_json::Value> {
            let bytes = self.0.lock().unwrap().clone();
            let text = String::from_utf8(bytes).expect("valid utf8 JSONL");
            text.lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| serde_json::from_str(l).expect("valid ProgressEvent JSON line"))
                .collect()
        }
    }

    fn build_test_mortality_set() -> actuarial_math::mortality::MortalityAssumptionSet {
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        let min_age = 20u32;
        let max_age = 120u32;
        let max_year = 100u32;
        let rates = vec![0.001; ((max_age - min_age + 1) * max_year) as usize];
        let base = MortalityTable::new(rates, min_age, max_age, max_year, 0);
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &base,
            &[],
        ))
    }

    #[test]
    fn coalesced_360_month_streaming_cuts_insert_calls_to_at_most_five() {
        use flexible_engine::{
            FlexibleAssumptions, PolicyOverrides, PolicyState, UniversalLifeProduct,
        };
        use insurance_core::alm::{
            AlmOrchestrator, AlmParallelConfig, AlmRunConfig, AssetModel, AssetPortfolio,
            BlockProduct, BlockState, ContractState, CreditedRateStrategy, EconomicScenario,
            MonthlyEconomicData, PolicyStateEntry, PriorMonthEarned, SimpleAssetModel,
        };
        use insurance_core::clickhouse_streaming::{CaptureClient, TableSet};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mock = Arc::new(CaptureClient::default());
        let sink = SharedByteSink::default();
        let writer = ProgressWriter::with_sink(Box::new(sink.clone()));

        let mortality = build_test_mortality_set();
        let product_key = "UL_STREAM_360";
        let product = UniversalLifeProduct::new(product_key, 35, 250_000.0, 3_600.0);
        let mut products = HashMap::new();
        products.insert(
            product_key.to_string(),
            Arc::new(BlockProduct::from(product)),
        );

        let mut orchestrator =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
        orchestrator.set_audit_policies(HashSet::from(["P1".to_string()]));

        let ts_cfg = rips::engine::TracestoreConfig::default();
        let streaming_cfg = StreamingConfig {
            tables: TableSet {
                trace_values: false,
                ..TableSet::ALL
            },
            ..StreamingConfig::default()
        };
        let policy_to_block = Arc::new(HashMap::from([(
            "P1".to_string(),
            "blk_stream".to_string(),
        )]));
        let run_uuid = uuid::Uuid::new_v4();

        let sender = init_tracestore_streaming(
            Ok(mock.clone()),
            rt.handle(),
            &ts_cfg,
            streaming_cfg,
            false,
            run_uuid,
            &mut orchestrator,
            &policy_to_block,
            None,
            &writer,
        )
        .expect("streaming sender initialized");

        let start_date = chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        let mut blocks = vec![BlockState {
            block_id: "blk_stream".to_string(),
            asset_portfolio: AssetPortfolio::new(100_000.0),
            policies: vec![PolicyStateEntry {
                policy_id: "P1".to_string(),
                state: PolicyState::with_details(10_000.0, 250_000.0, 35),
                product_key: product_key.to_string(),
                product_id: product_key.to_string(),
                overrides: PolicyOverrides {
                    face_amount: 250_000.0,
                    annual_premium: 3_600.0,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: start_date,
                vul_returns: None,
                contract: ContractState::None,
            }],
            credited_rates: std::collections::BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_history: Vec::new(),
            credited_rate_histories: std::collections::BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: Vec::new(),
        }];

        let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        asset_models.insert("blk_stream".to_string(), Box::new(SimpleAssetModel));
        let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
        strategies.insert("blk_stream".to_string(), Box::new(PriorMonthEarned));
        let assumptions = HashMap::from([(
            product_key.to_string(),
            FlexibleAssumptions::new(&mortality, 0.04),
        )]);
        let econ = EconomicScenario {
            months: (0..=360)
                .map(|m| MonthlyEconomicData {
                    month: m,
                    risk_free_rate: 0.04,
                    credit_spread: 0.0,
                    yield_curve: None,
                    factor_values: None,
                    derived: Vec::new(),
                    equity_return: None,
                })
                .collect(),
        };
        let config = AlmRunConfig {
            projection_months: 360,
            seed_credited_rate: 0.04,
            economic_scenario: econ,
            projection_start_date: start_date,
        };

        let inner_configs = HashMap::from([(
            product_key.to_string(),
            flexible_engine::InnerLoopConfig {
                valuations: vec![flexible_engine::InnerLoopValuation {
                    basis_name: "statutory".to_string(),
                    assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24),
                    reserve_fn: Arc::new(|acc| (acc.pv_benefits - acc.pv_premiums).max(1_000.0)),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: flexible_engine::InnerLoopFrequency::Annual,
                stochastic: None,
            },
        )]);

        let _ = orchestrator.run(
            &mut blocks,
            &config,
            &asset_models,
            &strategies,
            &assumptions,
            Some(&inner_configs),
            None,
        );
        // Drop orchestrator so handler StreamingHandles close before finish().
        drop(orchestrator);

        finish_tracestore_streaming(&rt, sender, &writer, "run-360");
        assert!(
            sink.events().is_empty(),
            "clean finish must not emit ValidationError"
        );

        let asset_batches = mock.block_asset_monthly.lock().unwrap();
        assert!(
            !asset_batches.is_empty() && asset_batches.len() <= 5,
            "expected <= 5 block_asset_monthly inserts (was 361), got {}",
            asset_batches.len()
        );
        let asset_rows: usize = asset_batches.iter().map(Vec::len).sum();
        assert_eq!(
            asset_rows, 361,
            "all 361 monthly block_asset rows preserved"
        );

        let liab_batches = mock.block_liability_monthly.lock().unwrap();
        assert!(
            !liab_batches.is_empty() && liab_batches.len() <= 5,
            "expected <= 5 block_liability_monthly inserts (was 361), got {}",
            liab_batches.len()
        );
        let liab_rows: usize = liab_batches.iter().map(Vec::len).sum();
        assert_eq!(
            liab_rows, 361,
            "all 361 monthly block_liability rows preserved"
        );

        let reserve_batches = mock.block_reserve_monthly.lock().unwrap();
        assert!(
            !reserve_batches.is_empty() && reserve_batches.len() <= 5,
            "expected <= 5 block_reserve_monthly inserts (was 361), got {}",
            reserve_batches.len()
        );
        let reserve_rows: usize = reserve_batches.iter().map(Vec::len).sum();
        assert_eq!(
            reserve_rows, 361,
            "all 361 monthly block_reserve (account_value) rows preserved"
        );

        let mp_batches = mock.monthly_periods.lock().unwrap();
        assert!(
            !mp_batches.is_empty() && mp_batches.len() <= 5,
            "expected <= 5 monthly_periods inserts, got {}",
            mp_batches.len()
        );
        let mp_rows: usize = mp_batches.iter().map(Vec::len).sum();
        assert_eq!(mp_rows, 360, "all 360 marched audit periods preserved");

        let rc_batches = mock.reserve_components.lock().unwrap();
        assert!(
            !rc_batches.is_empty() && rc_batches.len() <= 5,
            "expected <= 5 reserve_components inserts, got {}",
            rc_batches.len()
        );
    }

    #[test]
    fn streaming_finish_and_init_errors_emit_validation_error() {
        use insurance_core::alm::AlmOrchestrator;
        use insurance_core::clickhouse_streaming::{CaptureClient, RetryPolicy, TableSet};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let ts_cfg = rips::engine::TracestoreConfig::default();
        let policy_to_block = Arc::new(HashMap::new());

        // Case 1: Simulated `sender.finish()` drainer error surfaces as `ValidationError`
        // with row count via `report_persistence_failure`.
        {
            let mock = Arc::new(CaptureClient::default());
            mock.fail_next_n(1, "simulated finish CH error");
            let sink = SharedByteSink::default();
            let writer = ProgressWriter::with_sink(Box::new(sink.clone()));
            let mut orchestrator = AlmOrchestrator::new(HashMap::new());
            let cfg = StreamingConfig {
                tables: TableSet {
                    trace_values: false,
                    ..TableSet::ALL
                },
                retry: RetryPolicy::no_retry(),
                ..StreamingConfig::default()
            };

            let sender = init_tracestore_streaming(
                Ok(mock),
                rt.handle(),
                &ts_cfg,
                cfg,
                false,
                uuid::Uuid::nil(),
                &mut orchestrator,
                &policy_to_block,
                None,
                &writer,
            )
            .expect("sender created");

            sender
                .send_block_asset_monthly(vec![insurance_core::ClickhouseBlockAsset {
                    run_id: uuid::Uuid::nil(),
                    block_id: "b0".to_string(),
                    month: 0,
                    coupon_income_bonds_monthly: 0.0,
                    coupon_income_mbs_monthly: 0.0,
                    swap_net_income_monthly: 0.0,
                    earning_base: 0.0,
                    earned_rate_monthly: 0.0,
                    portfolio_cash: 100.0,
                    portfolio_book_value: 100.0,
                    portfolio_market_value: 100.0,
                    mtm_delta: 100.0,
                }])
                .unwrap();
            drop(orchestrator);

            finish_tracestore_streaming(&rt, sender, &writer, "run-fail");

            let events = sink.events();
            assert_eq!(events.len(), 1, "expected 1 ValidationError event");
            assert_eq!(events[0]["type"], "validation_error");
            let message = events[0]["message"].as_str().expect("message string");
            assert!(message.contains("tracestore"), "got: {message}");
            assert!(message.contains("1 row(s)"), "got: {message}");
            assert!(
                message.contains("simulated finish CH error"),
                "got: {message}"
            );
        }

        // Case 2: Simulated streaming init error surfaces via `report_persistence_failure_uncounted`.
        {
            let sink = SharedByteSink::default();
            let writer = ProgressWriter::with_sink(Box::new(sink.clone()));
            let mut orchestrator = AlmOrchestrator::new(HashMap::new());
            let sender = init_tracestore_streaming::<CaptureClient>(
                Err(anyhow::anyhow!("simulated init error")),
                rt.handle(),
                &ts_cfg,
                StreamingConfig::default(),
                false,
                uuid::Uuid::nil(),
                &mut orchestrator,
                &policy_to_block,
                None,
                &writer,
            );
            assert!(sender.is_none());

            let events = sink.events();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["type"], "validation_error");
            let message = events[0]["message"].as_str().expect("message string");
            assert!(message.contains("tracestore"), "got: {message}");
            assert!(message.contains("simulated init error"), "got: {message}");
        }

        // Case 3: Poisoned stochastic reserve provenance emits ValidationError and exits 1.
        {
            let sink = SharedByteSink::default();
            let writer = ProgressWriter::with_sink(Box::new(sink.clone()));
            let err = insurance_core::alm::EvidenceLockPoisoned {
                evidence: "stochastic_reserve_provenance",
            };
            assert_eq!(report_provenance_result(Err(err), &writer), Err(1_u8));
            let events = sink.events();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["type"], "validation_error");
            assert!(
                events[0]["message"]
                    .as_str()
                    .unwrap()
                    .contains("stochastic_reserve_provenance")
            );
        }
    }

    #[test]
    fn insert_transaction_chunks_reports_all_unpersisted_rows_on_midstream_failure() {
        let rows: Vec<u32> = (0..250).collect();

        // Happy path: 3 chunks (100, 100, 50) all succeed.
        let mut seen = Vec::new();
        let ok = insert_transaction_chunks(&rows, 100, |chunk| {
            seen.push(chunk.len());
            Ok(())
        });
        assert_eq!(ok, Ok(250));
        assert_eq!(seen, vec![100, 100, 50]);

        // Mid-stream failure on chunk 2: chunk 1 (100 rows) succeeded, chunk 2
        // (100 rows) failed, chunk 3 (50 rows) must NOT be attempted, and the
        // reported unpersisted count must be 150 (chunk 2 + chunk 3).
        let mut attempts = 0usize;
        let err = insert_transaction_chunks(&rows, 100, |_chunk| {
            attempts += 1;
            if attempts == 2 {
                Err("simulated CH timeout".to_string())
            } else {
                Ok(())
            }
        });
        assert_eq!(attempts, 2, "must stop immediately after failed chunk");
        assert_eq!(
            err,
            Err((150, "simulated CH timeout".to_string())),
            "unpersisted count must include both the failed chunk and remaining chunks"
        );
    }

    #[test]
    fn parallel_teardown_preserves_retained_counts_and_timing_nesting() {
        use insurance_core::alm::{
            AssuranceComponentTimings, ComponentTimer, ComponentTiming, CpuTimeSample,
            FamilyAssuranceTiming, RetainedEvidence,
        };

        let make_result = || insurance_core::alm::AlmRunResult {
            block_results: HashMap::new(),
            elapsed: Duration::ZERO,
            reconcile_elapsed: Duration::ZERO,
            reserve_elapsed: Duration::ZERO,
            reserve_timing_split: Default::default(),
            block_month_elapsed: Duration::ZERO,
            liability_step_elapsed: Duration::ZERO,
            assurance_capture_elapsed: Duration::ZERO,
            reconciliation_elapsed: Duration::ZERO,
            diagnostics: Vec::new(),
            diagnostic_summary: insurance_core::diagnostics::DiagnosticSummary::default(),
            monthly_diagnostic_counts: Default::default(),
            audit_expected_reserve_units: Vec::new(),
            audit_produced_reserve_observations: Vec::new(),
            executed_krd_method: None,
            krd_optimization: std::collections::BTreeMap::new(),
            hedge_summary: std::collections::BTreeMap::new(),
            reinsurance_summary: std::collections::BTreeMap::new(),
            population_observations: vec![
                actuarial_math::common::PolicyMonthPopulationObservation {
                    scenario_id: 0,
                    block_id: "BLK".into(),
                    month: 1,
                    policy_id: "P1".into(),
                    product_family: "ul".into(),
                    timing: actuarial_math::common::DecrementTiming::DeathBeforeLapse,
                    is_anniversary: false,
                    is_issue_month: true,
                    bom_inforce: 1.0,
                    entries: 0.0,
                    reinstatements: 0.0,
                    mortality_rate: 0.0,
                    lapse_rate: 0.0,
                    explicit_deaths: None,
                    explicit_lapses: None,
                    maturities: 0.0,
                    other_exits: 0.0,
                    other_exit_kind: None,
                    adjustment: 0.0,
                    adjustment_kind: None,
                    observed_eom_inforce: 1.0,
                    bom_active_contracts: 1,
                    entry_contracts: 0,
                    reinstatement_contracts: 0,
                    terminated_contracts: 0,
                    eom_active_contracts: 1,
                    has_exit_settlement_flow: false,
                    post_exit_cash_flow_kind: actuarial_math::common::PostExitCashFlowKind::None,
                    post_exit_active_flow_amount: 0.0,
                };
                128
            ],
            population_verification: None,
            contract_value_observations: vec![
                    actuarial_math::common::PolicyMonthContractValueObservation {
                        scenario_id: 0,
                        block_id: "BLK".into(),
                        month: 1,
                        policy_id: "P1".into(),
                        product_family:
                            actuarial_math::common::ContractValueProductFamily::UniversalLife,
                        is_exited: false,
                        eom_inforce: 1.0,
                        accounts: Vec::new(),
                        loan: None,
                        guarantees: Vec::new(),
                        lapse_prevention: None,
                        transfers: Vec::new(),
                        expected_presence: None,
                    };
                    128
                ],
            contract_value_verification: None,
            reinsurance_observations: vec![
                actuarial_math::common::PolicyMonthReinsuranceObservation::default();
                32
            ],
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            gpu_routing: None,
            gpu_routing_unavailable: false,
            assurance_timing: AssuranceComponentTimings {
                population: FamilyAssuranceTiming {
                    retained: vec![RetainedEvidence::new("policy_month_observations", 128)],
                    ..Default::default()
                },
                ..Default::default()
            },
        };

        let make_telemetry = || {
            let collector = insurance_core::diagnostics::DiagnosticCollector::new();
            collector.record(insurance_core::diagnostics::Diagnostic {
                category: insurance_core::diagnostics::DiagnosticCategory::AdminValueMismatch,
                severity: insurance_core::diagnostics::Severity::Info,
                context: insurance_core::diagnostics::DiagnosticContext::default(),
                message: "diag".into(),
            });
            TelemetryHandles {
                direction_change_emitter: None,
                diagnostics_collector: collector,
                trace_collector: None,
            }
        };

        // Sequential gate leaves buffers to the serial ComponentTimer.
        let mut seq_result = make_result();
        // Verify single-scenario collector preserves krd_method, routing, modes, and [0] error attribution (#855).
        let np = actuarial_math::common::NumericalPolicy::default_policy();
        seq_result.executed_krd_method =
            Some(actuarial_math::interest::KeyRateMethod::AdSinglePass);
        let ev = collect_single_scenario_post_march_evidence(SingleScenarioEvidenceInput {
            run_config: &RunConfig::default(),
            result: &seq_result,
            valuation_seed: &Default::default(),
            breakdown_audit_acc: Default::default(),
            audit_reserve_breakdowns: &HashMap::new(),
            numerical_policy: &np,
            accounting_report: None,
        })
        .unwrap();
        assert!(!ev.is_multi_scenario && ev.outer_scenario_count == 1);
        assert_eq!(
            ev.krd_method,
            Some(actuarial_math::interest::KeyRateMethod::AdSinglePass)
        );
        assert_eq!(
            ev.population_verification.error().unwrap().scenario_indices,
            vec![0]
        );
        assert_eq!(
            ev.accounting_verification.error().unwrap().scenario_indices,
            vec![0]
        );
        let seq_tel = make_telemetry();
        let seq_retained = seq_result.assurance_timing.population.retained.clone();
        let seq_par_part = teardown_post_output_evidence(false, &mut seq_result, &seq_tel);
        assert_eq!(seq_par_part, ComponentTiming::skipped());
        assert_eq!(seq_result.population_observations.len(), 128);
        assert_eq!(seq_result.contract_value_observations.len(), 128);
        assert_eq!(seq_result.reinsurance_observations.len(), 32);
        assert_eq!(seq_tel.diagnostics_collector.count(), 1);

        // Parallel gate releases all four buffers and merges cleanly with disjoint serial timer.
        let mut par_result = make_result();
        let par_tel = make_telemetry();
        let par_retained = par_result.assurance_timing.population.retained.clone();
        assert_eq!(par_retained, seq_retained);
        let p1 = ComponentTiming {
            wall: Duration::from_millis(2),
            cpu: CpuTimeSample::Measured(Duration::from_millis(2)),
        };
        let mut p2 = teardown_post_output_evidence(true, &mut par_result, &par_tel);
        assert!(par_result.population_observations.is_empty());
        assert!(par_result.contract_value_observations.is_empty());
        assert!(par_result.reinsurance_observations.is_empty());
        assert_eq!(par_tel.diagnostics_collector.count(), 0);
        let serial_t = ComponentTimer::start();
        drop(par_result);
        drop(par_tel);
        p2.merge(&serial_t.finish());
        let total = p1.wall + p2.wall;
        assert_eq!(p1.wall + p2.wall, total);
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        assert!(p2.cpu_ms().is_some());
    }

    #[test]
    fn build_gpu_dispatch_provenance_covers_attached_empty_override_and_non_gpu() {
        let attached = build_gpu_dispatch_provenance(
            Some(actuarial_math::gpu::GpuDeviceInfo {
                backend: "vulkan".to_string(),
                device: "RTX 4090".to_string(),
            }),
            Some(actuarial_math::gpu::GpuBackendSelection {
                enabled_backends: vec![
                    "vulkan".to_string(),
                    "metal".to_string(),
                    "dx12".to_string(),
                    "webgpu".to_string(),
                ],
                wgpu_backend_override: None,
            }),
            Some(36),
        );
        assert!(attached.requested);
        assert!(attached.attached);
        assert_eq!(attached.backend.as_deref(), Some("vulkan"));
        assert_eq!(attached.device.as_deref(), Some("RTX 4090"));
        assert_eq!(attached.full_mechanics_horizon_months, Some(36));
        assert_eq!(
            attached.enabled_backends,
            Some(vec![
                "vulkan".to_string(),
                "metal".to_string(),
                "dx12".to_string(),
                "webgpu".to_string(),
            ])
        );
        assert_eq!(attached.wgpu_backend_override, None);

        let invalid_override = build_gpu_dispatch_provenance(
            None,
            Some(actuarial_math::gpu::GpuBackendSelection {
                enabled_backends: Vec::new(),
                wgpu_backend_override: Some("bogus".to_string()),
            }),
            None,
        );
        assert!(invalid_override.requested);
        assert!(!invalid_override.attached);
        assert_eq!(invalid_override.backend, None);
        assert_eq!(invalid_override.device, None);
        assert_eq!(invalid_override.enabled_backends, Some(Vec::new()));
        assert_eq!(
            invalid_override.wgpu_backend_override.as_deref(),
            Some("bogus")
        );

        let non_gpu = build_gpu_dispatch_provenance(None, None, Some(12));
        assert!(non_gpu.requested);
        assert!(!non_gpu.attached);
        assert_eq!(non_gpu.enabled_backends, None);
        assert_eq!(non_gpu.wgpu_backend_override, None);
        assert_eq!(non_gpu.full_mechanics_horizon_months, Some(12));
    }
}
