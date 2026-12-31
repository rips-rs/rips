//! Multi-scenario projection — run ALM across AIRG scenario files.
//!
//! This module owns the AIRG-specific entry point (`run_scenario_projection`)
//! and the shared `project_against_scenarios` helper that takes a loaded
//! `Vec<GeneratedScenario>` and runs it through the full ALM pipeline.
//! The DIRSA entry point in `dirsa.rs` reuses the same helper, so any
//! source of scenarios — AIRG, CIR, or DIRSA — flows through one code path
//! once it's been loaded.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use actuarial_math::common::{HedgeSummaryOutcome, ReinsuranceSummaryOutcome, write_manifest};
use actuarial_math::hedging::{
    HedgeEffectivenessReport, ScenarioHedgeOutcome, aggregate_multi_scenario_hedging,
};
use actuarial_math::optimal_transport::{
    DistributionDriftSummary, RobustTailResult, WassersteinOrder, empirical_cte, empirical_var,
    mean_and_std, robust_cte_curve, robust_var_curve, scenario_drift_summary,
};
use actuarial_math::scenario::GeneratedScenario;
use actuarial_math::scenario::airg::{AirgConfig, AirgReader};

use insurance_core::alm::scenario_runner::{ScenarioRunConfig, ScenarioRunner, ScenarioSummary};
use insurance_core::clickhouse_client::{ClickhouseClient, ClickhouseDirectionChange};

use rips::engine::{
    ModelRiskConfig, ProgressEvent, ProgressEventHandler, ProgressWriter, RunConfig,
    register_direction_change_detector,
};

use super::engine_cache::EngineCache;
use super::pipeline::{
    ClickhouseSession, ManifestOutcome, MultiScenarioEvidenceInput, PhaseTimings,
    PreReplayControlInput, PrepareAlmRunRequest, PreparedRun, RunAssuranceOutcome,
    build_single_run_accounting_verification, collect_multi_scenario_post_march_evidence,
    evaluate_error_thresholds_from_rollup, finalize_post_march_controls,
    fold_pre_march_warnings_into_rollup, load_and_validate_run_config_with_raw,
    prepare_pre_replay_controls, report_error_diagnostics_from_rollup, timing_breakdown,
    union_threshold_breaches, validate_outer_equity_returns_for_hedging, with_prepared_alm_run,
};

#[expect(clippy::too_many_arguments)]
pub(crate) fn run_scenario_projection(
    config_path: PathBuf,
    scenario_dir: PathBuf,
    data_dir: PathBuf,
    output_dir: PathBuf,
    credit_spread: f64,
    max_scenarios: Option<u32>,
    job_id: Option<String>,
    reconciliation_mode_override: Option<actuarial_math::common::ReconciliationMode>,
) -> ExitCode {
    let mut cache = EngineCache::new_single_shot();
    ExitCode::from(run_scenario_projection_with_cache(
        config_path,
        scenario_dir,
        data_dir,
        output_dir,
        credit_spread,
        max_scenarios,
        job_id,
        reconciliation_mode_override,
        &mut cache,
    ))
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn run_scenario_projection_with_cache(
    config_path: PathBuf,
    scenario_dir: PathBuf,
    data_dir: PathBuf,
    output_dir: PathBuf,
    credit_spread: f64,
    max_scenarios: Option<u32>,
    job_id: Option<String>,
    reconciliation_mode_override: Option<actuarial_math::common::ReconciliationMode>,
    cache: &mut EngineCache,
) -> u8 {
    let total_start = Instant::now();
    let writer = Arc::new(ProgressWriter::new());

    if !credit_spread.is_finite() {
        writer.validation_error(&format!(
            "credit_spread must be finite; got {credit_spread}"
        ));
        return 1;
    }

    // ── Parse & validate config (shared pipeline Stage 0) ─────────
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

    // ── Load AIRG scenarios ──────────────────────────────────────
    writer.phase("loading_scenarios", "Loading AIRG scenario files");

    // Resolve scenario_dir relative to data_dir if not absolute,
    // matching the convention used for contract_file, holdings_file, etc.
    let scenario_dir = crate::util::resolve_relative(&data_dir, &scenario_dir);

    // Filter the standard tenor list down to files actually present on disk.
    // The AIRG library supports partial tenor curves, so it's better to load
    // what we have than to fail when the sample directory is incomplete.
    let tenor_files: Vec<_> = AirgConfig::standard_tenor_files()
        .into_iter()
        .filter(|tf| scenario_dir.join(&tf.filename).exists())
        .collect();
    if tenor_files.is_empty() {
        writer.validation_error(&format!(
            "No AIRG tenor files (UST_*.csv) found in {:?}",
            scenario_dir
        ));
        return 1;
    }

    let equity_file = ["US.csv", "AGGR.csv"]
        .into_iter()
        .find(|name| scenario_dir.join(name).exists())
        .map(String::from);

    let airg_config = AirgConfig {
        directory: scenario_dir.clone(),
        credit_spread,
        tenor_files,
        equity_file,
        max_scenarios,
    };

    let (mut scenarios, raw_scenario_files) = match AirgReader::load_with_raw_files(&airg_config) {
        Ok(pair) => pair,
        Err(e) => {
            writer.validation_error(&format!("Failed to load AIRG scenarios: {}", e));
            return 1;
        }
    };
    let mut scenario_recorded = crate::replay::RecordedInputDependencies::default();
    for (filename, bytes) in raw_scenario_files {
        scenario_recorded.record_logical_bytes(
            format!("scenario_source:{filename}"),
            actuarial_math::common::ArtifactRole::ScenarioSource,
            filename,
            &[],
            bytes,
            "content-addressed copy of AIRG scenario file",
        );
    }

    writer.phase(
        "loading_scenarios",
        &format!(
            "Loaded {} scenarios ({} months each)",
            scenarios.len(),
            scenarios.first().map(|s| s.months.len()).unwrap_or(0)
        ),
    );

    // ── DIRSA modifier shock (optional) ──────────────────────────
    // If the run config carries a rate_shock, layer it on top of the
    // loaded scenario set in place. This is the sensitivity analysis
    // pathway: same N AIRG paths, all rates shifted, scenario dispersion
    // preserved. Pure deterministic stress runs use the run-dirsa
    // subcommand instead.
    if let Some(ref shock) = run_config.rate_shock
        && !shock.is_noop()
    {
        writer.phase(
            "applying_rate_shock",
            &format!("DIRSA shock: {}", shock.label),
        );
        shock.apply(&mut scenarios);
    }

    project_against_scenarios_with_cache(
        scenarios,
        run_config,
        data_dir,
        output_dir,
        job_id,
        writer,
        total_start,
        cache,
        "scenarios",
        &raw_run_config_json,
        Some(scenario_dir.as_path()),
        Some(credit_spread),
        scenario_recorded,
    )
}

/// Run an ALM projection against a loaded set of scenarios from any source.
///
/// This is the shared back half of `run_scenario_projection` (AIRG path) and
/// `run_dirsa_projection` (DIRSA source path). Shares multi-product resolution,
/// composable company expenses, `RunConfig` assumption overrides (`lapse_scale`,
/// `mortality_multiplier`, `credited_rate_override`), and `HoldingsFile` setup
/// with `projection.rs` via `alm_setup.rs`.
#[expect(clippy::too_many_arguments)]
pub(crate) fn project_against_scenarios_with_cache(
    scenarios: Vec<GeneratedScenario>,
    run_config: RunConfig,
    data_dir: PathBuf,
    output_dir: PathBuf,
    job_id: Option<String>,
    writer: Arc<ProgressWriter>,
    total_start: Instant,
    cache: &mut EngineCache,
    run_mode: &str,
    raw_run_config_json: &str,
    scenario_dir: Option<&Path>,
    scenario_credit_spread: Option<f64>,
    scenario_recorded: crate::replay::RecordedInputDependencies,
) -> u8 {
    if let Err(err) = ScenarioRunner::validate_unique_scenario_ids(&scenarios) {
        writer.validation_error(&format!("invalid scenario set: {err}"));
        return 1;
    }
    if let Err(err) = validate_outer_equity_returns_for_hedging(&run_config, &scenarios) {
        writer.validation_error(&err);
        return 1;
    }

    // Early validation of opt-in optimal-transport model_risk config (#444)
    // so invalid parameters or missing baseline files fail before projection.
    let baseline_load = if let Some(ref mr_cfg) = run_config.model_risk {
        match validate_and_load_model_risk_baseline(mr_cfg, &data_dir) {
            Ok(b) => b,
            Err(err) => {
                writer.validation_error(&format!("invalid model_risk config: {err}"));
                return 1;
            }
        }
    } else {
        None
    };
    let (baseline_scenarios, baseline_dep) = match baseline_load {
        Some((file, dep)) => (Some(file), Some(dep)),
        None => (None, None),
    };

    let run_id = uuid::Uuid::new_v4().to_string();
    let month0_curve = scenarios
        .first()
        .and_then(|s| s.months.first())
        .map(|m| insurance_core::alm::YieldCurve::new(m.yield_curve.clone()));

    with_prepared_alm_run(
        PrepareAlmRunRequest {
            run_id: run_id.clone(),
            run_config: &run_config,
            data_dir: &data_dir,
            job_id,
            total_start,
            writer: &writer,
            load_audit_set: false,
            month0_curve,
            emit_orchestrator_phase: false,
            is_multi_scenario: true,
        },
        cache,
        |prepared| {
            execute_prepared_scenarios(
                prepared,
                run_id,
                &scenarios,
                &run_config,
                &output_dir,
                baseline_scenarios.as_ref(),
                baseline_dep,
                scenario_recorded,
                &writer,
                total_start,
                run_mode,
                raw_run_config_json,
                scenario_dir,
                scenario_credit_spread,
            )
        },
    )
}

#[expect(clippy::too_many_arguments)]
fn execute_prepared_scenarios(
    prepared: PreparedRun<'_>,
    run_id: String,
    scenarios: &[GeneratedScenario],
    run_config: &RunConfig,
    output_dir: &Path,
    baseline_scenarios: Option<&BaselineScenariosFile>,
    baseline_dep: Option<crate::replay::RecordedInputDependency>,
    scenario_recorded: crate::replay::RecordedInputDependencies,
    writer: &Arc<ProgressWriter>,
    total_start: Instant,
    run_mode: &str,
    raw_run_config_json: &str,
    scenario_dir: Option<&Path>,
    scenario_credit_spread: Option<f64>,
) -> u8 {
    let PreparedRun {
        contracts,
        product_codes_by_product,
        blocks,
        asset_models,
        strategies,
        assumptions_by_product,
        inner_loop_configs,
        mut orchestrator,
        fallback_seed,
        data_loading_elapsed,
        projection_start,
        admin_mismatches,
        naer_divergences,
        phny,
        chart,
        policy_coverage,
        mut manifest_ctx,
        product_mapping_config,
        narrow_static_blobs,
        static_load_metrics,
        ..
    } = prepared;

    let progress_handler = Arc::new(ProgressEventHandler::new(writer.clone()));
    progress_handler.set_scenario_count(scenarios.len());
    orchestrator.add_event_handler(progress_handler);

    let direction_change_emitter =
        register_direction_change_detector(run_config, writer.clone(), &mut orchestrator);

    // ── Run scenarios ─────────────────────────────────────────────
    writer.phase(
        "projection",
        &format!(
            "Running {} scenarios ({} months, {} blocks, {} policies each)",
            scenarios.len(),
            run_config.projection_months,
            blocks.len(),
            contracts.len()
        ),
    );

    let scenario_config = ScenarioRunConfig {
        projection_months: run_config.projection_months,
        seed_credited_rate: fallback_seed,
        projection_start_date: run_config.projection_date,
    };

    let mut acc_by_scenario: BTreeMap<u32, actuarial_math::common::AccountingVerificationReport> =
        BTreeMap::new();
    let mut acc_evidence_by_scenario: BTreeMap<
        u32,
        (
            insurance_core::alm::ComponentTiming,
            Vec<insurance_core::alm::RetainedEvidence>,
        ),
    > = BTreeMap::new();
    let mut acc_errors: Vec<String> = Vec::new();
    let setup_elapsed = projection_start.elapsed();
    let mut result = match ScenarioRunner::try_run_summaries_with_observer(
        scenarios,
        &scenario_config,
        &blocks,
        &orchestrator,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        inner_loop_configs.as_ref(),
        None,
        |scenario_index, alm_result| match build_single_run_accounting_verification(
            alm_result,
            product_mapping_config.as_deref(),
            &chart,
            scenario_index as usize,
            run_config.projection_date,
            &product_codes_by_product,
            &manifest_ctx.numerical_policy,
        ) {
            Ok(run) => {
                acc_evidence_by_scenario.insert(scenario_index, (run.timing, run.retained));
                if let Some(rep) = run.report {
                    acc_by_scenario.insert(scenario_index, rep);
                }
            }
            Err(e) => acc_errors.push(format!("scenario {scenario_index}: {e}")),
        },
    ) {
        Ok(res) => res,
        Err(err) => {
            writer.validation_error(&format!("scenario identity verification failed: {err}"));
            return 1;
        }
    };
    let post_sweep_timer = insurance_core::alm::ComponentTimer::start();
    let march_elapsed: Duration = result.summaries.iter().map(|s| s.elapsed).sum();
    let reserve_firing_elapsed: Duration = result.summaries.iter().map(|s| s.reserve_elapsed).sum();
    let block_month_elapsed: Duration =
        result.summaries.iter().map(|s| s.block_month_elapsed).sum();
    let Some(sweep_overhead) = result.total_elapsed.checked_sub(march_elapsed) else {
        writer.emit(&ProgressEvent::RunFailed {
            run_id,
            error: format!(
                "invalid scenario timing: sweep total_elapsed ({:?}) < summed march ({:?})",
                result.total_elapsed, march_elapsed
            ),
            elapsed_ms: total_start.elapsed().as_millis() as u64,
        });
        return 2;
    };
    if !acc_errors.is_empty() {
        writer.validation_error(&format!(
            "accounting verification failed: {}",
            acc_errors.join("; ")
        ));
        return 1;
    }

    // ── Flush buffered direction-change events to ClickHouse ──────
    if let Some(ref emitter) = direction_change_emitter {
        let buffered = emitter.take_buffer();
        if !buffered.is_empty() {
            flush_direction_changes(&run_id, &buffered, writer);
        }
    }

    // ── Shared post-march completeness, threshold, & control pass (`#631`, `#632`) ──
    let observed_reserve_bases: BTreeSet<String> = result
        .summaries
        .iter()
        .flat_map(|s| s.final_reserves.keys().cloned())
        .collect();
    for s in &mut result.summaries {
        for basis in &observed_reserve_bases {
            let basis_ok = s.final_reserves.get(basis).is_some_and(|v| v.is_finite());
            if !basis_ok {
                s.result_quality = actuarial_math::common::ResultQuality::Incomplete;
                s.diagnostic_rollup.error_count += 1;
                let cat = s
                    .diagnostic_rollup
                    .categories
                    .entry("ReserveCalculationFailed".to_string())
                    .or_default();
                cat.error_count += 1;
                if cat.first_example.is_none() {
                    cat.first_example = Some(format!(
                        "scenario {} missing or non-finite reserve basis '{basis}'",
                        s.scenario_index
                    ));
                }
                if s.failed_policies == 0 && !contracts.is_empty() {
                    s.failed_policies = 1;
                    s.successful_policies = s.expected_policies.saturating_sub(1);
                }
            }
        }
    }

    let mut run_diagnostic_rollup = insurance_core::diagnostics::merge_scenario_rollups(
        result.summaries.iter().map(|s| &s.diagnostic_rollup),
    );
    fold_pre_march_warnings_into_rollup(
        &mut run_diagnostic_rollup,
        &manifest_ctx.load_degradations,
        &manifest_ctx.unsupported_warnings,
        &manifest_ctx.setup_degradations,
        &admin_mismatches,
        &naer_divergences,
        &phny,
        true,
    );

    let mut breach_map = BTreeMap::new();
    if let Some(ref thresholds_cfg) = run_config.error_thresholds {
        for s in &mut result.summaries {
            let scen_breaches = evaluate_error_thresholds_from_rollup(
                &s.diagnostic_rollup,
                thresholds_cfg,
                contracts.len(),
                run_config.projection_months,
            );
            if !scen_breaches.is_empty() {
                s.result_quality = actuarial_math::common::ResultQuality::Incomplete;
                for b in &scen_breaches {
                    s.diagnostic_rollup.critical_count += 1;
                    let te = s
                        .diagnostic_rollup
                        .categories
                        .entry("ThresholdExceeded".to_string())
                        .or_default();
                    te.critical_count += 1;
                    if te.first_example.is_none() {
                        te.first_example = Some(format!(
                            "scenario {} category '{}' rate {:.4} exceeded threshold {:.4}",
                            s.scenario_index, b.category, b.rate, b.threshold
                        ));
                    }
                }
                if s.failed_policies == 0 && !contracts.is_empty() {
                    s.failed_policies = 1;
                    s.successful_policies = s.expected_policies.saturating_sub(1);
                }
                union_threshold_breaches(&mut breach_map, scen_breaches);
            }
        }
        run_diagnostic_rollup = insurance_core::diagnostics::merge_scenario_rollups(
            result.summaries.iter().map(|s| &s.diagnostic_rollup),
        );
        fold_pre_march_warnings_into_rollup(
            &mut run_diagnostic_rollup,
            &manifest_ctx.load_degradations,
            &manifest_ctx.unsupported_warnings,
            &manifest_ctx.setup_degradations,
            &admin_mismatches,
            &naer_divergences,
            &phny,
            true,
        );
        let run_breaches = evaluate_error_thresholds_from_rollup(
            &run_diagnostic_rollup,
            thresholds_cfg,
            contracts.len() * result.num_scenarios,
            run_config.projection_months,
        );
        union_threshold_breaches(&mut breach_map, run_breaches);
    }
    let threshold_breaches: Vec<actuarial_math::common::manifest::ThresholdBreach> =
        breach_map.into_values().collect();

    // Unconditionally surface Error/Critical diagnostics in the event stream.
    report_error_diagnostics_from_rollup(writer, &run_diagnostic_rollup);

    let total_policies = contracts.len() * result.num_scenarios;
    let failed_policies: usize = result
        .summaries
        .iter()
        .map(|s| s.failed_policies)
        .sum::<usize>()
        .min(total_policies);
    let successful_policies = total_policies.saturating_sub(failed_policies);

    let mut complete_summaries: Vec<&ScenarioSummary> = Vec::with_capacity(result.summaries.len());
    let mut omitted_scenario_ids: Vec<u32> = Vec::new();
    for s in &result.summaries {
        if s.result_quality.is_complete() {
            complete_summaries.push(s);
        } else {
            omitted_scenario_ids.push(s.scenario_index);
        }
    }

    let allow_incomplete_research = run_config
        .research_exception
        .as_ref()
        .is_some_and(|exc| exc.validate().is_ok() && exc.allow_incomplete_distributions);
    let has_incomplete_scenarios =
        !omitted_scenario_ids.is_empty() || !result.scenario_coverage.is_exact_bijection();
    let hedging_requested = run_config
        .dynamic_hedging
        .as_ref()
        .is_some_and(|h| h.enabled);
    let downstream_distributions_requested = run_config.model_risk.is_some()
        || hedging_requested
        || run_config.reinsurance_config.is_some();

    let can_aggregate_distributions =
        !has_incomplete_scenarios || (allow_incomplete_research && !complete_summaries.is_empty());

    // ── Write per-scenario results ───────────────────────────────
    writer.phase(
        "writing_results",
        &format!("Writing results for {} scenarios", result.num_scenarios),
    );

    #[derive(serde::Serialize)]
    struct ScenarioSummaryJson<'a> {
        scenario_index: u32,
        result_quality: actuarial_math::common::ResultQuality,
        expected_policies: usize,
        successful_policies: usize,
        failed_policies: usize,
        #[serde(skip_serializing_if = "std::collections::BTreeSet::is_empty")]
        failed_policy_ids: &'a std::collections::BTreeSet<String>,
        blocks_processed: usize,
        elapsed_ms: u64,
        final_total_account_value: f64,
        final_policy_count: usize,
        total_net_cash_flow: f64,
        final_reserves: &'a std::collections::HashMap<String, f64>,
        #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
        reserve_profile: &'a std::collections::HashMap<String, Vec<f64>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hedge_outcome: Option<&'a ScenarioHedgeOutcome>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        reinsurance_summary:
            &'a BTreeMap<String, actuarial_math::reinsurance::BlockReinsuranceSummary>,
        diagnostic_rollup: &'a actuarial_math::common::DiagnosticRollup,
    }
    let hedge_effectiveness = if can_aggregate_distributions {
        run_config
            .dynamic_hedging
            .as_ref()
            .filter(|h| h.enabled)
            .and_then(|dh| {
                let validated = dh.validate().ok()?;
                let outcomes: Vec<ScenarioHedgeOutcome> = complete_summaries
                    .iter()
                    .filter_map(|s| s.hedge_outcome)
                    .collect();
                if outcomes.is_empty() {
                    return None;
                }
                Some(HedgeEffectivenessReport::from_outcomes(
                    validated.greek_target,
                    dh.target_basis.clone(),
                    validated.error_factor_e,
                    &outcomes,
                ))
            })
    } else {
        None
    };
    let model_risk_report = if can_aggregate_distributions {
        if let Some(ref mr_cfg) = run_config.model_risk {
            match build_model_risk_report_refs(mr_cfg, &complete_summaries, baseline_scenarios) {
                Ok(report) => {
                    tracing::info!(
                        cte_level = report.cte_level,
                        order = ?report.order,
                        metrics = report.metrics.len(),
                        included_scenarios = complete_summaries.len(),
                        drift_metrics = report.baseline_drift.as_ref().map_or(0, BTreeMap::len),
                        "Computed optimal-transport model-risk bounds for scenario fan"
                    );
                    Some(report)
                }
                Err(err) => {
                    writer.validation_error(&format!("model_risk computation failed: {err}"));
                    return 1;
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let mr_observed = model_risk_report.as_ref().map(|rep| {
        let pairs: BTreeMap<String, (f64, f64)> = rep
            .metrics
            .iter()
            .map(|(k, m)| (k.clone(), (m.base_cte, m.discrete_naic_cte)))
            .collect();
        (rep.cte_level, pairs)
    });
    let multi_scenario_reinsurance = if can_aggregate_distributions {
        actuarial_math::reinsurance::aggregate_multi_scenario_reinsurance(
            complete_summaries.len(),
            complete_summaries.iter().map(|s| &s.reinsurance_summary),
        )
    } else {
        BTreeMap::new()
    };
    // Aggregate per-scenario assurance timings and accounting evidence before
    // assembling the single immutable post-march evidence set (`#781`, `#855`).
    let rec_mode = run_config.reconciliation_mode.unwrap_or_default();
    let mut orch_assurance_timing = insurance_core::alm::AssuranceComponentTimings::default();
    let mut acc_timing = insurance_core::alm::ComponentTiming::skipped();
    let mut acc_retained: Vec<insurance_core::alm::RetainedEvidence> = Vec::new();
    for s in &result.summaries {
        orch_assurance_timing.merge(&s.assurance_timing);
        if let Some((t, ret)) = acc_evidence_by_scenario.get(&s.scenario_index) {
            acc_timing.merge(t);
            insurance_core::alm::assurance_timing::merge_retained_evidence(&mut acc_retained, ret);
        }
    }
    let post_march_evidence =
        match collect_multi_scenario_post_march_evidence(MultiScenarioEvidenceInput {
            run_config,
            outer_scenario_count: result.num_scenarios,
            all_summaries: &result.summaries,
            complete_summaries: &complete_summaries,
            valuation_seed: &manifest_ctx.valuation_seed,
            numerical_policy: &manifest_ctx.numerical_policy,
            model_risk_observed: mr_observed.as_ref().map(|(lvl, m)| (*lvl, m)),
            multi_scenario_reinsurance: can_aggregate_distributions
                .then_some(&multi_scenario_reinsurance),
            accounting_by_scenario: &acc_by_scenario,
            orchestrator_assurance_timing: &orch_assurance_timing,
        }) {
            Ok(ev) => ev,
            Err(msg) => {
                writer.validation_error(&msg);
                return 1;
            }
        };
    let accounting_mode = post_march_evidence.accounting_mode();
    let accounting_evaluated = if accounting_mode.is_some() {
        acc_retained.clone()
    } else {
        Vec::new()
    };
    let gpu_routing = post_march_evidence.gpu_routing.clone();
    let family_modes = post_march_evidence.family_reconciliation_modes.clone();
    let mut recorded_inputs = prepared.recorded_inputs;
    recorded_inputs.extend(scenario_recorded);
    if let Some(dep) = baseline_dep {
        recorded_inputs.record_entry(dep);
    }
    let out_sum = crate::replay::output_summary_from_scenarios(
        total_policies,
        successful_policies,
        failed_policies,
        blocks.len() * result.num_scenarios,
        &result.summaries,
        model_risk_report
            .as_ref()
            .and_then(|r| r.baseline_drift.as_ref()),
    );
    let pre_controls = prepare_pre_replay_controls(PreReplayControlInput {
        run_config,
        total_policies,
        policy_coverage: &policy_coverage,
        scenario_coverage: &result.scenario_coverage,
        diagnostic_rollup: &run_diagnostic_rollup,
        threshold_breaches: &threshold_breaches,
        failed_policies,
        incomplete_scenario_ids: &omitted_scenario_ids,
        has_reinsurance_provenance: manifest_ctx.reinsurance.is_some(),
        assumption_dispositions: manifest_ctx.assumption_dispositions.as_mut(),
        resolved_valuation_rules: &manifest_ctx.resolved_valuation_rules,
        valuation_seed: &manifest_ctx.valuation_seed,
        numerical_policy: Some(&manifest_ctx.numerical_policy),
        post_march_evidence: &post_march_evidence,
    });
    let (replay_provenance, replay_capture_metrics) =
        match crate::replay::capture_carrier_replay_bundle(crate::replay::CaptureReplayBundleArgs {
            run_id: &run_id,
            run_mode,
            raw_run_config_json,
            run_config,
            data_dir: manifest_ctx.data_dir,
            output_dir,
            scenario_dir,
            contracts: &contracts,
            db_vul_alloc_map: None,
            recorded_inputs,
            narrow_static_blobs,
            numerical_policy: &manifest_ctx.numerical_policy,
            gpu_dispatch: manifest_ctx.gpu_dispatch.as_ref(),
            post_march_evidence: &post_march_evidence,
            scenario_credit_spread,
            control_evidence_digest: Some(pre_controls.control_evidence_digest.clone()),
            output_summary: out_sum,
            static_load_metrics: Some(&static_load_metrics),
        }) {
            Ok(captured) => (Some(captured.provenance), Some(Box::new(captured.metrics))),
            Err(e) => {
                writer.emit(&ProgressEvent::RunFailed {
                    run_id: run_id.clone(),
                    error: format!("Failed to capture scenario replay bundle: {e}"),
                    elapsed_ms: total_start.elapsed().as_millis() as u64,
                });
                return 2;
            }
        };

    let (result_quality, publication_status, control_report) = finalize_post_march_controls(
        pre_controls,
        replay_provenance.as_ref(),
        false,
        run_config.research_exception.as_ref(),
    );
    let completeness_disclosure = if has_incomplete_scenarios
        && allow_incomplete_research
        && !complete_summaries.is_empty()
    {
        run_config.research_exception.as_ref().map(|exc| {
            actuarial_math::common::DistributionCompletenessDisclosure {
                original_result_quality: result_quality,
                expected_scenarios: result.num_scenarios,
                included_scenarios: complete_summaries.len(),
                omitted_scenario_ids: omitted_scenario_ids.clone(),
                effective_uniform_weight: 1.0 / (complete_summaries.len() as f64),
                research_exception: exc.clone(),
            }
        })
    } else {
        None
    };

    let post_sweep_timing = post_sweep_timer.finish();
    let reconcile_elapsed = sweep_overhead + post_sweep_timing.wall;
    let output_start = Instant::now();

    #[derive(serde::Serialize)]
    struct ScenarioResultsJson<'a> {
        run_id: &'a str,
        result_quality: actuarial_math::common::ResultQuality,
        publication_status: actuarial_math::common::PublicationStatus,
        num_scenarios: usize,
        #[serde(skip_serializing_if = "<[u32]>::is_empty")]
        omitted_scenario_ids: &'a [u32],
        #[serde(skip_serializing_if = "Option::is_none")]
        completeness_disclosure:
            Option<&'a actuarial_math::common::DistributionCompletenessDisclosure>,
        total_elapsed_ms: u64,
        projection_months: u32,
        scenarios: Vec<ScenarioSummaryJson<'a>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model_risk: Option<ModelRiskReport>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hedge_effectiveness: Option<HedgeEffectivenessReport>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        reinsurance_summary:
            &'a BTreeMap<String, actuarial_math::reinsurance::MultiScenarioBlockReinsuranceSummary>,
    }
    let payload = ScenarioResultsJson {
        run_id: &run_id,
        result_quality,
        publication_status,
        num_scenarios: result.num_scenarios,
        omitted_scenario_ids: &omitted_scenario_ids,
        completeness_disclosure: completeness_disclosure.as_ref(),
        total_elapsed_ms: result.total_elapsed.as_millis() as u64,
        projection_months: run_config.projection_months,
        scenarios: result
            .summaries
            .iter()
            .map(|s| ScenarioSummaryJson {
                scenario_index: s.scenario_index,
                result_quality: s.result_quality,
                expected_policies: s.expected_policies,
                successful_policies: s.successful_policies,
                failed_policies: s.failed_policies,
                failed_policy_ids: &s.failed_policy_ids,
                blocks_processed: s.blocks_processed,
                elapsed_ms: s.elapsed.as_millis() as u64,
                final_total_account_value: s.final_total_account_value,
                final_policy_count: s.final_policy_count,
                total_net_cash_flow: s.total_net_cash_flow,
                final_reserves: &s.final_reserves,
                reserve_profile: &s.reserve_profile,
                hedge_outcome: s.hedge_outcome.as_ref(),
                reinsurance_summary: &s.reinsurance_summary,
                diagnostic_rollup: &s.diagnostic_rollup,
            })
            .collect(),
        model_risk: model_risk_report,
        hedge_effectiveness,
        reinsurance_summary: &multi_scenario_reinsurance,
    };
    let payload_build_elapsed = output_start.elapsed();
    let (scenario_results_path, scenario_write_elapsed, payload_teardown_timing) =
        match write_and_teardown_scenario_results_json(output_dir, &run_id, payload) {
            Ok(out) => out,
            Err(e) => {
                writer.emit(&ProgressEvent::RunFailed {
                    run_id: run_id.clone(),
                    error: format!("Failed to write scenario results: {}", e),
                    elapsed_ms: total_start.elapsed().as_millis() as u64,
                });
                return 2;
            }
        };
    let output_p2_start = Instant::now();

    // ── Write RunManifest via shared PreparedManifestContext ──────
    let mut merged_krd_opt: BTreeMap<String, insurance_core::alm::KrdOptimizationBlockSummary> =
        BTreeMap::new();
    for summary in &result.summaries {
        for (block_id, blk_sum) in &summary.krd_optimization {
            merged_krd_opt
                .entry(block_id.clone())
                .and_modify(|cur| cur.merge(blk_sum))
                .or_insert_with(|| blk_sum.clone());
        }
    }
    for krd_blk in merged_krd_opt.values_mut() {
        krd_blk.scenarios_executed = Some(result.num_scenarios);
    }
    let multi_scenario_hedge = if can_aggregate_distributions {
        aggregate_multi_scenario_hedging(
            complete_summaries.len(),
            complete_summaries.iter().map(|s| &s.hedge_summary),
        )
    } else {
        BTreeMap::new()
    };

    let manifest = match manifest_ctx.build_manifest(ManifestOutcome {
        total_policies,
        blocks_processed: blocks.len() * result.num_scenarios,
        captured_tables: None,
        threshold_breaches,
        aggregate_stochastic_reserve: BTreeMap::new(),
        phny_diagnostics: result
            .summaries
            .iter()
            .map(|s| (s.scenario_index, s.phny_diagnostics.as_slice()))
            .collect(),
        va_greeks: result
            .summaries
            .iter()
            .flat_map(|s| s.greeks_profile.values())
            .flatten()
            .collect(),
        ul_greeks: result
            .summaries
            .iter()
            .flat_map(|s| s.ul_greeks_profile.values())
            .flatten()
            .collect(),
        krd_optimization: merged_krd_opt,
        hedge_summary: HedgeSummaryOutcome::MultiScenario(multi_scenario_hedge),
        reinsurance_summary: ReinsuranceSummaryOutcome::MultiScenario(multi_scenario_reinsurance),
        include_setup_warning_counts: true,
        post_march_evidence: &post_march_evidence,
        replay_provenance: replay_provenance.as_ref(),
        assurance: Some(RunAssuranceOutcome {
            successful_policies,
            failed_policies,
            result_quality,
            publication_status,
            diagnostic_rollup: run_diagnostic_rollup,
            policy_coverage,
            scenario_coverage: result.scenario_coverage,
            control_report,
            completeness_disclosure,
        }),
    }) {
        Ok(m) => m,
        Err(e) => {
            writer.emit(&ProgressEvent::RunFailed {
                run_id: run_id.clone(),
                error: format!("Failed to build manifest inputs for scenario run: {}", e),
                elapsed_ms: total_start.elapsed().as_millis() as u64,
            });
            return 2;
        }
    };
    if let Err(e) = write_manifest(&manifest, output_dir) {
        writer.emit(&ProgressEvent::RunFailed {
            run_id: run_id.clone(),
            error: format!("Failed to write scenario run manifest: {}", e),
            elapsed_ms: total_start.elapsed().as_millis() as u64,
        });
        return 2;
    }

    if has_incomplete_scenarios
        && (!can_aggregate_distributions && downstream_distributions_requested
            || (allow_incomplete_research && complete_summaries.is_empty()))
    {
        let msg = if complete_summaries.is_empty() {
            format!(
                "QLT-03 completeness gate blocked cross-scenario distribution aggregation: \
                 zero complete scenarios remained (omitted scenario_index {omitted_scenario_ids:?})"
            )
        } else {
            format!(
                "QLT-03 completeness gate blocked production cross-scenario distribution \
                 report(s): incomplete scenario_index {omitted_scenario_ids:?} \
                 ({failed_policies} failed policy-scenario pair(s)); audit manifest and \
                 per-scenario diagnostics written to {}",
                scenario_results_path.display()
            )
        };
        writer.emit(&ProgressEvent::RunFailed {
            run_id,
            error: msg,
            elapsed_ms: total_start.elapsed().as_millis() as u64,
        });
        return 2;
    }

    // ── Emit completion ───────────────────────────────────────────
    let output_elapsed = payload_build_elapsed + scenario_write_elapsed + output_p2_start.elapsed();
    let blocks_processed = blocks.len() * result.num_scenarios;
    let manifest_path = scenario_results_path.to_string_lossy().to_string();

    // ── Teardown (part 2: release owned run state before completion emission)
    let teardown_p2_timer = insurance_core::alm::ComponentTimer::start();
    drop(manifest);
    drop(complete_summaries);
    drop(result.summaries);
    drop(orchestrator);
    drop(blocks);
    drop(contracts);
    drop(acc_by_scenario);
    drop(acc_evidence_by_scenario);
    drop(replay_provenance);
    drop(post_march_evidence);
    drop(manifest_ctx);
    drop(direction_change_emitter);
    drop(scenario_results_path);
    let teardown_p2_timing = teardown_p2_timer.finish();
    let teardown_elapsed = payload_teardown_timing.wall + teardown_p2_timing.wall;

    let timing = timing_breakdown(&PhaseTimings {
        data_loading: data_loading_elapsed,
        setup: setup_elapsed,
        march: march_elapsed,
        reserve_firing: reserve_firing_elapsed,
        block_month: block_month_elapsed,
        reconcile: reconcile_elapsed,
        output: output_elapsed,
        ledger_write: Duration::ZERO,
        teardown: teardown_elapsed,
    });
    let assurance_timing =
        crate::pipeline::assurance_timing_breakdown(&crate::pipeline::AssuranceTimingInputs {
            orchestrator: orch_assurance_timing,
            accounting_timing: acc_timing,
            accounting_evaluated,
            accounting_retained: acc_retained,
            accounting_mode,
            post_march: post_sweep_timing,
            teardown_pre_output: payload_teardown_timing,
            teardown_post_output: teardown_p2_timing,
        });

    writer.emit(&ProgressEvent::RunCompleted {
        run_id,
        status: "completed".to_string(),
        result_quality: Some(result_quality),
        publication_status: Some(publication_status),
        total_policies,
        successful_policies,
        failed_policies,
        blocks_processed,
        total_transactions: 0,
        elapsed_ms: total_start.elapsed().as_millis() as u64,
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

/// Serialize `payload` to `{output_dir}/runs/{run_id}_scenarios.json` and
/// explicitly drop the owned payload inside a separately timed teardown segment.
///
/// Consuming `payload` by value guarantees its owned allocations (`scenarios`,
/// optional `ModelRiskReport`, optional `HedgeEffectivenessReport`) are
/// released inside `teardown_ms` rather than lingering past `RunCompleted`
/// emission, and ends any borrowed references before their owners move into
/// `RunManifest`.
fn write_and_teardown_scenario_results_json<T: serde::Serialize>(
    output_dir: &Path,
    run_id: &str,
    payload: T,
) -> std::io::Result<(PathBuf, Duration, insurance_core::alm::ComponentTiming)> {
    let write_start = Instant::now();
    let path = write_scenario_results_json(output_dir, run_id, &payload)?;
    let write_elapsed = write_start.elapsed();

    let teardown_timer = insurance_core::alm::ComponentTimer::start();
    drop(payload);
    let teardown_timing = teardown_timer.finish();

    Ok((path, write_elapsed, teardown_timing))
}

/// Write `{output_dir}/runs/{run_id}_scenarios.json`, creating parent directories
/// and explicitly flushing the buffered writer so I/O failures are never swallowed.
fn write_scenario_results_json<T: serde::Serialize>(
    output_dir: &Path,
    run_id: &str,
    payload: &T,
) -> std::io::Result<PathBuf> {
    let runs_dir = output_dir.join("runs");
    std::fs::create_dir_all(&runs_dir)?;
    let path = runs_dir.join(format!("{run_id}_scenarios.json"));
    let file = std::fs::File::create(&path)?;
    let mut buf_writer = std::io::BufWriter::new(file);
    serde_json::to_writer_pretty(&mut buf_writer, payload)
        .map_err(|e| std::io::Error::other(format!("JSON serialization failed: {e}")))?;
    buf_writer.flush()?;
    Ok(path)
}

/// Drain and batch-persist buffered `DirectionChange` events to ClickHouse
/// using the same non-fatal persistence pattern as `projection.rs`.
fn flush_direction_changes(
    run_id: &str,
    buffered: &[insurance_core::alm::DirectionChange],
    writer: &ProgressWriter,
) {
    let Some(run_uuid) = uuid::Uuid::parse_str(run_id).ok() else {
        tracing::warn!(
            run_id = %run_id,
            "Could not parse run_id as UUID; skipping direction-change persistence",
        );
        return;
    };
    let dc_rows: Vec<ClickhouseDirectionChange> = buffered
        .iter()
        .map(|change| ClickhouseDirectionChange::from_change(run_uuid, change))
        .collect();
    let dc_count = dc_rows.len();

    let dc_result = match ClickhouseSession::connect_nonfatal() {
        Ok(ch) => ch.rt.block_on(async {
            ch.client
                .insert_direction_changes(&dc_rows)
                .await
                .map_err(|e| format!("ClickHouse insert error: {e}"))
        }),
        Err(e) => Err(e),
    };

    match dc_result {
        Ok(()) => {
            tracing::info!(
                rows = dc_count,
                "Inserted direction-change events to ClickHouse"
            );
        }
        Err(e) => {
            super::projection::report_persistence_failure(
                writer,
                "direction_change_events",
                dc_count,
                &e,
            );
        }
    }
}

// ── Opt-in optimal-transport model-risk reporting (#444) ─────────────────────

const DEFAULT_RELATIVE_EPSILONS: [f64; 4] = [0.0, 0.05, 0.10, 0.25];

#[derive(Debug, serde::Deserialize)]
struct BaselineScenarioSummary {
    final_total_account_value: f64,
    total_net_cash_flow: f64,
    #[serde(default)]
    final_reserves: std::collections::HashMap<String, f64>,
}

#[derive(Debug, serde::Deserialize)]
struct BaselineScenariosFile {
    scenarios: Vec<BaselineScenarioSummary>,
}

#[derive(Debug, serde::Serialize)]
struct MetricModelRiskReport {
    sample_count: usize,
    mean: f64,
    std_dev: f64,
    base_var: f64,
    /// Continuous-quantile Expected Shortfall / Rockafellar-Uryasev CVaR
    /// (`optimal_transport::empirical_cte`), required for exact Wasserstein
    /// duality add-ons (`epsilon / (1 - alpha)^(1/p)`). Agrees identically with
    /// [`Self::discrete_naic_cte`] whenever `sample_count * cte_level` is an
    /// integer; differs by fractional boundary weighting otherwise (E11).
    base_cte: f64,
    /// Unweighted discrete NAIC / VM-20 worst-`ceil((1 - alpha) * n)` average
    /// (`actuarial_math::gpvad::aggregate_cte`), reported alongside `base_cte`
    /// so statutory readers can reconcile non-integer `n * alpha` runs (E11).
    discrete_naic_cte: f64,
    /// Explicit tail convention label for `base_cte` and `robust_cte_curve`.
    cte_convention: &'static str,
    robust_cte_curve: Vec<RobustTailResult>,
    robust_var_curve: Vec<RobustTailResult>,
}

#[derive(Debug, serde::Serialize)]
struct ModelRiskReport {
    cte_level: f64,
    order: WassersteinOrder,
    metrics: BTreeMap<String, MetricModelRiskReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    baseline_drift: Option<BTreeMap<String, DistributionDriftSummary>>,
}

fn validate_and_load_model_risk_baseline(
    cfg: &ModelRiskConfig,
    data_dir: &Path,
) -> Result<
    Option<(
        BaselineScenariosFile,
        crate::replay::RecordedInputDependency,
    )>,
    String,
> {
    if !cfg.cte_level.is_finite() || cfg.cte_level <= 0.0 || cfg.cte_level >= 1.0 {
        return Err(format!(
            "cte_level must be finite and strictly in (0, 1); got {}",
            cfg.cte_level
        ));
    }
    for &e in &cfg.epsilons {
        if !e.is_finite() || e < 0.0 {
            return Err(format!(
                "epsilons entries must be finite and non-negative; got {e}"
            ));
        }
    }
    for &r in &cfg.relative_epsilons {
        if !r.is_finite() || r < 0.0 {
            return Err(format!(
                "relative_epsilons entries must be finite and non-negative; got {r}"
            ));
        }
    }

    let Some(ref baseline_rel) = cfg.baseline_scenarios_file else {
        return Ok(None);
    };
    let path = crate::util::resolve_relative(data_dir, baseline_rel);
    let raw_bytes = std::fs::read(&path).map_err(|e| {
        format!(
            "failed to read baseline_scenarios_file '{}': {e}",
            path.display()
        )
    })?;
    let raw = std::str::from_utf8(&raw_bytes).map_err(|e| {
        format!(
            "baseline_scenarios_file '{}' is not valid UTF-8: {e}",
            path.display()
        )
    })?;
    let parsed: BaselineScenariosFile = serde_json::from_str(raw).map_err(|e| {
        format!(
            "failed to parse baseline_scenarios_file '{}': {e}",
            path.display()
        )
    })?;
    if parsed.scenarios.is_empty() {
        return Err(format!(
            "baseline_scenarios_file '{}' contains zero scenarios",
            path.display()
        ));
    }
    let dep = crate::replay::RecordedInputDependency {
        artifact_id: "model_risk_baseline".into(),
        role: actuarial_math::common::ArtifactRole::ModelRiskBaseline,
        config_path: vec!["model_risk".into(), "baseline_scenarios_file".into()],
        fallback_prefix: "model_risk".into(),
        resolved_path: path,
        explicit_logical_path: None,
        access_note: "content-addressed copy of model_risk.baseline_scenarios_file".into(),
        source: insurance_core::ReplayBlobSource::Bytes(raw_bytes),
    };
    Ok(Some((parsed, dep)))
}

fn resolve_epsilon_grid(cfg: &ModelRiskConfig, sample_std: f64) -> Vec<f64> {
    let mut eps = Vec::new();
    if cfg.epsilons.is_empty() && cfg.relative_epsilons.is_empty() {
        for &r in &DEFAULT_RELATIVE_EPSILONS {
            eps.push(r * sample_std);
        }
    } else {
        eps.extend_from_slice(&cfg.epsilons);
        for &r in &cfg.relative_epsilons {
            eps.push(r * sample_std);
        }
    }
    eps.sort_by(f64::total_cmp);
    eps.dedup_by(|a, b| (*a - *b).abs() <= 1e-12 * a.abs().max(b.abs()).max(1.0));
    eps
}

fn build_metric_report(
    samples: &[f64],
    cfg: &ModelRiskConfig,
) -> Result<MetricModelRiskReport, String> {
    let (mean, std_dev) = mean_and_std(samples);
    let epsilons = resolve_epsilon_grid(cfg, std_dev);
    let base_var =
        empirical_var(samples, cfg.cte_level).map_err(|e| format!("empirical_var failed: {e}"))?;
    let base_cte =
        empirical_cte(samples, cfg.cte_level).map_err(|e| format!("empirical_cte failed: {e}"))?;
    let discrete_naic_cte = actuarial_math::gpvad::aggregate_cte(samples, cfg.cte_level).cte;
    let cte_curve = robust_cte_curve(samples, cfg.cte_level, &epsilons, cfg.order)
        .map_err(|e| format!("robust_cte_curve failed: {e}"))?;
    let var_curve = robust_var_curve(samples, cfg.cte_level, &epsilons, cfg.order)
        .map_err(|e| format!("robust_var_curve failed: {e}"))?;

    Ok(MetricModelRiskReport {
        sample_count: samples.len(),
        mean,
        std_dev,
        base_var,
        base_cte,
        discrete_naic_cte,
        cte_convention: "continuous_cvar_rockafellar_uryasev",
        robust_cte_curve: cte_curve,
        robust_var_curve: var_curve,
    })
}

#[cfg(test)]
fn build_model_risk_report(
    cfg: &ModelRiskConfig,
    summaries: &[ScenarioSummary],
    baseline: Option<&BaselineScenariosFile>,
) -> Result<ModelRiskReport, String> {
    let refs: Vec<&ScenarioSummary> = summaries.iter().collect();
    build_model_risk_report_refs(cfg, &refs, baseline)
}

fn build_model_risk_report_refs(
    cfg: &ModelRiskConfig,
    summaries: &[&ScenarioSummary],
    baseline: Option<&BaselineScenariosFile>,
) -> Result<ModelRiskReport, String> {
    if summaries.is_empty() {
        return Err("cannot compute model_risk report on zero scenarios".into());
    }

    let mut metric_samples: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    metric_samples.insert(
        "final_total_account_value".to_string(),
        summaries
            .iter()
            .map(|s| s.final_total_account_value)
            .collect(),
    );
    // `total_net_cash_flow` is inflow-positive (`premiums - claims - surrenders - expenses`),
    // so adverse tail scenarios have the most negative net cash flow. Negate to
    // `total_net_cash_outflow` so upper-tail VaR/CTE measures adverse net cash outflow (E12).
    metric_samples.insert(
        "total_net_cash_outflow".to_string(),
        summaries.iter().map(|s| -s.total_net_cash_flow).collect(),
    );

    let reserve_bases: BTreeSet<String> = summaries
        .iter()
        .flat_map(|s| s.final_reserves.keys().cloned())
        .collect();
    for basis in reserve_bases {
        let mut vals = Vec::with_capacity(summaries.len());
        for s in summaries {
            let Some(&v) = s.final_reserves.get(&basis) else {
                return Err(format!(
                    "model_risk: scenario {} is missing reserve basis '{basis}'",
                    s.scenario_index
                ));
            };
            vals.push(v);
        }
        metric_samples.insert(format!("final_reserves.{basis}"), vals);
    }

    let mut metrics = BTreeMap::new();
    for (name, samples) in &metric_samples {
        metrics.insert(name.clone(), build_metric_report(samples, cfg)?);
    }

    let baseline_drift = if let Some(base) = baseline {
        let mut drift_map = BTreeMap::new();
        let base_av: Vec<f64> = base
            .scenarios
            .iter()
            .map(|s| s.final_total_account_value)
            .collect();
        drift_map.insert(
            "final_total_account_value".to_string(),
            scenario_drift_summary(&base_av, &metric_samples["final_total_account_value"])
                .map_err(|e| format!("drift(final_total_account_value) failed: {e}"))?,
        );
        let base_outflow: Vec<f64> = base
            .scenarios
            .iter()
            .map(|s| -s.total_net_cash_flow)
            .collect();
        drift_map.insert(
            "total_net_cash_outflow".to_string(),
            scenario_drift_summary(&base_outflow, &metric_samples["total_net_cash_outflow"])
                .map_err(|e| format!("drift(total_net_cash_outflow) failed: {e}"))?,
        );

        let base_bases: BTreeSet<String> = base
            .scenarios
            .iter()
            .flat_map(|s| s.final_reserves.keys().cloned())
            .collect();
        for basis in base_bases {
            let key = format!("final_reserves.{basis}");
            if let Some(cand_vals) = metric_samples.get(&key) {
                let mut base_vals = Vec::with_capacity(base.scenarios.len());
                for (idx, s) in base.scenarios.iter().enumerate() {
                    let Some(&v) = s.final_reserves.get(&basis) else {
                        return Err(format!(
                            "model_risk: baseline scenario index {idx} is missing reserve basis '{basis}'"
                        ));
                    };
                    base_vals.push(v);
                }
                drift_map.insert(
                    key.clone(),
                    scenario_drift_summary(&base_vals, cand_vals)
                        .map_err(|e| format!("drift({key}) failed: {e}"))?,
                );
            }
        }
        Some(drift_map)
    } else {
        None
    };

    Ok(ModelRiskReport {
        cte_level: cfg.cte_level,
        order: cfg.order,
        metrics,
        baseline_drift,
    })
}

#[cfg(test)]
mod model_risk_tests {
    use super::*;

    fn mk_summary(
        scenario_index: u32,
        av: f64,
        ncf: f64,
        reserves: &[(&str, f64)],
    ) -> ScenarioSummary {
        ScenarioSummary {
            scenario_index,
            blocks_processed: 1,
            elapsed: std::time::Duration::ZERO,
            reconcile_elapsed: std::time::Duration::ZERO,
            reserve_elapsed: std::time::Duration::ZERO,
            block_month_elapsed: std::time::Duration::ZERO,
            final_total_account_value: av,
            final_policy_count: 1,
            total_net_cash_flow: ncf,
            final_reserves: reserves.iter().map(|&(k, v)| (k.to_string(), v)).collect(),
            reserve_profile: std::collections::HashMap::new(),
            greeks_profile: std::collections::HashMap::new(),
            ul_greeks_profile: std::collections::HashMap::new(),
            phny_diagnostics: Vec::new(),
            degradation_counts: std::collections::BTreeMap::new(),
            executed_krd_method: None,
            krd_optimization: std::collections::BTreeMap::new(),
            ending_asset_market_value: 0.0,
            hedge_summary: std::collections::BTreeMap::new(),
            hedge_outcome: None,
            reinsurance_summary: std::collections::BTreeMap::new(),
            result_quality: actuarial_math::common::ResultQuality::Completed,
            expected_policies: 1,
            successful_policies: 1,
            failed_policies: 0,
            failed_policy_ids: std::collections::BTreeSet::new(),
            diagnostic_rollup: actuarial_math::common::DiagnosticRollup::default(),
            monthly_diagnostic_counts: Default::default(),
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            gpu_routing: None,
            gpu_routing_unavailable: false,
            assurance_timing: Default::default(),
        }
    }

    #[test]
    fn model_risk_report_orients_ncf_as_net_cash_outflow_and_rejects_missing_basis() {
        let cfg = ModelRiskConfig {
            cte_level: 0.75,
            order: WassersteinOrder::W1,
            epsilons: vec![0.0, 100.0],
            relative_epsilons: Vec::new(),
            baseline_scenarios_file: None,
        };
        // Scenario 2 has the worst (most negative) net cash flow: -500 -> +500 net outflow.
        let summaries = vec![
            mk_summary(0, 100.0, 300.0, &[("statutory", 1000.0)]),
            mk_summary(1, 200.0, 100.0, &[("statutory", 1200.0)]),
            mk_summary(2, 50.0, -500.0, &[("statutory", 1500.0)]),
            mk_summary(3, 150.0, 50.0, &[("statutory", 1100.0)]),
        ];
        let report = build_model_risk_report(&cfg, &summaries, None).unwrap();
        assert!(!report.metrics.contains_key("total_net_cash_flow"));
        let outflow = &report.metrics["total_net_cash_outflow"];
        assert!(
            outflow.base_cte > 0.0 && (outflow.base_cte - 500.0).abs() < 1e-9,
            "upper-tail CTE must capture adverse net cash outflow (+500), got {}",
            outflow.base_cte
        );

        // Missing reserve basis in one scenario must error rather than defaulting to 0.0.
        let bad = vec![
            mk_summary(0, 100.0, 0.0, &[("statutory", 1000.0)]),
            mk_summary(1, 100.0, 0.0, &[]),
        ];
        let err = build_model_risk_report(&cfg, &bad, None).unwrap_err();
        assert!(
            err.contains("missing reserve basis 'statutory'"),
            "got: {err}"
        );
    }

    #[test]
    fn multi_scenario_verification_withholds_when_sibling_missing() {
        let np = actuarial_math::common::NumericalPolicy::default_policy();
        let mut s0 = mk_summary(0, 0.0, 0.0, &[]);
        s0.population_verification =
            Some(actuarial_math::common::reconcile_population(&[], &[], &np).unwrap());
        s0.reserve_coverage_verification = Some(
            actuarial_math::common::reconcile_reserve_coverage(&[], &[], &[], &[], &np).unwrap(),
        );
        s0.asset_verification =
            Some(actuarial_math::common::reconcile_assets(&[], &[], &[], &np).unwrap());
        let s1 = mk_summary(1, 0.0, 0.0, &[]);
        let pop_err =
            crate::pipeline::build_multi_scenario_population_verification(&np, &[&s0, &s1])
                .unwrap_err();
        assert_eq!(pop_err.family, "population");
        assert_eq!(pop_err.scenario_indices, vec![1]);
        let rsv_err =
            crate::pipeline::build_multi_scenario_reserve_coverage_verification(&np, &[&s0, &s1])
                .unwrap_err();
        assert_eq!(rsv_err.family, "reserve_coverage");
        assert_eq!(rsv_err.scenario_indices, vec![1]);
        let ast_err =
            crate::pipeline::build_multi_scenario_asset_verification(&np, &[&s0, &s1]).unwrap_err();
        assert_eq!(ast_err.family, "asset");
        assert_eq!(ast_err.scenario_indices, vec![1]);
    }

    #[test]
    fn write_scenario_results_json_flushes_and_propagates_io_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let payload = serde_json::json!({ "run_id": "test-run", "num_scenarios": 2 });

        // Happy path creates runs/ directory and flushes valid JSON.
        let path = write_scenario_results_json(dir.path(), "test-run", &payload).unwrap();
        assert_eq!(
            path,
            dir.path().join("runs").join("test-run_scenarios.json")
        );
        let read_back: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(read_back, payload);

        // When output_dir is a regular file, create_dir_all must fail loudly (never silently Ok).
        let blocking_file = dir.path().join("not_a_dir");
        std::fs::write(&blocking_file, "blocker").unwrap();
        assert!(
            write_scenario_results_json(&blocking_file, "test-run", &payload).is_err(),
            "writing scenario results under a non-directory path must error"
        );
    }

    #[test]
    fn write_and_teardown_scenario_results_json_drops_payload_in_teardown_before_return() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        struct InstrumentedPayload<'a> {
            borrowed: &'a BTreeMap<String, usize>,
            owned: Vec<u64>,
            drop_delay: Duration,
            serialized_at: Arc<Mutex<Option<Instant>>>,
            dropped_at: Arc<Mutex<Option<Instant>>>,
            dropped: Arc<AtomicBool>,
        }

        impl serde::Serialize for InstrumentedPayload<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::SerializeStruct as _;
                *self.serialized_at.lock().expect("lock serialized_at") = Some(Instant::now());
                let mut st = serializer.serialize_struct("InstrumentedPayload", 2)?;
                st.serialize_field("borrowed", self.borrowed)?;
                st.serialize_field("owned", &self.owned)?;
                st.end()
            }
        }

        impl Drop for InstrumentedPayload<'_> {
            fn drop(&mut self) {
                *self.dropped_at.lock().expect("lock dropped_at") = Some(Instant::now());
                std::thread::sleep(self.drop_delay);
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let borrowed_owner = BTreeMap::from([("block_0".to_string(), 3usize)]);
        let serialized_at = Arc::new(Mutex::new(None));
        let dropped_at = Arc::new(Mutex::new(None));
        let dropped = Arc::new(AtomicBool::new(false));
        let drop_delay = Duration::from_millis(25);

        let payload = InstrumentedPayload {
            borrowed: &borrowed_owner,
            owned: vec![1, 2, 3],
            drop_delay,
            serialized_at: Arc::clone(&serialized_at),
            dropped_at: Arc::clone(&dropped_at),
            dropped: Arc::clone(&dropped),
        };

        let outer_start = Instant::now();
        let (path, write_elapsed, teardown_timing) =
            write_and_teardown_scenario_results_json(dir.path(), "teardown-regression", payload)
                .expect("write and teardown must succeed");
        let teardown_elapsed = teardown_timing.wall;
        let outer_elapsed = outer_start.elapsed();

        assert!(
            dropped.load(Ordering::SeqCst),
            "owned scenario payload must be dropped before write_and_teardown returns"
        );
        // Borrows held by payload must have ended so owners can move into RunManifest.
        let moved_owner = borrowed_owner;
        assert_eq!(moved_owner.get("block_0"), Some(&3));

        let ser_ts = serialized_at
            .lock()
            .expect("lock serialized_at")
            .expect("payload must have been serialized");
        let drop_ts = dropped_at
            .lock()
            .expect("lock dropped_at")
            .expect("payload must have been dropped");
        assert!(
            drop_ts >= ser_ts,
            "payload drop must occur after serialization completes"
        );
        assert!(
            teardown_elapsed >= drop_delay,
            "payload drop duration ({teardown_elapsed:?}) must be captured in teardown_elapsed (>= {drop_delay:?})"
        );
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        assert!(matches!(
            teardown_timing.cpu,
            insurance_core::alm::CpuTimeSample::Measured(_)
        ));
        assert!(
            write_elapsed + teardown_elapsed <= outer_elapsed,
            "write_elapsed ({write_elapsed:?}) + teardown_elapsed ({teardown_elapsed:?}) must stay disjoint within outer_elapsed ({outer_elapsed:?})"
        );

        let read_back: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read json"))
                .expect("parse json");
        assert_eq!(read_back["borrowed"]["block_0"], 3);
        assert_eq!(read_back["owned"], serde_json::json!([1, 2, 3]));

        // Error path must still propagate I/O failure and release the owned payload.
        let blocking_file = dir.path().join("not_a_dir");
        std::fs::write(&blocking_file, "blocker").unwrap();
        let err_dropped = Arc::new(AtomicBool::new(false));
        let err_payload = InstrumentedPayload {
            borrowed: &moved_owner,
            owned: vec![9],
            drop_delay: Duration::ZERO,
            serialized_at: Arc::new(Mutex::new(None)),
            dropped_at: Arc::new(Mutex::new(None)),
            dropped: Arc::clone(&err_dropped),
        };
        assert!(
            write_and_teardown_scenario_results_json(&blocking_file, "err-run", err_payload)
                .is_err(),
            "writing under a non-directory path must error"
        );
        assert!(
            err_dropped.load(Ordering::SeqCst),
            "owned payload must also be dropped when serialization fails"
        );
    }

    #[test]
    fn multi_scenario_verification_builders_reject_missing_and_mismatched_policy_hashes() {
        use crate::pipeline as p;
        use actuarial_math::common::{
            NumericalPolicy, reconcile_assets, reconcile_contract_values, reconcile_population,
            reconcile_reinsurance, reconcile_reserve_coverage,
        };
        let pol = NumericalPolicy::default_policy();
        let bad = "0".repeat(64);
        let mut ok_s = mk_summary(2, 0.0, 0.0, &[]);
        ok_s.population_verification = Some(reconcile_population(&[], &[], &pol).unwrap());
        ok_s.contract_value_verification = Some(reconcile_contract_values(&[], &[], &pol).unwrap());
        ok_s.reinsurance_verification = Some(reconcile_reinsurance(&[], &[], &[], &pol).unwrap());
        ok_s.reserve_coverage_verification =
            Some(reconcile_reserve_coverage(&[], &[], &[], &[], &pol).unwrap());
        ok_s.asset_verification = Some(reconcile_assets(&[], &[], &[], &pol).unwrap());
        let empty = mk_summary(7, 0.0, 0.0, &[]);
        let mut s = mk_summary(7, 0.0, 0.0, &[]);
        let mut pop = reconcile_population(&[], &[], &pol).unwrap();
        pop.numerical_policy_hash = bad.clone();
        s.population_verification = Some(pop);
        let mut cv = reconcile_contract_values(&[], &[], &pol).unwrap();
        cv.numerical_policy_hash = bad.clone();
        s.contract_value_verification = Some(cv);
        let mut rei = reconcile_reinsurance(&[], &[], &[], &pol).unwrap();
        rei.numerical_policy_hash = bad.clone();
        s.reinsurance_verification = Some(rei);
        let mut rsv = reconcile_reserve_coverage(&[], &[], &[], &[], &pol).unwrap();
        rsv.numerical_policy_hash = bad.clone();
        s.reserve_coverage_verification = Some(rsv);
        let mut ast = reconcile_assets(&[], &[], &[], &pol).unwrap();
        ast.numerical_policy_hash = bad;
        s.asset_verification = Some(ast);
        for (t, want_sub) in [(&empty, "missing"), (&s, "numerical_policy_hash mismatch")] {
            let sl = [&ok_s, t];
            for (fam, err) in [
                (
                    "population",
                    p::build_multi_scenario_population_verification(&pol, &sl).unwrap_err(),
                ),
                (
                    "contract_value",
                    p::build_multi_scenario_contract_value_verification(&pol, &sl).unwrap_err(),
                ),
                (
                    "reinsurance",
                    p::build_multi_scenario_reinsurance_verification(&pol, &sl, None).unwrap_err(),
                ),
                (
                    "reserve_coverage",
                    p::build_multi_scenario_reserve_coverage_verification(&pol, &sl).unwrap_err(),
                ),
                (
                    "asset",
                    p::build_multi_scenario_asset_verification(&pol, &sl).unwrap_err(),
                ),
            ] {
                assert_eq!(err.family, fam);
                assert_eq!(
                    err.scenario_indices,
                    vec![7],
                    "must use real scenario_index"
                );
                assert!(err.detail.contains(want_sub), "got: {}", err.detail);
            }
        }
        // Accounting builder reports real missing scenario_index.
        let acc_err =
            p::build_multi_scenario_accounting_verification(&[&ok_s, &empty], &BTreeMap::new())
                .unwrap_err();
        assert_eq!(acc_err.family, "accounting");
        assert_eq!(acc_err.scenario_indices, vec![2, 7]);
        // Reinsurance audit error preserves family + all involved scenario indices.
        let mut stripped_pol = pol.clone();
        stripped_pol
            .metrics
            .remove(actuarial_math::common::REINSURANCE_CASH_FLOW_METRIC_ID);
        stripped_pol.policy_hash = stripped_pol.compute_hash().unwrap();
        let mut s_stripped = mk_summary(2, 0.0, 0.0, &[]);
        let mut rei_s = ok_s.reinsurance_verification.clone().unwrap();
        rei_s.numerical_policy_hash = stripped_pol.policy_hash.clone();
        s_stripped.reinsurance_verification = Some(rei_s);
        let rei_audit_err = p::build_multi_scenario_reinsurance_verification(
            &stripped_pol,
            &[&s_stripped],
            Some(&BTreeMap::new()),
        )
        .unwrap_err();
        assert_eq!(rei_audit_err.family, "reinsurance");
        assert_eq!(rei_audit_err.scenario_indices, vec![2]);
        assert!(rei_audit_err.detail.contains("audit"));
    }

    #[test]
    fn post_march_controls_surface_family_and_scenario_on_merge_and_missing_errors() {
        use crate::pipeline as p;
        use actuarial_math::common::{
            ACCOUNTING_RECONCILIATION_EVIDENCE_KEY as ACC_K,
            ASSET_RECONCILIATION_EVIDENCE_KEY as AST_K, ControlOutcome, DiagnosticRollup,
            IdCoverageLedger, NumericalPolicy, POPULATION_EVIDENCE_KEY as POP_K,
            PolicyCoverageSummary, PublicationStatus, reconcile_assets, reconcile_contract_values,
            reconcile_population, reconcile_reserve_coverage,
        };
        let np = NumericalPolicy::default_policy();
        let cfg = RunConfig::default();
        let mut s3 = mk_summary(3, 0.0, 0.0, &[]);
        let mut s7 = mk_summary(7, 0.0, 0.0, &[]);
        let cv = reconcile_contract_values(&[], &[], &np).unwrap();
        let rsv = reconcile_reserve_coverage(&[], &[], &[], &[], &np).unwrap();
        let ast = reconcile_assets(&[], &[], &[], &np).unwrap();
        s3.contract_value_verification = Some(cv.clone());
        s7.contract_value_verification = Some(cv);
        s3.reserve_coverage_verification = Some(rsv.clone());
        s7.reserve_coverage_verification = Some(rsv);
        s7.population_verification = Some(reconcile_population(&[], &[], &np).unwrap());
        s3.asset_verification = Some(ast.clone());
        let mut bad_ast = ast;
        bad_ast.numerical_policy_hash = "f".repeat(64);
        s7.asset_verification = Some(bad_ast);
        let all = [s3, s7];
        let complete = [&all[0], &all[1]];
        let seed = crate::valuation_cohorts::ValuationVerificationSeed::default();
        let ev = p::collect_multi_scenario_post_march_evidence(p::MultiScenarioEvidenceInput {
            run_config: &cfg,
            outer_scenario_count: 2,
            all_summaries: &all,
            complete_summaries: &complete,
            valuation_seed: &seed,
            numerical_policy: &np,
            model_risk_observed: None,
            multi_scenario_reinsurance: None,
            accounting_by_scenario: &BTreeMap::new(),
            orchestrator_assurance_timing: &Default::default(),
        })
        .unwrap();
        let mut p_led = IdCoverageLedger::freeze(["P1".to_string()]).unwrap();
        p_led.record_completed("P1".into());
        let p_cov = PolicyCoverageSummary {
            run: p_led.finalize(),
            by_block: BTreeMap::new(),
        };
        let mut s_led = IdCoverageLedger::freeze([3u32, 7u32]).unwrap();
        s_led.record_completed(3);
        s_led.record_completed(7);
        let (s_cov, rules, diag) = (
            s_led.finalize(),
            BTreeMap::new(),
            DiagnosticRollup::default(),
        );
        let eval = |e: &p::PostMarchEvidence| {
            p::prepare_pre_replay_controls(p::PreReplayControlInput {
                run_config: &cfg,
                total_policies: 2,
                policy_coverage: &p_cov,
                scenario_coverage: &s_cov,
                diagnostic_rollup: &diag,
                threshold_breaches: &[],
                failed_policies: 0,
                incomplete_scenario_ids: &[],
                has_reinsurance_provenance: false,
                assumption_dispositions: None,
                resolved_valuation_rules: &rules,
                valuation_seed: &seed,
                numerical_policy: Some(&np),
                post_march_evidence: e,
            })
        };
        let pre = eval(&ev);
        let d_37 = pre.control_evidence_digest.clone();
        let (_, ps, rep) = p::finalize_post_march_controls(pre, None, true, None);
        assert_eq!(ps, PublicationStatus::Blocked);
        rep.validate_internal().unwrap();
        for (cid, key, fam, idx) in [
            ("POP-01", POP_K, "population", "[3]"),
            ("AST-01", AST_K, "asset", "[7]"),
            ("ACC-01", ACC_K, "accounting", "[3, 7]"),
        ] {
            let rec = rep
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .unwrap();
            assert_eq!(rec.missing_evidence, vec![key]);
            assert!(
                matches!(&rec.outcome, ControlOutcome::NotEvaluated { reason } if reason.contains(fam) && reason.contains(idx)),
                "{cid}: {:?}",
                rec.outcome
            );
        }
        let mut ev_other = ev;
        ev_other.population_verification = p::FamilyEvidence::Failed(p::PostMarchEvidenceError {
            family: "population",
            scenario_indices: vec![9],
            detail: "missing population verification report".into(),
        });
        assert_ne!(d_37, eval(&ev_other).control_evidence_digest);
    }
}
