//! Reproducible replay capture, zero-recalculation integrity verification,
//! isolated run replay (`#646` REP-01..03), and single-policy post-hoc
//! trace replay (`#314` `replay-trace`).

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use actuarial_math::common::replay::{
    ArtifactRole, CONTROL_EVIDENCE_DIGEST_UNAVAILABLE, DeviceChangeDisclosure,
    EXECUTION_SETTINGS_VERSION, ExecutionSettingsRecord, NestedScenarioDependencies,
    OutputMetricSnapshot, OutputSummaryDigest, REPLAY_BUNDLE_EVIDENCE_KEY,
    REPLAY_VERIFICATION_EVIDENCE_KEY, RandomStreamSpec, ReplayCheckMode,
    ReplayComparisonObservation, ReplayProvenance, ReplayVerificationReport, ReproducibilityClass,
    RetentionTier, evaluate_replay_comparison_with_observation,
};
use actuarial_math::common::{
    ControlCatalog, ControlCheckInput as Inp, ControlEvaluationReport, ControlOutcome as Out,
    EvidenceBag, GpuDispatchProvenance, NumericalPolicy, ProjectionBasis, PublicationStatus,
    ResultQuality, RunManifest, derive_publication_status, sha256_hex, write_manifest,
};
use actuarial_math::interest::KeyRateMethod;
use actuarial_math::trace::{CalculationRecord, CyclePhase, TraceCollector};
use chrono::Utc;
use insurance_core::alm::scenario_runner::ScenarioSummary;
use insurance_core::alm::types::MonthlyBlockResult;
use insurance_core::diagnostics::DiagnosticCollector;
use insurance_core::{
    ReplayBlobInput, ReplayBlobSource, ReplayBundleInput, load_replay_bundle,
    materialize_replay_workspace, verify_replay_bundle_on_disk, write_replay_bundle_with_metrics,
};
use rips::engine::{ProgressWriter, RunConfig};

use crate::alm_setup::{apply_stochastic_factor_state, build_economic_scenario};
use crate::build_info::{BuildInfo, BuildInfoExt};
use crate::contracts::Contract;
use crate::engine_cache::EngineCache;
use crate::pipeline::{
    PrepareAlmRunRequest, load_and_validate_run_config, validate_economic_scenario_equity_returns,
    with_prepared_alm_run,
};

fn reserve_metric_id(basis: &str) -> &'static str {
    match basis {
        "gaap" => "gaap_reserve",
        "tax" => "tax_reserve",
        _ => "statutory_reserve",
    }
}

fn model_risk_metric_id(metric_key: &str) -> &'static str {
    if let Some(basis) = metric_key.strip_prefix("final_reserves.") {
        reserve_metric_id(basis)
    } else if metric_key == "total_net_cash_outflow" {
        "cash_flow"
    } else {
        "account_value"
    }
}

fn snap(metric_id: &str, scope_id: &str, metric_name: &str, value: f64) -> OutputMetricSnapshot {
    OutputMetricSnapshot {
        metric_id: metric_id.into(),
        scope_id: scope_id.into(),
        metric_name: metric_name.into(),
        reproducibility_class: ReproducibilityClass::ComputationalArtifact,
        value,
    }
}

pub(crate) fn output_summary_from_projection(
    total_policies: usize,
    successful_policies: usize,
    failed_policies: usize,
    total_transactions: usize,
    blocks_processed: usize,
    block_results: &std::collections::HashMap<String, Vec<MonthlyBlockResult>>,
) -> OutputSummaryDigest {
    let mut metrics = Vec::new();
    let mut block_ids: Vec<&String> = block_results.keys().collect();
    block_ids.sort();
    for block_id in block_ids {
        let months = &block_results[block_id];
        let Some(last) = months.last() else { continue };
        metrics.push(snap(
            "account_value",
            block_id,
            "ending_account_value",
            last.total_account_value,
        ));
        metrics.push(snap(
            "account_value",
            block_id,
            "ending_asset_market_value",
            last.ending_asset_portfolio.market_value,
        ));
        let cum_cf: f64 = months.iter().map(|m| m.cash_flows.net_cash_flow).sum();
        metrics.push(snap(
            "cash_flow",
            block_id,
            "cumulative_net_cash_flow",
            cum_cf,
        ));
        let mut bases: Vec<(&String, &f64)> = last.total_reserves.iter().collect();
        bases.sort_by(|a, b| a.0.cmp(b.0));
        for (basis, val) in bases {
            metrics.push(snap(
                reserve_metric_id(basis),
                block_id,
                &format!("ending_reserve:{basis}"),
                *val,
            ));
        }
    }
    OutputSummaryDigest {
        total_policies,
        successful_policies,
        failed_policies,
        total_transactions,
        blocks_processed,
        aggregate_checksum: String::new(),
        metrics,
    }
    .with_computed_checksum()
}

pub(crate) fn output_summary_from_scenarios(
    total_policies: usize,
    successful_policies: usize,
    failed_policies: usize,
    blocks_processed: usize,
    summaries: &[ScenarioSummary],
    baseline_drift: Option<
        &BTreeMap<String, actuarial_math::optimal_transport::DistributionDriftSummary>,
    >,
) -> OutputSummaryDigest {
    let mut sorted: Vec<&ScenarioSummary> = summaries.iter().collect();
    sorted.sort_by_key(|s| s.scenario_index);
    let mut metrics = Vec::new();
    for s in sorted {
        let scope = format!("SCEN_{}", s.scenario_index);
        metrics.push(snap(
            "account_value",
            &scope,
            "final_total_account_value",
            s.final_total_account_value,
        ));
        metrics.push(snap(
            "account_value",
            &scope,
            "ending_asset_market_value",
            s.ending_asset_market_value,
        ));
        metrics.push(snap(
            "cash_flow",
            &scope,
            "total_net_cash_flow",
            s.total_net_cash_flow,
        ));
        let mut bases: Vec<(&String, &f64)> = s.final_reserves.iter().collect();
        bases.sort_by(|a, b| a.0.cmp(b.0));
        for (basis, val) in bases {
            metrics.push(snap(
                reserve_metric_id(basis),
                &scope,
                &format!("final_reserve:{basis}"),
                *val,
            ));
        }
    }
    if let Some(drift_map) = baseline_drift {
        for (metric_key, drift) in drift_map {
            let mid = model_risk_metric_id(metric_key);
            for (field, val) in [
                ("w1", drift.w1),
                ("w2", drift.w2),
                ("mean_shift", drift.mean_shift),
                ("std_shift", drift.std_shift),
                ("cte70_shift", drift.cte70_shift),
                ("n_baseline", drift.n_baseline as f64),
            ] {
                metrics.push(snap(
                    mid,
                    "MODEL_RISK_DRIFT",
                    &format!("{metric_key}:{field}"),
                    val,
                ));
            }
        }
    }
    OutputSummaryDigest {
        total_policies,
        successful_policies,
        failed_policies,
        total_transactions: 0,
        blocks_processed,
        aggregate_checksum: String::new(),
        metrics,
    }
    .with_computed_checksum()
}

fn blob_input(
    artifact_id: String,
    role: ArtifactRole,
    logical_path: String,
    access_note: String,
    config_path: Vec<String>,
    source: ReplayBlobSource,
) -> ReplayBlobInput {
    ReplayBlobInput {
        artifact_id,
        role,
        logical_path,
        reproducibility_class: ReproducibilityClass::MarketInput,
        retention_tier: RetentionTier::ImmutableContentAddressedBlob,
        access_note,
        required: true,
        config_path,
        source,
    }
}

/// Resolved input dependency recorded at the moment the engine opens it so
/// replay bundle capture and workspace rebinding consume a single list (`#849`).
#[derive(Debug, Clone)]
pub(crate) struct RecordedInputDependency {
    pub artifact_id: String,
    pub role: ArtifactRole,
    pub config_path: Vec<String>,
    pub fallback_prefix: String,
    pub resolved_path: PathBuf,
    /// When set, overrides `logical_path_for_input(&resolved_path, ...)` so
    /// directory-relative byte sets (e.g. AIRG scenarios) preserve their exact
    /// relative paths.
    pub explicit_logical_path: Option<String>,
    pub access_note: String,
    pub source: ReplayBlobSource,
}

/// Single ordered list of resolved in-memory byte dependencies recorded at the
/// exact moment each file is opened (`#849` — eliminates open-to-capture TOCTOU).
#[derive(Debug, Default, Clone)]
pub(crate) struct RecordedInputDependencies {
    entries: Vec<RecordedInputDependency>,
}

impl RecordedInputDependencies {
    #[expect(clippy::too_many_arguments)]
    pub fn record_bytes(
        &mut self,
        artifact_id: impl Into<String>,
        role: ArtifactRole,
        config_path: &[&str],
        fallback_prefix: impl Into<String>,
        resolved_path: PathBuf,
        bytes: Vec<u8>,
        access_note: impl Into<String>,
    ) {
        self.entries.push(RecordedInputDependency {
            artifact_id: artifact_id.into(),
            role,
            config_path: config_path.iter().map(|s| (*s).to_string()).collect(),
            fallback_prefix: fallback_prefix.into(),
            resolved_path,
            explicit_logical_path: None,
            access_note: access_note.into(),
            source: ReplayBlobSource::Bytes(bytes),
        });
    }

    pub fn record_logical_bytes(
        &mut self,
        artifact_id: impl Into<String>,
        role: ArtifactRole,
        logical_path: impl Into<String>,
        config_path: &[&str],
        bytes: Vec<u8>,
        access_note: impl Into<String>,
    ) {
        let lp = logical_path.into();
        self.entries.push(RecordedInputDependency {
            artifact_id: artifact_id.into(),
            role,
            config_path: config_path.iter().map(|s| (*s).to_string()).collect(),
            fallback_prefix: String::new(),
            resolved_path: PathBuf::from(&lp),
            explicit_logical_path: Some(lp),
            access_note: access_note.into(),
            source: ReplayBlobSource::Bytes(bytes),
        });
    }

    pub fn record_logical_shared_bytes(
        &mut self,
        artifact_id: impl Into<String>,
        role: ArtifactRole,
        logical_path: impl Into<String>,
        config_path: &[&str],
        bytes: std::sync::Arc<[u8]>,
        access_note: impl Into<String>,
    ) {
        let lp = logical_path.into();
        self.entries.push(RecordedInputDependency {
            artifact_id: artifact_id.into(),
            role,
            config_path: config_path.iter().map(|s| (*s).to_string()).collect(),
            fallback_prefix: String::new(),
            resolved_path: PathBuf::from(&lp),
            explicit_logical_path: Some(lp),
            access_note: access_note.into(),
            source: ReplayBlobSource::SharedBytes(bytes),
        });
    }

    pub fn record_entry(&mut self, entry: RecordedInputDependency) {
        self.entries.push(entry);
    }

    pub fn extend(&mut self, other: Self) {
        self.entries.extend(other.entries);
    }

    pub fn has_artifact_id(&self, artifact_id: &str) -> bool {
        self.entries.iter().any(|e| e.artifact_id == artifact_id)
    }

    pub fn into_blob_inputs(self, data_dir: &Path) -> Result<Vec<ReplayBlobInput>, String> {
        let mut out = Vec::with_capacity(self.entries.len());
        for dep in self.entries {
            let logical_path = match dep.explicit_logical_path {
                Some(lp) => lp,
                None => logical_path_for_input(&dep.resolved_path, data_dir, &dep.fallback_prefix),
            };
            out.push(blob_input(
                dep.artifact_id,
                dep.role,
                logical_path,
                dep.access_note,
                dep.config_path,
                dep.source,
            ));
        }
        Ok(out)
    }
}

pub(crate) fn logical_path_for_input(
    path: &Path,
    data_dir: &Path,
    fallback_prefix: &str,
) -> String {
    match path.strip_prefix(data_dir) {
        Ok(r) if !r.components().any(|c| matches!(c, Component::ParentDir)) => {
            r.to_string_lossy().replace('\\', "/")
        }
        _ => format!(
            "{fallback_prefix}/{}",
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("artifact.dat")
        ),
    }
}

#[derive(Default)]
struct CaptureWalkStats {
    dirs_walked: usize,
    files_visited: usize,
}

fn collect_prefixed_files(
    dir: &Path,
    base: &Path,
    role: ArtifactRole,
    artifact_id_prefix: &str,
    logical_prefix: &str,
    out: &mut Vec<ReplayBlobInput>,
    stats: &mut CaptureWalkStats,
) -> Result<(), String> {
    if !dir.is_dir() {
        return Ok(());
    }
    stats.dirs_walked += 1;
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("read '{}': {e}", dir.display()))?
        .map(|res| {
            res.map(|ent| ent.path())
                .map_err(|e| format!("read entry in '{}': {e}", dir.display()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_prefixed_files(
                &path,
                base,
                role,
                artifact_id_prefix,
                logical_prefix,
                out,
                stats,
            )?;
        } else if path.is_file() {
            stats.files_visited += 1;
            let rel = path
                .strip_prefix(base)
                .map_err(|e| format!("strip_prefix '{}': {e}", path.display()))?
                .to_string_lossy()
                .replace('\\', "/");
            let logical_path = if logical_prefix.is_empty() {
                rel.clone()
            } else {
                format!("{logical_prefix}/{rel}")
            };
            let artifact_id = if artifact_id_prefix.is_empty() {
                rel
            } else {
                format!("{artifact_id_prefix}:{rel}")
            };
            out.push(blob_input(
                artifact_id,
                role,
                logical_path,
                "content-addressed copy of valuation file".into(),
                Vec::new(),
                ReplayBlobSource::FilePath(path),
            ));
        }
    }
    Ok(())
}

fn collect_sorted_files(
    dir: &Path,
    base: &Path,
    role: ArtifactRole,
    out: &mut Vec<ReplayBlobInput>,
    stats: &mut CaptureWalkStats,
) -> Result<(), String> {
    collect_prefixed_files(dir, base, role, "", "", out, stats)
}

#[expect(clippy::too_many_arguments)]
fn push_required_file(
    path: &Path,
    data_dir: &Path,
    artifact_id: &str,
    config_path: &[&str],
    fallback_prefix: &str,
    role: ArtifactRole,
    out: &mut Vec<ReplayBlobInput>,
    stats: &mut CaptureWalkStats,
) -> Result<(), String> {
    stats.files_visited += 1;
    if !path.is_file() {
        return Err(format!(
            "configured prerequisite '{}' ({}) could not be pinned: file does not exist or is not a regular file",
            artifact_id,
            path.display()
        ));
    }
    let rel = logical_path_for_input(path, data_dir, fallback_prefix);
    out.push(blob_input(
        artifact_id.into(),
        role,
        rel,
        format!("content-addressed copy for {artifact_id}"),
        config_path.iter().map(|s| (*s).to_string()).collect(),
        ReplayBlobSource::FilePath(path.to_path_buf()),
    ));
    Ok(())
}

#[derive(Debug)]
pub(crate) struct CapturedReplayBundle {
    pub provenance: ReplayProvenance,
    pub metrics: rips::engine::ReplayCaptureMetrics,
}

/// Select the minimal deterministic subset of open-time static valuation files
/// needed to replay the current run (`#856`).
///
/// Combines the explicit transitive static closure (run products, reinsurance
/// catalog product codes, referenced valuation methods, assumption bundles,
/// resolved assumption components, product/bundle table references including
/// improvement scales and tax tables) with runtime-observed accesses from the
/// per-job tracked `RateTableRegistry` and `ValuationAssumptionRegistry`.
#[expect(clippy::too_many_arguments)]
pub(crate) fn select_narrow_static_blobs(
    static_catalog: &crate::engine_cache::StaticReplayCatalog,
    run_config: &RunConfig,
    product_catalog: &crate::product_catalog::ProductCatalog,
    per_outer: &crate::alm_setup::PerProductOuter,
    resolved_valuation_rules: &BTreeMap<
        String,
        BTreeMap<String, actuarial_math::common::ResolvedValuationRule>,
    >,
    reinsurance: Option<&crate::pipeline::LoadedReinsurance>,
    assumption_registry: &flexible_engine::valuation_assumptions::ValuationAssumptionRegistry,
    rate_table_registry: &actuarial_math::common::RateTableRegistry,
) -> Vec<crate::engine_cache::RecordedStaticBlob> {
    use std::collections::BTreeSet;

    let mut product_ids: BTreeSet<String> = BTreeSet::new();
    let mut method_names: BTreeSet<String> = BTreeSet::new();
    let mut bundle_ids: BTreeSet<String> = assumption_registry.accessed_bundles();
    let mut table_names: BTreeSet<String> = rate_table_registry.accessed_tables();

    fn record_ul_tables(
        cfg: &flexible_engine::product_config::ProductConfigFile,
        table_names: &mut BTreeSet<String>,
    ) {
        if let Some(ref t) = cfg.corridor_factors_table {
            table_names.insert(t.clone());
        }
        for m in &cfg.rate_table_mappings {
            table_names.insert(m.table.clone());
        }
        if let Some(ref basic) = cfg.basic_no_lapse_guarantee
            && let Some(ref t) = basic.minimum_monthly_premium_table
        {
            table_names.insert(t.clone());
        }
        if let Some(ref nlg) = cfg.enhanced_no_lapse_guarantee {
            if let Some(ref t) = nlg.schedule_table {
                table_names.insert(t.clone());
            }
            for sa in &nlg.shadow_accounts {
                table_names.insert(sa.coi_table_role.clone());
            }
            if let Some(ref cg) = nlg.cg_buckets {
                table_names.insert(cg.coi_table_a_role.clone());
                table_names.insert(cg.coi_table_b_role.clone());
            }
        }
        if let Some(ref bc) = cfg.banded_coi {
            for band in &bc.bands {
                if let flexible_engine::product_config::BandedCoiRateBasisConfig::RateTable {
                    table_name,
                } = &band.rate_basis
                {
                    table_names.insert(table_name.clone());
                }
            }
        }
        if let Some(ref tax) = cfg.tax_qualification {
            for t in [
                tax.cvat_nsp_table.as_deref(),
                tax.gpt_gsp_table.as_deref(),
                tax.gpt_glp_table.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                table_names.insert(t.to_string());
            }
        }
    }

    fn record_bases(
        bases: &[flexible_engine::product_config::ValuationBasisConfig],
        method_names: &mut BTreeSet<String>,
        bundle_ids: &mut BTreeSet<String>,
    ) {
        for b in bases {
            if let Some(ref m) = b.method {
                method_names.insert(m.clone());
            }
            if let Some(ref s) = b.assumption_set {
                bundle_ids.insert(s.clone());
            }
        }
    }

    for (pid, decl) in &product_catalog.declarations {
        if static_catalog.products_by_id.contains_key(pid) {
            product_ids.insert(pid.clone());
        }
        record_bases(decl.valuation_bases(), &mut method_names, &mut bundle_ids);
        for rule in decl.valuation_rules() {
            if let Some(ref m) = rule.method {
                method_names.insert(m.clone());
            }
            bundle_ids.insert(rule.assumption_set.clone());
        }
        match decl {
            crate::product_catalog::ProductDeclaration::UniversalLife(cfg) => {
                record_ul_tables(cfg, &mut table_names);
            }
            crate::product_catalog::ProductDeclaration::Iswl(d) => {
                table_names.insert(d.template.coi_rates.clone());
                if let actuarial_math::policy_month::iswl_template::LoadDesign::NetPremium {
                    ref net_premium_per_unit_table,
                } = d.template.load_design
                {
                    table_names.insert(net_premium_per_unit_table.clone());
                }
            }
            crate::product_catalog::ProductDeclaration::Fixed(_)
            | crate::product_catalog::ProductDeclaration::DeferredAnnuity(_)
            | crate::product_catalog::ProductDeclaration::ParWl(_) => {}
        }
    }
    for cfg in product_catalog.effective_ul_configs.values() {
        record_bases(&cfg.valuation_bases, &mut method_names, &mut bundle_ids);
        record_ul_tables(cfg, &mut table_names);
    }
    for cfg in product_catalog.cohort_ul_configs.values() {
        record_bases(&cfg.valuation_bases, &mut method_names, &mut bundle_ids);
        record_ul_tables(cfg, &mut table_names);
    }
    for bases in product_catalog.cohort_non_ul_bases.values() {
        record_bases(bases, &mut method_names, &mut bundle_ids);
    }
    for by_basis in resolved_valuation_rules.values() {
        for rule in by_basis.values() {
            if !rule.method.is_empty() {
                method_names.insert(rule.method.clone());
            }
            bundle_ids.insert(rule.assumption_set.clone());
        }
    }
    if let Some(reins) = reinsurance {
        for a in &reins.config.assignments {
            for code in &a.product_codes {
                if static_catalog.products_by_id.contains_key(code) {
                    product_ids.insert(code.clone());
                }
            }
        }
    }
    if let Some(ref explicit_outer) = run_config.outer_loop_assumption_bundle {
        bundle_ids.insert(explicit_outer.clone());
    }
    for set in run_config.basis_overrides.values() {
        bundle_ids.insert(set.clone());
    }
    for po in per_outer.values() {
        bundle_ids.insert(po.set.clone());
    }

    let mut component_keys: BTreeSet<(String, String)> = BTreeSet::new();
    for bid in &bundle_ids {
        for bundle in assumption_registry.bundles_for_id(bid) {
            if !bundle.mortality.table.is_empty() {
                table_names.insert(bundle.mortality.table.clone());
            }
            if let Some(ref imp) = bundle.mortality.improvement {
                table_names.insert(imp.scale.clone());
            }
            if let Some(ref base) = bundle.behavior.lapse.base
                && !base.table.is_empty()
            {
                table_names.insert(base.table.clone());
            }
            for key in &bundle.resolved_components {
                component_keys.insert(key.clone());
            }
        }
    }

    // Deduplicate and emit in deterministic (role, logical_path) order.
    let mut selected: BTreeMap<(ArtifactRole, String), crate::engine_cache::RecordedStaticBlob> =
        BTreeMap::new();
    let mut push_blob = |blob: &crate::engine_cache::RecordedStaticBlob| {
        selected
            .entry((blob.role, blob.logical_path.clone()))
            .or_insert_with(|| blob.clone());
    };

    for pid in &product_ids {
        if let Some(blob) = static_catalog.products_by_id.get(pid) {
            push_blob(blob);
        }
    }
    for mname in &method_names {
        if let Some(&idx) = static_catalog.methods_by_name.get(mname)
            && let Some(blob) = static_catalog.method_files.get(idx)
        {
            push_blob(blob);
        }
    }
    for bid in &bundle_ids {
        if let Some(blobs) = static_catalog.assumptions_by_id.get(bid) {
            for blob in blobs {
                push_blob(blob);
            }
        }
    }
    for key in &component_keys {
        if let Some(blob) = static_catalog.components_by_key.get(key) {
            push_blob(blob);
        }
    }
    for tname in &table_names {
        if let Some(blobs) = static_catalog.tables_by_name.get(tname) {
            for blob in blobs {
                push_blob(blob);
            }
        }
    }

    selected.into_values().collect()
}

pub(crate) struct CaptureReplayBundleArgs<'a> {
    pub run_id: &'a str,
    pub run_mode: &'a str,
    pub raw_run_config_json: &'a str,
    pub run_config: &'a RunConfig,
    pub data_dir: &'a Path,
    pub output_dir: &'a Path,
    pub scenario_dir: Option<&'a Path>,
    pub contracts: &'a [Contract],
    pub db_vul_alloc_map: Option<&'a crate::alm_setup::VulAllocMap>,
    pub recorded_inputs: RecordedInputDependencies,
    pub narrow_static_blobs: Vec<crate::engine_cache::RecordedStaticBlob>,
    pub numerical_policy: &'a NumericalPolicy,
    pub gpu_dispatch: Option<&'a GpuDispatchProvenance>,
    pub post_march_evidence: &'a crate::pipeline::PostMarchEvidence,
    pub scenario_credit_spread: Option<f64>,
    pub control_evidence_digest: Option<String>,
    pub output_summary: OutputSummaryDigest,
    pub static_load_metrics: Option<&'a crate::engine_cache::StaticAssetLoadMetrics>,
}

#[expect(clippy::too_many_arguments)]
fn build_execution_settings(
    run_mode: &str,
    rc: &RunConfig,
    gpu_dispatch: Option<&GpuDispatchProvenance>,
    gpu_routing: Option<&actuarial_math::common::GpuRoutingReport>,
    krd_method: Option<KeyRateMethod>,
    scenario_credit_spread: Option<f64>,
    degradation_counts: &BTreeMap<String, usize>,
    numerical_policy: &NumericalPolicy,
    control_evidence_digest: Option<String>,
) -> ExecutionSettingsRecord {
    let catalog = ControlCatalog::current();
    let control_evidence_digest = control_evidence_digest
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| CONTROL_EVIDENCE_DIGEST_UNAVAILABLE.to_string());
    let mut execution_settings = ExecutionSettingsRecord {
        settings_version: Some(EXECUTION_SETTINGS_VERSION.into()),
        run_mode: run_mode.into(),
        parallel: rc.parallel,
        asset_model: rc.asset_model.clone(),
        inner_loop_frequency: rc.inner_loop.as_ref().map(|il| il.frequency.clone()),
        inner_loop_bases: match rc.inner_loop.as_ref() {
            Some(il) => il.bases.clone(),
            None => Vec::new(),
        },
        monthly_until: rc.inner_loop.as_ref().and_then(|il| il.monthly_until),
        use_gpu_requested: rc.use_gpu,
        gpu_attached: gpu_dispatch.is_some_and(|g| g.attached),
        gpu_backend: gpu_dispatch.and_then(|g| g.backend.clone()),
        gpu_device: gpu_dispatch.and_then(|g| g.device.clone()),
        full_mechanics_horizon_months: rc.full_mechanics_horizon_months,
        remote_workers: rc
            .remote_workers
            .as_ref()
            .map(|rw| rw.worker_urls.join(",")),
        cte_aggregation_grouping: rc.cte_aggregation_grouping.map(|g| format!("{g:?}")),
        reconciliation_mode: Some(
            rc.reconciliation_mode
                .unwrap_or_default()
                .as_str()
                .to_string(),
        ),
        decrement_mode: (!rc.decrement_mode.is_expected_fractional()).then_some(rc.decrement_mode),
        krd_method: krd_method.map(|k| format!("{k:?}")),
        scenario_credit_spread,
        gpu_routing: gpu_routing.cloned(),
        fallback_counts: degradation_counts.clone(),
        control_catalog_version: catalog.catalog_version,
        control_catalog_hash: catalog.catalog_hash,
        numerical_policy_version: numerical_policy.policy_version.clone(),
        numerical_policy_hash: numerical_policy.policy_hash.clone(),
        control_evidence_digest,
    };
    execution_settings.merge_gpu_routing_fallbacks();
    execution_settings
}

pub(crate) fn capture_carrier_replay_bundle(
    args: CaptureReplayBundleArgs<'_>,
) -> Result<CapturedReplayBundle, String> {
    let timer = insurance_core::alm::ComponentTimer::start();
    let mut walk = CaptureWalkStats::default();
    let rc = args.run_config;
    // Start with the single list of resolved dependencies recorded when opening them (#849),
    // plus the narrowed zero-copy static valuation blobs selected for this run (#856).
    let mut recorded = args.recorded_inputs;
    for blob in args.narrow_static_blobs {
        recorded.record_logical_shared_bytes(
            blob.artifact_id,
            blob.role,
            blob.logical_path,
            &[],
            blob.bytes,
            "content-addressed copy of valuation file captured at open time",
        );
    }
    let mut inputs = recorded.into_blob_inputs(args.data_dir)?;
    let recorded_ids: HashSet<String> = inputs.iter().map(|i| i.artifact_id.clone()).collect();

    if rc.contract_source == "database" && !recorded_ids.contains("db_contract_snapshot") {
        let bytes = crate::contracts::serialize_contract_snapshot_v1(
            args.contracts,
            args.db_vul_alloc_map,
        )?;
        inputs.push(blob_input(
            "db_contract_snapshot".into(),
            ArtifactRole::ContractSnapshot,
            "snapshots/contracts.v1.json".into(),
            "lossless versioned JSON snapshot of PostgreSQL contracts".into(),
            vec!["contract_file".into()],
            ReplayBlobSource::Bytes(bytes),
        ));
    } else if rc.contract_source != "database"
        && let Some(ref cfile) = rc.contract_file
        && !recorded_ids.contains("contract_snapshot")
    {
        let resolved = crate::util::resolve_relative(args.data_dir, cfile);
        push_required_file(
            &resolved,
            args.data_dir,
            "contract_snapshot",
            &["contract_file"],
            "snapshots",
            ArtifactRole::ContractSnapshot,
            &mut inputs,
            &mut walk,
        )?;
    }

    if let Some(ref pm) = rc.product_mappings {
        if !recorded_ids.contains("product_mappings") {
            let resolved = crate::util::resolve_relative(args.data_dir, pm);
            push_required_file(
                &resolved,
                args.data_dir,
                "product_mappings",
                &["product_mappings"],
                "config",
                ArtifactRole::AccountMapping,
                &mut inputs,
                &mut walk,
            )?;
        }
    } else if !recorded_ids.contains("product_mappings")
        && let Some(parent) = args.data_dir.parent()
    {
        let default_pm = parent.join("config/product_mappings.toml");
        if default_pm.is_file() {
            push_required_file(
                &default_pm,
                parent,
                "product_mappings",
                &["product_mappings"],
                "config",
                ArtifactRole::AccountMapping,
                &mut inputs,
                &mut walk,
            )?;
        }
    }

    for (id, opt_path, cfg_key, role) in [
        (
            "reinsurance_config",
            rc.reinsurance_config.as_deref(),
            "reinsurance_config",
            ArtifactRole::ReinsuranceConfig,
        ),
        (
            "holdings_file",
            rc.holdings_file.as_deref(),
            "holdings_file",
            ArtifactRole::MarketData,
        ),
        (
            "buckets_file",
            rc.buckets_file.as_deref(),
            "buckets_file",
            ArtifactRole::MarketData,
        ),
        (
            "withdrawals_file",
            rc.withdrawals_file.as_deref(),
            "withdrawals_file",
            ArtifactRole::MarketData,
        ),
        (
            "credit_spread_file",
            rc.credit_spread_file.as_deref(),
            "credit_spread_file",
            ArtifactRole::MarketData,
        ),
        (
            "credit_spread_ultimate_file",
            rc.credit_spread_ultimate_file.as_deref(),
            "credit_spread_ultimate_file",
            ArtifactRole::MarketData,
        ),
        (
            "blocks_file",
            rc.blocks_file.as_deref(),
            "blocks_file",
            ArtifactRole::MarketData,
        ),
        (
            "numerical_policy_file",
            rc.numerical_policy_file.as_deref(),
            "numerical_policy_file",
            ArtifactRole::NumericalPolicy,
        ),
        (
            "projection_assumptions",
            rc.projection_assumptions.as_deref(),
            "projection_assumptions",
            ArtifactRole::AssumptionBundle,
        ),
    ] {
        if let Some(p) = opt_path
            && !recorded_ids.contains(id)
        {
            let resolved = crate::util::resolve_relative(args.data_dir, p);
            push_required_file(
                &resolved,
                args.data_dir,
                id,
                &[cfg_key],
                id,
                role,
                &mut inputs,
                &mut walk,
            )?;
        }
    }

    if let Some(ref mr_cfg) = rc.model_risk
        && let Some(ref base_path) = mr_cfg.baseline_scenarios_file
        && !recorded_ids.contains("model_risk_baseline")
    {
        let resolved = crate::util::resolve_relative(args.data_dir, base_path);
        push_required_file(
            &resolved,
            args.data_dir,
            "model_risk_baseline",
            &["model_risk", "baseline_scenarios_file"],
            "model_risk",
            ArtifactRole::ModelRiskBaseline,
            &mut inputs,
            &mut walk,
        )?;
    }

    if let Some(il_sources) = rc
        .inner_loop
        .as_ref()
        .and_then(|il| il.inner_loop_scenarios.as_ref())
    {
        if let Some(ref pvm) = il_sources.prescribed_vm20
            && !recorded_ids.contains("inner_loop_prescribed_vm20")
        {
            let resolved = crate::util::resolve_relative(args.data_dir, pvm);
            push_required_file(
                &resolved,
                args.data_dir,
                "inner_loop_prescribed_vm20",
                &["inner_loop", "inner_loop_scenarios", "prescribed_vm20"],
                "scenarios",
                ArtifactRole::InnerLoopScenario,
                &mut inputs,
                &mut walk,
            )?;
        }
        for (idx, ns) in il_sources.sets.iter().enumerate() {
            match &ns.source {
                rips::engine::ScenarioSourceKind::Cir { config } => {
                    let art_id = format!("inner_loop_set:{}:cir", ns.name);
                    if !recorded_ids.contains(&art_id) {
                        let resolved = crate::util::resolve_relative(args.data_dir, config);
                        let idx_s = idx.to_string();
                        push_required_file(
                            &resolved,
                            args.data_dir,
                            &art_id,
                            &[
                                "inner_loop",
                                "inner_loop_scenarios",
                                "sets",
                                &idx_s,
                                "source",
                                "config",
                            ],
                            "scenarios",
                            ArtifactRole::InnerLoopScenario,
                            &mut inputs,
                            &mut walk,
                        )?;
                    }
                }
                rips::engine::ScenarioSourceKind::Airg { dir } => {
                    let prefix = format!("inner_loop_sets/{}/", ns.name);
                    let already = inputs.iter().any(|i| {
                        i.role == ArtifactRole::InnerLoopScenario
                            && i.logical_path.starts_with(&prefix)
                    });
                    if !already {
                        let resolved = crate::util::resolve_relative(args.data_dir, dir);
                        if !resolved.is_dir() {
                            return Err(format!(
                                "configured prerequisite 'inner_loop_set:{}:airg' ({}) could not be pinned: directory does not exist",
                                ns.name,
                                resolved.display()
                            ));
                        }
                        collect_prefixed_files(
                            &resolved,
                            &resolved,
                            ArtifactRole::InnerLoopScenario,
                            &format!("inner_loop_set:{}:airg", ns.name),
                            &format!("inner_loop_sets/{}", ns.name),
                            &mut inputs,
                            &mut walk,
                        )?;
                    }
                }
                _ => {}
            }
        }
    }

    // Static valuation directories (`products/`, `assumptions/`,
    // `assumption-components/`, `valuation-methods/`, `tables/`) are captured
    // at open time inside `EngineCache` and `projection_assumptions` is recorded
    // at load time — never rescan them from disk after calculation (#849).
    if let Some(sdir) = args.scenario_dir
        && !inputs
            .iter()
            .any(|i| i.role == ArtifactRole::ScenarioSource)
    {
        collect_sorted_files(
            sdir,
            sdir,
            ArtifactRole::ScenarioSource,
            &mut inputs,
            &mut walk,
        )?;
    }

    let mut random_streams = Vec::new();
    let (inner_mode, inner_cnt, cte_level, crn, seed_formula, access_deps) =
        match rc.inner_loop.as_ref().and_then(|il| il.stochastic.as_ref()) {
            Some(st) => {
                if !recorded_ids.contains("inner_loop_scenario_template") {
                    let resolved =
                        crate::util::resolve_relative(args.data_dir, &st.scenario_template_file);
                    push_required_file(
                        &resolved,
                        args.data_dir,
                        "inner_loop_scenario_template",
                        &["inner_loop", "stochastic", "scenario_template_file"],
                        "scenarios",
                        ArtifactRole::InnerLoopScenario,
                        &mut inputs,
                        &mut walk,
                    )?;
                }
                let rule = if st.common_random_numbers {
                    "seed + alm_month * 10_000 (CRN)"
                } else {
                    "seed + outer_scenario_index * 1_000_000 + alm_month * 10_000"
                };
                random_streams.push(RandomStreamSpec {
                    stream_id: "inner_loop_stochastic".into(),
                    algorithm: "chacha20_seeded".into(),
                    seed: st.seed,
                    common_random_numbers: st.common_random_numbers,
                    derivation_rule: rule.into(),
                });
                (
                    "stochastic_template".into(),
                    st.num_scenarios,
                    Some(st.cte_level),
                    st.common_random_numbers,
                    rule.into(),
                    vec![st.scenario_template_file.clone()],
                )
            }
            None => (
                if rc.inner_loop.is_some() {
                    "deterministic_inner_loop"
                } else {
                    "none"
                }
                .into(),
                0,
                None,
                false,
                "none".into(),
                Vec::new(),
            ),
        };

    if let actuarial_math::policy_month::DecrementMode::DiscreteStochastic { seed } =
        rc.decrement_mode
    {
        random_streams.push(RandomStreamSpec {
            stream_id: "outer_discrete_decrements".into(),
            algorithm: "sha256_53bit_le".into(),
            seed,
            common_random_numbers: false,
            derivation_rule: "SHA-256('rips.decrement.v1\\0' || seed_le || scenario_index_le || alm_month_le || stream_u8 || len_le(policy_id) || policy_id)[0..8] >> 11 * 2^-53".into(),
        });
    }

    let execution_settings = build_execution_settings(
        args.run_mode,
        rc,
        args.gpu_dispatch,
        args.post_march_evidence.gpu_routing.as_ref(),
        args.post_march_evidence.krd_method,
        args.scenario_credit_spread,
        &args.post_march_evidence.runtime_degradations,
        args.numerical_policy,
        args.control_evidence_digest,
    );

    let gpu_actually_dispatched = execution_settings.gpu_attached
        && execution_settings
            .gpu_routing_totals()
            .is_none_or(|(dispatched, _, _)| dispatched > 0);
    let reserve_model_tier = if rc.remote_workers.is_some() || gpu_actually_dispatched {
        if rc.full_mechanics_horizon_months.is_some() {
            "hybrid_horizon_graded"
        } else {
            "simplified_kernel"
        }
    } else {
        "full_engine"
    };

    let (_bundle, provenance, store) = write_replay_bundle_with_metrics(
        args.output_dir,
        ReplayBundleInput {
            run_id: args.run_id.into(),
            created_at_utc: Utc::now().to_rfc3339(),
            engine_build: BuildInfo::current(),
            raw_run_config_json: args.raw_run_config_json.into(),
            numerical_policy: args.numerical_policy.clone(),
            execution_settings,
            nested_dependencies: NestedScenarioDependencies {
                outer_scenario_count: args.post_march_evidence.outer_scenario_count,
                outer_source_kind: args.run_mode.into(),
                inner_mode,
                inner_scenario_count: inner_cnt,
                cte_level,
                common_random_numbers: crn,
                seed_derivation_formula: seed_formula,
                reserve_model_tier: reserve_model_tier.into(),
                access_dependencies: access_deps,
            },
            random_streams,
            output_summary: args.output_summary,
            inputs,
        },
    )?;
    let timing = timer.finish();
    let files_visited = walk.files_visited.max(store.disk_inputs_read);
    let metrics = rips::engine::ReplayCaptureMetrics {
        wall_ms: timing.wall_ms(),
        cpu_ms: timing.cpu_ms(),
        dirs_walked: walk.dirs_walked,
        files_visited,
        recorded_inputs_count: store.recorded_inputs_count,
        disk_inputs_read: store.disk_inputs_read,
        input_bytes_read: store.input_bytes_read,
        blob_verify_reads: store.blob_verify_reads,
        blob_verify_bytes_read: store.blob_verify_bytes_read,
        bytes_read: store.input_bytes_read + store.blob_verify_bytes_read,
        new_blobs_written: store.new_blobs_written,
        new_blob_bytes_written: store.new_blob_bytes_written,
        bundle_bytes_written: store.bundle_bytes_written,
        total_artifacts: store.total_artifacts,
        static_cache_hit: args.static_load_metrics.map(|m| m.cache_hit),
        static_discovery_files_visited: args.static_load_metrics.map_or(0, |m| m.files_visited),
        static_discovery_bytes_read: args.static_load_metrics.map_or(0, |m| m.bytes_read),
        static_discovery_wall_ms: args.static_load_metrics.map_or(0, |m| m.wall_ms),
    };
    tracing::info!(
        run_id = %args.run_id,
        run_mode = %args.run_mode,
        wall_ms = metrics.wall_ms,
        cpu_ms = ?metrics.cpu_ms,
        dirs_walked = metrics.dirs_walked,
        files_visited = metrics.files_visited,
        recorded_inputs_count = metrics.recorded_inputs_count,
        disk_inputs_read = metrics.disk_inputs_read,
        blob_verify_reads = metrics.blob_verify_reads,
        bytes_read = metrics.bytes_read,
        new_blobs_written = metrics.new_blobs_written,
        new_blob_bytes_written = metrics.new_blob_bytes_written,
        bundle_bytes_written = metrics.bundle_bytes_written,
        total_artifacts = metrics.total_artifacts,
        static_cache_hit = ?metrics.static_cache_hit,
        static_discovery_files_visited = metrics.static_discovery_files_visited,
        static_discovery_bytes_read = metrics.static_discovery_bytes_read,
        static_discovery_wall_ms = metrics.static_discovery_wall_ms,
        "replay bundle captured"
    );
    Ok(CapturedReplayBundle {
        provenance,
        metrics,
    })
}

fn rep_failure_reason(r: &ReplayVerificationReport, default_msg: &str) -> String {
    match r.first_missing_or_changed.as_ref() {
        Some(a) => format!("{:?}: {}", a.kind, a.detail),
        None => match r.first_divergence.as_ref() {
            Some(d) => format!("{}: {}", d.metric_name, d.detail),
            None => default_msg.into(),
        },
    }
}

fn evaluate_replay_controls(
    bundle_present: bool,
    report: Option<&ReplayVerificationReport>,
    omit_replay_evidence: bool,
) -> (ResultQuality, PublicationStatus, ControlEvaluationReport) {
    let catalog = ControlCatalog::current();
    let mut evidence = EvidenceBag::new();
    evidence.insert("control_inventory_frozen");
    evidence.insert("numerical_policy_frozen");
    if bundle_present {
        evidence.insert(REPLAY_BUNDLE_EVIDENCE_KEY);
    }
    if report.is_some() && !omit_replay_evidence {
        evidence.insert(REPLAY_VERIFICATION_EVIDENCE_KEY);
    }

    let mut checks: BTreeMap<String, Inp> = BTreeMap::new();
    for def in &catalog.controls {
        let inp = match def.control_id.as_str() {
            "NUM-01" => Inp::Evaluate(Out::Passed),
            "REP-01" => Inp::Evaluate(match report {
                Some(r) if r.rep01_passed => Out::Passed,
                Some(r) => Out::Failed {
                    reason: rep_failure_reason(r, "REP-01 bundle input integrity failed"),
                },
                None => Out::Failed {
                    reason: "replay verification missing".into(),
                },
            }),
            "REP-02" => Inp::Evaluate(match report {
                Some(r) if r.rep02_passed => Out::Passed,
                Some(r) => Out::Failed {
                    reason: rep_failure_reason(r, "REP-02 execution/output provenance failed"),
                },
                None => Out::Failed {
                    reason: "replay verification missing".into(),
                },
            }),
            "REP-03" => Inp::Evaluate(match report {
                Some(r) if r.rep03_passed => Out::Passed,
                Some(r) => Out::Failed {
                    reason: rep_failure_reason(r, &format!("replay outcome: {:?}", r.outcome)),
                },
                None => Out::Failed {
                    reason: "replay verification missing".into(),
                },
            }),
            "CTL-03" => {
                let ok = report.is_some_and(ReplayVerificationReport::all_passed)
                    && !omit_replay_evidence;
                Inp::Evaluate(if ok {
                    Out::Passed
                } else {
                    Out::Failed {
                        reason: "REP verification failed or evidence omitted".into(),
                    }
                })
            }
            "CMP-01" | "CMP-02" | "CMP-03" => Inp::Exclude {
                reason: "comparison_command_only".into(),
            },
            "MOV-01" | "MOV-02" | "MOV-03" => Inp::Exclude {
                reason: "movement_bridge_command_only".into(),
            },
            "AUD-01" | "AUD-02" | "AUD-03" => Inp::Exclude {
                reason: "assurance_export_command_only".into(),
            },
            "OPS-01" | "OPS-02" | "OPS-03" => Inp::Exclude {
                reason: "operations_command_only".into(),
            },
            _ => Inp::Exclude {
                reason: "carrier_projection_only (not applicable to replay verification)".into(),
            },
        };
        checks.insert(def.control_id.clone(), inp);
    }

    let control_report = catalog.evaluate(&checks, &evidence);
    let ok = report.is_some_and(ReplayVerificationReport::all_passed) && !omit_replay_evidence;
    let rq = if ok {
        ResultQuality::Completed
    } else {
        ResultQuality::Failed
    };
    let ps = derive_publication_status(rq, &control_report, None);
    (rq, ps, control_report)
}

fn finish_replay_command(
    cmd: &str,
    eff_id: &str,
    target_run_id: &str,
    dest_out: &Path,
    bundle_opt: Option<&actuarial_math::common::replay::ReplayBundleManifest>,
    report: &ReplayVerificationReport,
    omit_replay_evidence: bool,
) -> ExitCode {
    let (rq, ps, control_report) =
        evaluate_replay_controls(bundle_opt.is_some(), Some(report), omit_replay_evidence);
    let ok =
        !omit_replay_evidence && report.outcome.is_verified() && ps.allows_production_release();
    let (num_policy, prov) = match bundle_opt {
        Some(b) => (
            Some(b.numerical_policy.clone()),
            Some(b.to_provenance(insurance_core::replay_bundle_rel_path(target_run_id))),
        ),
        None => (None, None),
    };
    let mut manifest = RunManifest::new_completed(
        eff_id.into(),
        Utc::now().date_naive(),
        dest_out.to_string_lossy().into_owned(),
    );
    manifest.status = if ok {
        "completed".into()
    } else {
        "failed".into()
    };
    manifest.engine_build = Some(BuildInfo::current());
    manifest.numerical_policy = num_policy;
    manifest.replay_provenance = prov;
    manifest.result_quality = Some(rq);
    manifest.publication_status = Some(ps);
    manifest.control_report = Some(control_report);
    manifest.replay_verification = if omit_replay_evidence {
        None
    } else {
        Some(report.clone())
    };
    if let Err(e) = write_manifest(&manifest, dest_out) {
        eprintln!("{cmd}: failed writing manifest: {e}");
        return ExitCode::from(2);
    }
    let summary = serde_json::json!({
        "run_id": eff_id,
        "target_run_id": target_run_id,
        "manifest_path": dest_out.join("runs").join(format!("{eff_id}.json")),
        "outcome": report.outcome,
        "expected_device": report.expected_device,
        "observed_device": report.observed_device,
        "simulation_overrides": report.simulation_overrides,
        "checked_artifacts": report.checked_artifacts,
        "verified_artifacts": report.verified_artifacts,
        "compared_metrics": report.compared_metrics,
        "first_divergence": report.first_divergence,
        "first_missing_or_changed": report.first_missing_or_changed,
        "reconstructed_numerical_policy_hash": report.reconstructed_numerical_policy_hash,
        "result_quality": rq,
        "publication_status": ps,
    });
    match serde_json::to_string(&summary) {
        Ok(line) => println!("{line}"),
        Err(e) => {
            eprintln!("{cmd}: failed serializing summary: {e}");
            return ExitCode::from(2);
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

struct InnerReplayObservation {
    output_summary: OutputSummaryDigest,
    execution_settings: ExecutionSettingsRecord,
}

fn read_inner_replay_observation(inner_out: &Path) -> Result<InnerReplayObservation, String> {
    let runs_sub = inner_out.join("runs");
    let entries =
        fs::read_dir(&runs_sub).map_err(|e| format!("read '{}': {e}", runs_sub.display()))?;
    for ent in entries {
        let p = ent
            .map_err(|e| format!("read entry in '{}': {e}", runs_sub.display()))?
            .path();
        let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !fname.ends_with(".json")
            || fname.ends_with("_monthly.json")
            || fname.ends_with("_scenarios.json")
            || fname.ends_with("_dirsa.json")
            || fname.ends_with("_comparison.json")
            || fname.ends_with("_movement.json")
            || fname.ends_with("_assurance.json")
            || fname.ends_with("_assurance_links.json")
            || fname.ends_with("_operations.json")
            || fname.ends_with("_policies.json")
        {
            continue;
        }
        let raw = fs::read_to_string(&p).map_err(|e| format!("read '{}': {e}", p.display()))?;
        let inner_man: RunManifest =
            serde_json::from_str(&raw).map_err(|e| format!("parse '{}': {e}", p.display()))?;
        let Some(prov) = inner_man.replay_provenance else {
            continue;
        };
        let mut obs_es = prov.execution_settings;
        if let Some(ref gd) = inner_man.gpu_dispatch
            && (obs_es.gpu_attached != gd.attached
                || obs_es.gpu_backend != gd.backend
                || obs_es.gpu_device != gd.device)
        {
            return Err(format!(
                "inner manifest '{}' contradicts replay_provenance on gpu_dispatch",
                p.display()
            ));
        }
        match (&obs_es.gpu_routing, &inner_man.gpu_routing) {
            (Some(a), Some(b)) if a != b => {
                return Err(format!(
                    "inner manifest '{}' contradicts replay_provenance on gpu_routing",
                    p.display()
                ));
            }
            (None, Some(b)) => obs_es.gpu_routing = Some(b.clone()),
            _ => {}
        }
        obs_es.merge_gpu_routing_fallbacks();
        return Ok(InnerReplayObservation {
            output_summary: prov.output_summary,
            execution_settings: obs_es,
        });
    }
    Err(format!(
        "no inner RunManifest with replay_provenance under '{}'",
        runs_sub.display()
    ))
}

pub(crate) fn run_verify_run(
    run_id: String,
    output_dir: PathBuf,
    verify_run_id: Option<String>,
    omit_replay_evidence: bool,
) -> ExitCode {
    let report = verify_replay_bundle_on_disk(&output_dir, &run_id);
    let eff_id = match verify_run_id {
        Some(id) => id,
        None => format!("verify-{}", uuid::Uuid::new_v4()),
    };
    let bundle_opt = load_replay_bundle(&output_dir, &run_id).ok();
    finish_replay_command(
        "verify-run",
        &eff_id,
        &run_id,
        &output_dir,
        bundle_opt.as_ref(),
        &report,
        omit_replay_evidence,
    )
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn run_replay_run(
    run_id: String,
    output_dir: PathBuf,
    replay_output_dir: Option<PathBuf>,
    replay_run_id: Option<String>,
    allow_device_change: bool,
    expected_device_override: Option<String>,
    observed_device_override: Option<String>,
    approved_by: Option<String>,
    device_reason: Option<String>,
    equivalence_metric_id: Option<String>,
) -> ExitCode {
    let dest_out = match replay_output_dir {
        Some(d) => d,
        None => output_dir.clone(),
    };
    let eff_id = match replay_run_id {
        Some(id) => id,
        None => format!("replay-{}", uuid::Uuid::new_v4()),
    };

    let ws = match materialize_replay_workspace(&output_dir, &run_id, None) {
        Ok(w) => w,
        Err(err_report) => {
            let bundle_opt = load_replay_bundle(&output_dir, &run_id).ok();
            return finish_replay_command(
                "replay-run",
                &eff_id,
                &run_id,
                &dest_out,
                bundle_opt.as_ref(),
                &err_report,
                false,
            );
        }
    };

    let inner_out = std::env::temp_dir().join(format!("rips-replay-exec-{}", uuid::Uuid::new_v4()));
    let mut cache = EngineCache::new_isolated_replay();
    let max_scen = (ws.bundle.nested_dependencies.outer_scenario_count > 0)
        .then_some(ws.bundle.nested_dependencies.outer_scenario_count as u32);
    let inner_code = match ws.bundle.execution_settings.run_mode.as_str() {
        "projection" => crate::projection::run_projection_with_cache(
            ws.config_path.clone(),
            ws.data_dir.clone(),
            inner_out.clone(),
            true,
            true,
            None,
            None,
            &mut cache,
        ),
        "scenarios" => match ws.scenario_dir.clone() {
            Some(sdir) => {
                let credit_spread = match ws
                    .bundle
                    .execution_settings
                    .required_scenario_credit_spread(&run_id)
                {
                    Ok(s) => s,
                    Err(anomaly) => {
                        let err_report = ReplayVerificationReport {
                            target_run_id: run_id.clone(),
                            mode: ReplayCheckMode::IsolatedRunReplay,
                            outcome:
                                actuarial_math::common::ReplayOutcome::UnavailablePrerequisites,
                            bundle_digest: Some(ws.bundle.bundle_digest.clone()),
                            checked_artifacts: ws.verification.checked_artifacts,
                            verified_artifacts: ws.verification.verified_artifacts,
                            compared_metrics: 0,
                            expected_device: None,
                            observed_device: None,
                            observed_execution_settings: None,
                            simulation_overrides: Vec::new(),
                            device_disclosure: None,
                            anomalies: vec![(*anomaly).clone()],
                            first_missing_or_changed: Some(*anomaly),
                            divergences: Vec::new(),
                            first_divergence: None,
                            reconstructed_numerical_policy_hash: ws
                                .verification
                                .reconstructed_numerical_policy_hash
                                .clone(),
                            advisory_disclosures: Vec::new(),
                            rep01_passed: false,
                            rep02_passed: false,
                            rep03_passed: false,
                        };
                        return finish_replay_command(
                            "replay-run",
                            &eff_id,
                            &run_id,
                            &dest_out,
                            Some(&ws.bundle),
                            &err_report,
                            false,
                        );
                    }
                };
                crate::scenarios::run_scenario_projection_with_cache(
                    ws.config_path.clone(),
                    sdir,
                    ws.data_dir.clone(),
                    inner_out.clone(),
                    credit_spread,
                    max_scen,
                    None,
                    None,
                    &mut cache,
                )
            }
            None => 1,
        },
        "dirsa" => crate::dirsa::run_dirsa_projection_with_cache(
            ws.config_path.clone(),
            ws.data_dir.clone(),
            inner_out.clone(),
            None,
            None,
            &mut cache,
        ),
        _ => 1,
    };

    let inner_res = if inner_code == 0 {
        read_inner_replay_observation(&inner_out)
    } else {
        Err(format!("inner execution exited with code {inner_code}"))
    };
    let _ = fs::remove_dir_all(&inner_out);

    let inner_obs = match inner_res {
        Ok(s) => s,
        Err(e) => {
            eprintln!("replay-run: isolated execution failed: {e}");
            return ExitCode::from(2);
        }
    };

    let actual_expected = ws.bundle.execution_settings.observed_device_label();
    let actual_observed = inner_obs.execution_settings.observed_device_label();
    let mut simulation_overrides = Vec::new();
    let exp_dev = match expected_device_override.as_deref() {
        Some(ov) => {
            simulation_overrides.push(format!(
                "expected_device_override: recorded='{actual_expected}' -> simulated='{ov}'"
            ));
            ov.to_string()
        }
        None => actual_expected,
    };
    let obs_dev = match observed_device_override.as_deref() {
        Some(ov) => {
            simulation_overrides.push(format!(
                "observed_device_override: actual='{actual_observed}' -> simulated='{ov}'"
            ));
            ov.to_string()
        }
        None => actual_observed,
    };
    let disclosure = allow_device_change.then(|| DeviceChangeDisclosure {
        expected_device: exp_dev.clone(),
        observed_device: obs_dev.clone(),
        approved_by: approved_by.unwrap_or_default(),
        reason: device_reason.unwrap_or_default(),
        equivalence_metric_id,
    });

    let rep = evaluate_replay_comparison_with_observation(
        &ws.bundle,
        ReplayCheckMode::IsolatedRunReplay,
        ReplayComparisonObservation {
            observed_outputs: &inner_obs.output_summary,
            observed_execution_settings: Some(&inner_obs.execution_settings),
            expected_device: &exp_dev,
            observed_device: &obs_dev,
            device_disclosure: disclosure,
            simulation_overrides,
            integrity_anomalies: Vec::new(),
        },
    );
    finish_replay_command(
        "replay-run",
        &eff_id,
        &run_id,
        &dest_out,
        Some(&ws.bundle),
        &rep,
        false,
    )
}

fn sanitize_trace_id(raw: &str) -> String {
    raw.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' {
                b as char
            } else {
                '_'
            }
        })
        .collect()
}

pub(crate) fn run_replay_trace(
    run_id: String,
    policy_id: String,
    output_dir: PathBuf,
    trace_out: Option<PathBuf>,
    replay_run_id: Option<String>,
) -> ExitCode {
    let eff_id = replay_run_id.unwrap_or_else(|| format!("trace-{}", uuid::Uuid::new_v4()));
    let ws = match materialize_replay_workspace(&output_dir, &run_id, None) {
        Ok(w) => w,
        Err(err_report) => {
            return finish_replay_command(
                "replay-trace",
                &eff_id,
                &run_id,
                &output_dir,
                None,
                &err_report,
                false,
            );
        }
    };
    if ws.bundle.execution_settings.run_mode != "projection" {
        eprintln!(
            "replay-trace: run '{}' used run_mode '{}'; only single-scenario 'projection' runs support post-hoc trace replay",
            run_id, ws.bundle.execution_settings.run_mode
        );
        return ExitCode::from(1);
    }
    let run_config = match load_and_validate_run_config(&ws.config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("replay-trace: invalid materialized RunConfig: {e:#}");
            return ExitCode::from(1);
        }
    };

    let writer = Arc::new(ProgressWriter::new());
    let total_start = Instant::now();
    let mut cache = EngineCache::new_isolated_replay();
    let mut captured_records: Vec<CalculationRecord> = Vec::new();
    let mut observed_summary: Option<OutputSummaryDigest> = None;
    let mut observed_exec: Option<ExecutionSettingsRecord> = None;
    let mut trace_err: Option<String> = None;

    let code = with_prepared_alm_run(
        PrepareAlmRunRequest {
            run_id: eff_id.clone(),
            run_config: &run_config,
            data_dir: &ws.data_dir,
            job_id: None,
            total_start,
            writer: &writer,
            load_audit_set: false,
            month0_curve: None,
            emit_orchestrator_phase: false,
            is_multi_scenario: false,
        },
        &mut cache,
        |prepared| {
            let pid_num: Option<u64> = policy_id.parse().ok();
            let exists = prepared
                .contracts
                .iter()
                .any(|c| Some(c.policy_id) == pid_num || c.policy_id.to_string() == policy_id);
            if !exists {
                trace_err = Some(format!(
                    "policy_id '{policy_id}' not found in pinned contract snapshot"
                ));
                return 1;
            }

            let trace_gpu_dispatch = prepared.manifest_ctx.gpu_dispatch.clone();
            let trace_numerical_policy = prepared.manifest_ctx.numerical_policy.clone();
            let mut orchestrator = prepared.orchestrator;
            orchestrator.set_audit_policies(HashSet::from([policy_id.clone()]));
            let collector = TraceCollector::new(HashSet::from([policy_id.clone()]));
            orchestrator.set_trace_collector(collector.clone());

            for s in prepared
                .manifest_ctx
                .solved_premiums
                .iter()
                .filter(|s| s.policy_id == policy_id)
            {
                let mut rec = CalculationRecord::leaf(
                    s.policy_id.clone(),
                    1,
                    "solved_endowment_premium",
                    s.solved_premium,
                    CyclePhase::Assumption,
                    ProjectionBasis::Current,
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

            let mut econ =
                build_economic_scenario(run_config.projection_months, prepared.use_bonds);
            if let Err(err) =
                validate_economic_scenario_equity_returns(&run_config, "replay-trace", &econ)
            {
                trace_err = Some(err);
                return 1;
            }
            apply_stochastic_factor_state(&mut econ, prepared.inner_stochastic);
            let config = insurance_core::alm::AlmRunConfig {
                projection_months: run_config.projection_months,
                seed_credited_rate: prepared.fallback_seed,
                economic_scenario: econ,
                projection_start_date: run_config.projection_date,
            };
            let diags = DiagnosticCollector::new();
            let result = orchestrator.run_with_diagnostics_consuming(
                prepared.blocks,
                &config,
                &prepared.asset_models,
                &prepared.strategies,
                &prepared.assumptions_by_product,
                prepared.inner_loop_configs.as_ref(),
                None,
                &diags,
            );
            let gpu_routing = match crate::pipeline::assemble_gpu_routing([
                crate::pipeline::GpuRoutingInput::from_outcome(
                    result.gpu_routing.as_ref(),
                    result.gpu_routing_unavailable,
                ),
            ]) {
                Ok(r) => r,
                Err(msg) => {
                    trace_err = Some(msg);
                    return 1;
                }
            };
            let mut runtime_degs = BTreeMap::new();
            for d in &result.diagnostics {
                if d.severity >= insurance_core::diagnostics::Severity::Warning
                    || d.category
                        == insurance_core::diagnostics::DiagnosticCategory::LapseTableTailCarryForward
                {
                    *runtime_degs
                        .entry(d.category.as_str().to_string())
                        .or_insert(0) += 1;
                }
            }
            insurance_core::diagnostics::apply_monthly_counts_to_degradations(
                &mut runtime_degs,
                &result.monthly_diagnostic_counts,
            );
            observed_exec = Some(build_execution_settings(
                "replay_trace",
                &run_config,
                trace_gpu_dispatch.as_ref(),
                gpu_routing.as_ref(),
                result.executed_krd_method,
                None,
                &runtime_degs,
                &trace_numerical_policy,
                None,
            ));
            observed_summary = Some(output_summary_from_projection(
                prepared.contracts.len(),
                prepared.contracts.len(),
                0,
                0,
                result.block_results.len(),
                &result.block_results,
            ));
            let mut records: Vec<_> = collector
                .drain_all_flat()
                .into_iter()
                .filter(|r| r.policy_id == policy_id)
                .collect();
            records.sort_by(|a, b| {
                (
                    a.month,
                    format!("{:?}", a.basis),
                    a.phase.as_str(),
                    a.field.as_str(),
                )
                    .cmp(&(
                        b.month,
                        format!("{:?}", b.basis),
                        b.phase.as_str(),
                        b.field.as_str(),
                    ))
            });
            captured_records = records;
            0
        },
    );

    if let Some(err) = trace_err {
        eprintln!("replay-trace: {err}");
        return ExitCode::from(1);
    }
    if code != 0 {
        return ExitCode::from(code);
    }
    let Some(observed_outputs) = observed_summary else {
        eprintln!("replay-trace: missing observed summary");
        return ExitCode::from(2);
    };
    if captured_records.is_empty() {
        eprintln!("replay-trace: no CalculationRecord rows captured for policy_id '{policy_id}'");
        return ExitCode::from(1);
    }

    let out_trace_path = trace_out.unwrap_or_else(|| {
        output_dir
            .join("runs")
            .join(format!("{run_id}_trace"))
            .join(format!("policy_{}.jsonl", sanitize_trace_id(&policy_id)))
    });
    if let Some(parent) = out_trace_path.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        eprintln!("replay-trace: mkdir '{}': {e}", parent.display());
        return ExitCode::from(2);
    }
    let file = match File::create(&out_trace_path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("replay-trace: create '{}': {e}", out_trace_path.display());
            return ExitCode::from(2);
        }
    };
    let mut bw = BufWriter::new(file);
    let mut trace_bytes = Vec::new();
    for rec in &captured_records {
        let line = match serde_json::to_string(rec) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("replay-trace: serialize record: {e}");
                return ExitCode::from(2);
            }
        };
        trace_bytes.extend_from_slice(line.as_bytes());
        trace_bytes.push(b'\n');
        if let Err(e) = bw
            .write_all(line.as_bytes())
            .and_then(|()| bw.write_all(b"\n"))
        {
            eprintln!("replay-trace: write '{}': {e}", out_trace_path.display());
            return ExitCode::from(2);
        }
    }
    if let Err(e) = bw.flush() {
        eprintln!("replay-trace: flush '{}': {e}", out_trace_path.display());
        return ExitCode::from(2);
    }
    let trace_sha256 = sha256_hex(&trace_bytes);

    let exp_dev = ws.bundle.execution_settings.observed_device_label();
    let obs_dev = observed_exec.as_ref().map_or_else(
        || "cpu_f64".into(),
        ExecutionSettingsRecord::observed_device_label,
    );
    let rep = evaluate_replay_comparison_with_observation(
        &ws.bundle,
        ReplayCheckMode::SinglePolicyTraceReplay,
        ReplayComparisonObservation {
            observed_outputs: &observed_outputs,
            observed_execution_settings: observed_exec.as_ref(),
            expected_device: &exp_dev,
            observed_device: &obs_dev,
            device_disclosure: None,
            simulation_overrides: Vec::new(),
            integrity_anomalies: Vec::new(),
        },
    );
    let (rq, ps, control_report) = evaluate_replay_controls(true, Some(&rep), false);
    let ok = rep.outcome.is_verified() && ps.allows_production_release();

    let mut manifest = RunManifest::new_completed(
        eff_id.clone(),
        Utc::now().date_naive(),
        output_dir.to_string_lossy().into_owned(),
    );
    manifest.status = if ok {
        "completed".into()
    } else {
        "failed".into()
    };
    manifest.engine_build = Some(BuildInfo::current());
    manifest.numerical_policy = Some(ws.bundle.numerical_policy.clone());
    manifest.replay_provenance = Some(
        ws.bundle
            .to_provenance(insurance_core::replay_bundle_rel_path(&run_id)),
    );
    manifest.result_quality = Some(rq);
    manifest.publication_status = Some(ps);
    manifest.control_report = Some(control_report);
    manifest.replay_verification = Some(rep.clone());
    if let Err(e) = write_manifest(&manifest, &output_dir) {
        eprintln!("replay-trace: failed writing manifest: {e}");
        return ExitCode::from(2);
    }

    match serde_json::to_string(&serde_json::json!({
        "run_id": eff_id,
        "target_run_id": run_id,
        "manifest_path": output_dir.join("runs").join(format!("{eff_id}.json")),
        "policy_id": policy_id,
        "record_count": captured_records.len(),
        "trace_sha256": trace_sha256,
        "trace_path": out_trace_path,
        "outcome": rep.outcome,
        "result_quality": rq,
        "publication_status": ps,
    })) {
        Ok(line) => println!("{line}"),
        Err(e) => {
            eprintln!("replay-trace: failed serializing summary: {e}");
            return ExitCode::from(2);
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_fails_loudly_when_configured_prerequisite_is_missing() {
        let data_dir = tempfile::tempdir().unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        let policy = NumericalPolicy::default_policy();
        let out_sum = output_summary_from_scenarios(0, 0, 0, 0, &[], None);

        for (cfg, want_id) in [
            (
                RunConfig {
                    projection_date: chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                    holdings_file: Some("missing_holdings.csv".into()),
                    ..Default::default()
                },
                "holdings_file",
            ),
            (
                RunConfig {
                    projection_date: chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                    model_risk: Some(rips::engine::ModelRiskConfig {
                        cte_level: 0.70,
                        order: actuarial_math::optimal_transport::WassersteinOrder::W1,
                        epsilons: vec![],
                        relative_epsilons: vec![],
                        baseline_scenarios_file: Some("missing_baseline.json".into()),
                    }),
                    ..Default::default()
                },
                "model_risk_baseline",
            ),
        ] {
            let err = capture_carrier_replay_bundle(CaptureReplayBundleArgs {
                run_id: "run-missing-prereq",
                run_mode: "scenarios",
                raw_run_config_json: "{}",
                run_config: &cfg,
                data_dir: data_dir.path(),
                output_dir: out_dir.path(),
                scenario_dir: None,
                contracts: &[],
                db_vul_alloc_map: None,
                recorded_inputs: RecordedInputDependencies::default(),
                narrow_static_blobs: Vec::new(),
                numerical_policy: &policy,
                gpu_dispatch: None,
                post_march_evidence: &crate::pipeline::PostMarchEvidence::default(),
                scenario_credit_spread: Some(0.01),
                control_evidence_digest: Some("0".repeat(64)),
                output_summary: out_sum.clone(),
                static_load_metrics: None,
            })
            .expect_err("missing configured file must fail loudly");
            assert!(
                err.contains(want_id),
                "error '{err}' must name prerequisite '{want_id}'"
            );
        }
    }

    #[test]
    fn db_contract_snapshot_reconstructs_all_fields_before_exact_replay() {
        use actuarial_math::scenario::AssetClass;
        use flexible_engine::DeathBenefitOption;

        fn copy_dir_all(src: &Path, dst: &Path) {
            fs::create_dir_all(dst).unwrap();
            for ent in fs::read_dir(src).unwrap() {
                let ent = ent.unwrap();
                let (sp, dp) = (ent.path(), dst.join(ent.file_name()));
                if sp.is_dir() {
                    copy_dir_all(&sp, &dp);
                } else {
                    fs::copy(&sp, &dp).unwrap();
                }
            }
        }

        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fixture = tempfile::tempdir().expect("tempdir");
        let data_dir = fixture.path().join("data");
        fs::create_dir_all(fixture.path().join("config")).unwrap();
        fs::create_dir_all(data_dir.join("products")).unwrap();
        for sub in ["assumptions", "valuation-methods", "tables"] {
            copy_dir_all(&root.join("starter/data").join(sub), &data_dir.join(sub));
        }

        let mut mappings =
            fs::read_to_string(root.join("starter/config/product_mappings.toml")).unwrap();
        let cvf: String = (0..70)
            .map(|y| format!("{:.2}", ((y as f64) * 0.03).min(0.95)))
            .collect::<Vec<_>>()
            .join(", ");
        mappings.push_str(&format!(
            r#"
[products.WL_20PAY_LOAN]
kind = "whole_life"
inforce_types = []
[products.WL_20PAY_LOAN.params]
loan_rate = 0.06
premium_years = 20
cash_value_factors = [{cvf}]
[products.WL_20PAY_LOAN.accounts]
policy_loan = "20112500"
loan_interest = "20412540"
loan_opening = "20412500"
memo_policy_loan_balance = "20612500"
first_year_premium = "20411001"
renewal_premium = "20411002"
cash = "00110100"
PremiumReceived = "00411000"
DeathClaim = "00516020"
SurrenderBenefit = "00516530"
MaturityBenefit = "00516532"
ReserveChange = "00214000"
reserve_expense = "00514050"
suspense = "00110190"
memo_face_amount = "20616025"
memo_surrender_value = "20616534"
memo_lives_in_force = "20619505"
[[products.WL_20PAY_LOAN.valuation_bases]]
name = "best_estimate"
assumption_set = "starter_ul_best_estimate"
[[products.WL_20PAY_LOAN.valuation_bases]]
name = "statutory"
assumption_set = "starter_fixed_statutory"

[products.VA_GLWB]
kind = "variable_annuity"
inforce_types = []
[products.VA_GLWB.params]
me_rate = 0.0100
admin_rate = 0.0030
surrender_charge = [0.085, 0.075, 0.065, 0.055, 0.050, 0.040, 0.020]
free_withdrawal_pct = 0.10
[products.VA_GLWB.params.gmdb]
elected = true
fee_rate = 0.0
[products.VA_GLWB.params.glwb]
elected = true
fee_rate = 0.0125
fee_frequency = "quarterly"
withdrawal_start_age = 70
for_life_min_age = 60
[[products.VA_GLWB.params.glwb.gawa]]
age_from = 35
pct = 0.0400
[[products.VA_GLWB.params.glwb.gawa]]
age_from = 65
pct = 0.0555
[[products.VA_GLWB.params.investment_option]]
class = "Equity"
expense = 0.0095
return = 0.06167781186449828
[[products.VA_GLWB.params.investment_option]]
class = "FixedIncome"
expense = 0.0065
return = 0.02426576794540325
[products.VA_GLWB.params.allocation]
Equity = 0.60
FixedIncome = 0.40
[products.VA_GLWB.accounts]
cash = "00110100"
suspense = "00110190"
policy_liability = "40214010"
PremiumReceived = "40411001"
first_year_premium = "40411001"
renewal_premium = "40411001"
DeathClaim = "40516020"
SurrenderBenefit = "40516530"
death_claims = "40516020"
surrender_benefits = "40516530"
maturity_benefit = "40516532"
withdrawal_amount = "40516530"
withdrawal_surrender_charge = "40417543"
interest_credited = "40517540"
expense_charges = "40417542"
gmdb_fee = "40417544"
glwb_fee = "40417544"
glwb_payment = "40517000"
av_released_at_death = "40514050"
av_released_at_lapse = "40514050"
av_released_at_maturity = "40514050"
memo_account_value = "40614000"
memo_face_amount = "40616020"
memo_surrender_value = "40616530"
memo_lives_in_force = "40619500"
[[products.VA_GLWB.valuation_bases]]
name = "best_estimate"
assumption_set = "starter_ul_best_estimate"
"#
        ));
        fs::write(
            fixture.path().join("config/product_mappings.toml"),
            mappings,
        )
        .unwrap();

        let mut coi_csv = String::from("Issue_Age,Policy_Year,Rate\n");
        let mut mort_csv = String::from("Issue_Age,Duration,Rate\n");
        for age in 20..=85u32 {
            let max_yr = 121u32.saturating_sub(age).max(1);
            for yr in 1..=max_yr {
                let x = (age + yr - 1) as f64;
                let q = (0.0003 + 0.00012 * (0.096 * (x - 20.0)).exp()).min(1.0);
                coi_csv.push_str(&format!(
                    "{age},{yr},{:.6}\n",
                    (1000.0 * 1.15 * q).min(500.0)
                ));
                let mq = if age + yr > 120 {
                    1.0
                } else {
                    (0.0005 + 0.00003 * x * x / 10.0).min(1.0)
                };
                mort_csv.push_str(&format!("{age},{yr},{mq:.6}\n"));
            }
        }
        fs::write(data_dir.join("tables/coi/table.csv"), coi_csv).unwrap();
        fs::write(
            data_dir.join("tables/mortality/synth_mort/table.csv"),
            mort_csv,
        )
        .unwrap();
        let mut lapse_csv = String::from("Issue_Age,Policy_Year,Rate\n");
        for age in 20..=85u32 {
            let max_yr = 121u32.saturating_sub(age).max(1);
            for yr in 1..=max_yr {
                lapse_csv.push_str(&format!("{age},{yr},5.000000\n"));
            }
        }
        fs::write(data_dir.join("tables/lapse/lapse_starter.csv"), lapse_csv).unwrap();

        fs::write(
            data_dir.join("products/iul_accumulation.toml"),
            r#"
cycle_steps = [
    "EnforceTaxLimits",
    "ApplyPremium",
    "DeductExpenseCharges",
    "CreditInterest",
    "CalculateDeathBenefit",
    "CalculateNAAR",
    "DeductCOI",
    "ApplyMortality",
    "ApplyLapse",
    "CalculateSurrenderValue",
    "RecordEndOfPeriod",
]
corridor_factors_table = "corridor_factors"
[product]
product_id = "IUL_Synthetic_Replay"
product_code = "UL_BASIC"
coi_rate_convention = "UnearnedCompound"
guaranteed_interest_rate = 0.0
[constraints]
issue_age = [20, 70]
face_amount = [100_000.0, 20_000_000.0]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 1
[indexed_crediting]
holding_rate = 0.025
buy_in_delay_months = 1
charge_deduction = "pro_rata"
index_map = { SP500 = "equity" }
[[indexed_crediting.strategies]]
name = "sp500_cap"
index = "SP500"
term_months = 12
cap = 0.085
participation = 1.0
floor = 0.0
allocation = 1.0
[[charges]]
name = "policy_fee"
amount = 150.0
frequency = "Annual"
basis = "Flat"
[[rate_table_mappings]]
role = "coi"
table = "coi"
[[valuation_bases]]
name = "best_estimate"
method = "best_estimate_pv_continue_current"
assumption_set = "starter_ul_best_estimate"
"#,
        )
        .unwrap();

        let tmp = tempfile::tempdir().expect("tempdir");
        let out_dir = tmp.path().join("out");

        let mut p1 = crate::contracts::test_contract(1, "iul_accumulation");
        p1.gender = "F".into();
        p1.risk_class = "PF".into();
        p1.issue_age = 42;
        p1.face_amount = 500_000.0;
        p1.annual_premium = 6_000.0;
        p1.premium_mode = Some(12); // monthly on annual-default product (default_premium_mode = 1)
        p1.issue_date = "2023-01-01".into();
        p1.db_option = Some(DeathBenefitOption::IncreasingB);
        p1.minimum_monthly_premium = Some(0.0);

        let mut p2 = crate::contracts::test_contract(2, "WL_20PAY_LOAN");
        p2.issue_age = 45;
        p2.face_amount = 250_000.0;
        p2.annual_premium = 3_600.0;
        p2.issue_date = "2021-01-01".into();
        p2.loan_balance = 5_000.0;
        p2.loan_accrued_interest = 125.5;
        p2.loan_rate = Some(0.055);

        let mut p3 = crate::contracts::test_contract(3, "VA_GLWB");
        p3.gender = "F".into();
        p3.issue_age = 62;
        p3.annual_premium = 0.0;
        p3.issue_date = "2021-01-01".into();
        p3.va_inforce = Some(crate::contracts::VaInforceDetail {
            contract_value: 100_000.0,
            gmdb_base: 105_000.0,
            gmwb_base: 102_000.0,
            gmwb_balance: Some(0.0),
            ..Default::default() // explicit zero vs absent
        });

        let mut p4 = crate::contracts::test_contract(4, "VA_GLWB");
        p4.issue_age = 62;
        p4.annual_premium = 0.0;
        p4.issue_date = "2021-01-01".into();
        p4.va_inforce = Some(crate::contracts::VaInforceDetail {
            contract_value: 95_000.0,
            gmdb_base: 100_000.0,
            gmwb_base: 100_000.0,
            gmwb_balance: None,
            gmwb_withdrawal_rate: Some(0.05),
            rollup_rate: Some(0.04),
            cumulative_withdrawals: 2_500.0,
            ..Default::default()
        });
        let original_contracts = vec![p1, p2, p3, p4];
        let mut original_vul = crate::alm_setup::VulAllocMap::new();
        for (pid, tv) in [(3, 100_000.0), (4, 95_000.0)] {
            original_vul.insert(
                pid,
                (
                    tv,
                    std::collections::HashMap::from([
                        (AssetClass::Equity, 0.6),
                        (AssetClass::FixedIncome, 0.4),
                    ]),
                ),
            );
        }

        let products = ["iul_accumulation", "WL_20PAY_LOAN", "VA_GLWB"];
        let run_snap = |name: &str,
                        cs: &[Contract]|
         -> (
            PathBuf,
            String,
            actuarial_math::common::replay::ReplayBundleManifest,
        ) {
            let sp = tmp.path().join(format!("{name}.v1.json"));
            fs::write(
                &sp,
                crate::contracts::serialize_contract_snapshot_v1(cs, Some(&original_vul)).unwrap(),
            )
            .unwrap();
            let cp = tmp.path().join(format!("{name}_cfg.json"));
            fs::write(
                &cp,
                serde_json::json!({
                    "projection_date": "2026-01-01", "contract_source": "snapshot",
                    "contract_file": sp.to_str().unwrap(), "projection_months": 12,
                    "products": products
                })
                .to_string(),
            )
            .unwrap();
            let od = tmp.path().join(format!("{name}_out"));
            let mut cache = EngineCache::new_single_shot();
            assert_eq!(
                crate::projection::run_projection_with_cache(
                    cp,
                    data_dir.clone(),
                    od.clone(),
                    true,
                    true,
                    None,
                    None,
                    &mut cache,
                ),
                0,
                "{name} snapshot projection failed"
            );
            let rid = fs::read_dir(od.join("runs"))
                .unwrap()
                .filter_map(Result::ok)
                .find_map(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .strip_suffix(".replay")
                        .map(str::to_string)
                })
                .expect("replay bundle");
            let b = load_replay_bundle(&od, &rid).unwrap();
            (od, rid, b)
        };
        let (ref_out, _ref_run_id, ref_bundle) = run_snap("ref", &original_contracts);

        // Capture a fresh DB-sourced bundle sharing the static artifacts and reference output.
        let mut recorded = RecordedInputDependencies::default();
        let blobs_dir = insurance_core::replay_blobs_dir(&ref_out);
        for art in &ref_bundle.artifacts {
            if art.role == ArtifactRole::ContractSnapshot
                || art.role == ArtifactRole::RawRunConfig
                || art.role == ArtifactRole::OutputArtifact
            {
                continue;
            }
            let bytes = fs::read(blobs_dir.join(&art.blob_sha256)).unwrap();
            recorded.record_logical_bytes(
                art.artifact_id.clone(),
                art.role,
                art.logical_path.clone(),
                &[],
                bytes,
                art.access_note.clone(),
            );
        }
        let db_raw = serde_json::json!({
            "projection_date": "2026-01-01", "contract_source": "database",
            "contract_snapshot": "2026-Q1", "projection_months": 12, "products": products
        })
        .to_string();
        let db_cfg: RunConfig = serde_json::from_str(&db_raw).unwrap();
        capture_carrier_replay_bundle(CaptureReplayBundleArgs {
            run_id: "db-run-850",
            run_mode: "projection",
            raw_run_config_json: &db_raw,
            run_config: &db_cfg,
            data_dir: &data_dir,
            output_dir: &out_dir,
            scenario_dir: None,
            contracts: &original_contracts,
            db_vul_alloc_map: Some(&original_vul),
            recorded_inputs: recorded,
            narrow_static_blobs: Vec::new(),
            numerical_policy: &ref_bundle.numerical_policy,
            gpu_dispatch: None,
            post_march_evidence: &crate::pipeline::PostMarchEvidence {
                outer_scenario_count: 1,
                runtime_degradations: ref_bundle.execution_settings.fallback_counts.clone(),
                ..Default::default()
            },
            scenario_credit_spread: None,
            control_evidence_digest: Some(
                ref_bundle
                    .execution_settings
                    .control_evidence_digest
                    .clone(),
            ),
            output_summary: ref_bundle.output_summary.clone(),
            static_load_metrics: None,
        })
        .expect("capture db replay bundle");

        // Materialize isolated workspace and assert contract fields BEFORE projection comparison.
        let ws = materialize_replay_workspace(&out_dir, "db-run-850", None).unwrap();
        let rebound: serde_json::Value =
            serde_json::from_slice(&fs::read(&ws.config_path).unwrap()).unwrap();
        assert_eq!(rebound["contract_source"], "snapshot");
        assert_eq!(rebound["contract_file"], "snapshots/contracts.v1.json");
        assert!(rebound.get("contract_snapshot").is_none());
        let mat_snap = ws.data_dir.join("snapshots/contracts.v1.json");
        let mat_bytes = fs::read(&mat_snap).unwrap();
        let (reconstructed, reconstructed_vul) =
            crate::contracts::load_contract_snapshot_from_bytes(&mat_snap, &mat_bytes).unwrap();
        assert_eq!(reconstructed, original_contracts);
        assert_eq!(reconstructed_vul.as_ref(), Some(&original_vul));
        let (id, out) = ("db-run-850".into(), out_dir.clone());
        let rep = Some("db-replay-850".into());
        let rc = run_replay_run(id, out, None, rep, false, None, None, None, None, None);
        assert_eq!(rc, ExitCode::SUCCESS);
        let mbytes = fs::read(out_dir.join("runs/db-replay-850.json")).unwrap();
        let rep_manifest: serde_json::Value = serde_json::from_slice(&mbytes).unwrap();
        assert_eq!(
            rep_manifest["replay_verification"]["outcome"],
            "exact_reproduction"
        );
        let mut stripped = original_contracts;
        stripped[0].premium_mode = None;
        let (_, _, ctrl_bundle) = run_snap("ctrl", &stripped);
        assert_ne!(
            ctrl_bundle.output_summary.aggregate_checksum,
            ref_bundle.output_summary.aggregate_checksum,
            "stripping monthly premium_mode on annual-default product must change outputs"
        );
    }

    #[test]
    fn capture_unavailable_digest_and_gpu_fallback_and_inner_observation_contradiction() {
        use actuarial_math::common::manifest::{GpuRoutingBucket, GpuRoutingReport};

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let out_dir = tmp.path().join("out");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(out_dir.join("runs")).unwrap();
        let csv = data_dir.join("c.csv");
        fs::write(&csv, "policy_id,product_id,issue_age,gender,risk_class,face_amount\n1,ul_standard,35,M,NS,100000\n").unwrap();
        let raw = serde_json::json!({
            "projection_date": "2026-01-01", "contract_source": "csv",
            "contract_file": "c.csv", "projection_months": 1, "use_gpu": true
        })
        .to_string();
        let cfg: RunConfig = serde_json::from_str(&raw).unwrap();
        let policy = NumericalPolicy::default_policy();
        let gd = GpuDispatchProvenance {
            requested: true,
            attached: true,
            backend: Some("Vulkan".into()),
            device: Some("RTX 4090".into()),
            full_mechanics_horizon_months: None,
            enabled_backends: None,
            wgpu_backend_override: None,
        };
        let mut rt = GpuRoutingReport::default();
        for _ in 0..2 {
            rt.record(
                "statutory",
                "ul_standard",
                GpuRoutingBucket::Refused("dispatch_failed".into()),
            );
        }
        let captured = capture_carrier_replay_bundle(CaptureReplayBundleArgs {
            run_id: "gpu-fb-851",
            run_mode: "projection",
            raw_run_config_json: &raw,
            run_config: &cfg,
            data_dir: &data_dir,
            output_dir: &out_dir,
            scenario_dir: None,
            contracts: &[],
            db_vul_alloc_map: None,
            recorded_inputs: RecordedInputDependencies::default(),
            narrow_static_blobs: Vec::new(),
            numerical_policy: &policy,
            gpu_dispatch: Some(&gd),
            post_march_evidence: &crate::pipeline::PostMarchEvidence {
                outer_scenario_count: 1,
                gpu_routing: Some(rt.clone()),
                krd_method: Some(KeyRateMethod::AdSinglePass),
                ..Default::default()
            },
            scenario_credit_spread: None,
            control_evidence_digest: None,
            output_summary: output_summary_from_projection(
                0,
                0,
                0,
                0,
                0,
                &std::collections::HashMap::new(),
            ),
            static_load_metrics: None,
        })
        .unwrap();
        let prov = captured.provenance;
        let es = &prov.execution_settings;
        assert_eq!(
            es.control_evidence_digest,
            CONTROL_EVIDENCE_DIGEST_UNAVAILABLE
        );
        assert_ne!(es.control_evidence_digest, policy.policy_hash);
        assert_eq!(prov.nested_dependencies.reserve_model_tier, "full_engine");
        assert_eq!(
            es.fallback_counts
                .get("gpu_routing:refused:dispatch_failed"),
            Some(&2)
        );
        assert_eq!(es.observed_device_label(), "cpu_f64");
        assert_eq!(es.krd_method.as_deref(), Some("AdSinglePass"));
        assert_eq!(prov.nested_dependencies.outer_scenario_count, 1);

        // `read_inner_replay_observation` extracts provenance and rejects contradiction.
        let mut man = RunManifest::new_completed(
            "inner-851".into(),
            chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            out_dir.to_string_lossy().into_owned(),
        );
        man.gpu_dispatch = Some(gd);
        man.gpu_routing = Some(rt);
        man.replay_provenance = Some(prov);
        write_manifest(&man, &out_dir).unwrap();
        let obs = read_inner_replay_observation(&out_dir).expect("valid inner observation");
        assert_eq!(
            obs.execution_settings.gpu_device.as_deref(),
            Some("RTX 4090")
        );
        assert_eq!(obs.execution_settings.observed_device_label(), "cpu_f64");
        man.gpu_dispatch.as_mut().unwrap().device = Some("Other GPU".into());
        write_manifest(&man, &out_dir).unwrap();
        assert!(read_inner_replay_observation(&out_dir).is_err());
    }
}
