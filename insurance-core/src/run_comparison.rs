//! Disk artifact loader, multi-level observation builder, `#646`-backed
//! isolated single-factor rerun workspace builder, and comparison JSON
//! persistence (`spec/run-comparison/`, `#648` CMP-01..03).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use actuarial_math::common::{
    AlignmentDeclaration, ArtifactRole, ChangeDriverCategory, ComparisonScopeLevel,
    ComparisonScopeMetadata, NumericalPolicy, ObservedMetricSeries, PinnedArtifactRecord,
    ReplayBundleManifest, RunComparisonInput, RunComparisonReport, RunManifest,
    ScopedObservationKey, evaluate_run_comparison, sha256_hex,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::alm::types::MonthlyBlockResult;
use crate::replay_store::{
    MaterializedReplayWorkspace, load_replay_bundle, materialize_replay_workspace,
    replay_blobs_dir, replay_bundle_path, validate_relative_path, validate_run_id,
    validate_sha256_hex, verify_replay_bundle_on_disk, write_bytes_atomic,
};

/// Path to a persisted run manifest (`<output_dir>/runs/<run_id>.json`).
pub fn run_manifest_path(output_dir: &Path, run_id: &str) -> PathBuf {
    output_dir.join("runs").join(format!("{run_id}.json"))
}

/// Path to persisted monthly block results (`<output_dir>/runs/<run_id>_monthly.json`).
pub fn monthly_results_path(output_dir: &Path, run_id: &str) -> PathBuf {
    output_dir
        .join("runs")
        .join(format!("{run_id}_monthly.json"))
}

/// Path to optional per-policy metric snapshots (`<output_dir>/runs/<run_id>_policies.json`).
pub fn policy_snapshots_path(output_dir: &Path, run_id: &str) -> PathBuf {
    output_dir
        .join("runs")
        .join(format!("{run_id}_policies.json"))
}

/// Relative path to an exported run comparison JSON artifact (`REQ-302`).
pub fn comparison_artifact_rel_path(compare_id: &str) -> String {
    format!("runs/{compare_id}_comparison.json")
}

/// Full path to an exported run comparison JSON artifact (`<output_dir>/runs/<compare_id>_comparison.json`).
pub fn comparison_artifact_path(output_dir: &Path, compare_id: &str) -> PathBuf {
    output_dir
        .join("runs")
        .join(format!("{compare_id}_comparison.json"))
}

/// Optional per-policy observation row persisted in `<run_id>_policies.json` or supplied directly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyMetricSnapshot {
    pub policy_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<String>,
    pub metric_id: String,
    pub value: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub monthly_values: Vec<(u32, f64)>,
}

/// Loaded manifest plus optional monthly, replay-bundle, and policy-level artifacts for one run.
#[derive(Debug, Clone)]
pub struct LoadedRunArtifacts {
    pub run_id: String,
    pub manifest: RunManifest,
    pub monthly_blocks: Option<BTreeMap<String, Vec<MonthlyBlockResult>>>,
    pub replay_bundle: Option<ReplayBundleManifest>,
    pub policy_snapshots: Vec<PolicyMetricSnapshot>,
}

pub(crate) fn read_json_file<T: serde::de::DeserializeOwned>(
    path: &Path,
    label: &str,
) -> Result<T, String> {
    let bytes =
        fs::read(path).map_err(|e| format!("failed to read {label} '{}': {e}", path.display()))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| format!("failed to parse {label} JSON '{}': {e}", path.display()))
}

/// Load a run's `RunManifest` and optional `_monthly.json`, `#646` `bundle.json`, and
/// `_policies.json` from `<output_dir>/runs/`. Fails loudly on path traversal, missing
/// manifest, mismatched internal `run_id`, or corrupt JSON.
pub fn load_run_comparison_artifacts(
    output_dir: &Path,
    run_id: &str,
) -> Result<LoadedRunArtifacts, String> {
    validate_run_id(run_id)?;

    let manifest_path = run_manifest_path(output_dir, run_id);
    if !manifest_path.exists() {
        return Err(format!(
            "missing run manifest for '{run_id}' at '{}'",
            manifest_path.display()
        ));
    }
    let manifest: RunManifest = read_json_file(&manifest_path, "run manifest")?;
    if manifest.run_id != run_id {
        return Err(format!(
            "run_id mismatch in '{}': expected '{run_id}', found '{}'",
            manifest_path.display(),
            manifest.run_id
        ));
    }

    let monthly_path = monthly_results_path(output_dir, run_id);
    let monthly_blocks = if monthly_path.exists() {
        Some(read_json_file(&monthly_path, "monthly results")?)
    } else {
        None
    };

    let bundle_path = replay_bundle_path(output_dir, run_id);
    let replay_bundle = if bundle_path.exists() {
        Some(load_replay_bundle(output_dir, run_id).map_err(|anomaly| {
            format!(
                "failed to load replay bundle '{run_id}': {}",
                anomaly.detail
            )
        })?)
    } else {
        None
    };

    let policies_path = policy_snapshots_path(output_dir, run_id);
    let policy_snapshots = if policies_path.exists() {
        read_json_file(&policies_path, "policy metric snapshots")?
    } else {
        Vec::new()
    };

    Ok(LoadedRunArtifacts {
        run_id: run_id.to_string(),
        manifest,
        monthly_blocks,
        replay_bundle,
        policy_snapshots,
    })
}

fn reserve_metric_id(basis: &str) -> &'static str {
    match basis {
        "gaap" => "gaap_reserve",
        "tax" => "tax_reserve",
        _ => "statutory_reserve",
    }
}

fn parse_reserve_basis(metric_name: &str) -> Option<String> {
    metric_name
        .strip_prefix("ending_reserve:")
        .or_else(|| metric_name.strip_prefix("final_reserve:"))
        .map(str::to_string)
}

fn sorted_monthly_pairs(map: &BTreeMap<u32, f64>) -> Vec<(u32, f64)> {
    map.iter().map(|(&m, &v)| (m, v)).collect()
}

/// Project loaded run artifacts into sorted multi-level [`ObservedMetricSeries`] across
/// `Portfolio`, `Block`, `Basis`, `Scenario`, and `Policy`, preserving sparse monthly reserves
/// without fabricating zeros and avoiding key collisions across metrics.
pub fn build_hierarchical_observations(
    artifacts: &LoadedRunArtifacts,
    extra_policy_snapshots: &[PolicyMetricSnapshot],
) -> Vec<ObservedMetricSeries> {
    let mut series: BTreeMap<ScopedObservationKey, ObservedMetricSeries> = BTreeMap::new();

    if let Some(blocks) = &artifacts.monthly_blocks {
        let mut portfolio_av: BTreeMap<u32, f64> = BTreeMap::new();
        let mut portfolio_cf: BTreeMap<u32, f64> = BTreeMap::new();
        let mut portfolio_inforce: BTreeMap<u32, f64> = BTreeMap::new();
        let mut portfolio_reserves: BTreeMap<String, BTreeMap<u32, f64>> = BTreeMap::new();

        for (block_id, raw_rows) in blocks {
            if raw_rows.is_empty() {
                continue;
            }
            let mut rows = raw_rows.clone();
            rows.sort_by_key(|r| r.month);

            let last = match rows.last() {
                Some(r) => r,
                None => continue,
            };

            let mut av_months = Vec::with_capacity(rows.len());
            let mut cf_months = Vec::with_capacity(rows.len());
            let mut inf_months = Vec::with_capacity(rows.len());
            let mut basis_names: BTreeSet<&str> = BTreeSet::new();
            let mut cf_sum = 0.0_f64;

            for r in &rows {
                av_months.push((r.month, r.total_account_value));
                cf_months.push((r.month, r.cash_flows.net_cash_flow));
                inf_months.push((r.month, r.total_eom_inforce));
                cf_sum += r.cash_flows.net_cash_flow;

                *portfolio_av.entry(r.month).or_insert(0.0) += r.total_account_value;
                *portfolio_cf.entry(r.month).or_insert(0.0) += r.cash_flows.net_cash_flow;
                *portfolio_inforce.entry(r.month).or_insert(0.0) += r.total_eom_inforce;

                for k in r.total_reserves.keys() {
                    basis_names.insert(k.as_str());
                }
            }

            for (metric_id, value, monthly_values) in [
                ("account_value", last.total_account_value, av_months),
                ("cash_flow", cf_sum, cf_months),
                ("inforce_exposure", last.total_eom_inforce, inf_months),
            ] {
                let key = ScopedObservationKey {
                    level: ComparisonScopeLevel::Block,
                    scope_id: block_id.clone(),
                    metric_id: metric_id.to_string(),
                    basis: None,
                    scenario_index: None,
                };
                series.insert(
                    key.clone(),
                    ObservedMetricSeries {
                        key,
                        value,
                        monthly_values,
                    },
                );
            }

            for basis in basis_names {
                let mut res_months = Vec::new();
                for r in &rows {
                    if let Some(&val) = r.total_reserves.get(basis) {
                        res_months.push((r.month, val));
                        *portfolio_reserves
                            .entry(basis.to_string())
                            .or_default()
                            .entry(r.month)
                            .or_insert(0.0) += val;
                    }
                }
                if let Some(&(_, end_val)) = res_months.last() {
                    let key = ScopedObservationKey {
                        level: ComparisonScopeLevel::Basis,
                        scope_id: block_id.clone(),
                        metric_id: reserve_metric_id(basis).to_string(),
                        basis: Some(basis.to_string()),
                        scenario_index: None,
                    };
                    series.insert(
                        key.clone(),
                        ObservedMetricSeries {
                            key,
                            value: end_val,
                            monthly_values: res_months,
                        },
                    );
                }
            }
        }

        if let Some((_, &end_av)) = portfolio_av.iter().next_back() {
            let key = ScopedObservationKey {
                level: ComparisonScopeLevel::Portfolio,
                scope_id: "portfolio".to_string(),
                metric_id: "account_value".to_string(),
                basis: None,
                scenario_index: None,
            };
            series.insert(
                key.clone(),
                ObservedMetricSeries {
                    key,
                    value: end_av,
                    monthly_values: sorted_monthly_pairs(&portfolio_av),
                },
            );
        }
        if !portfolio_cf.is_empty() {
            let cf_sum: f64 = portfolio_cf.values().sum();
            let key = ScopedObservationKey {
                level: ComparisonScopeLevel::Portfolio,
                scope_id: "portfolio".to_string(),
                metric_id: "cash_flow".to_string(),
                basis: None,
                scenario_index: None,
            };
            series.insert(
                key.clone(),
                ObservedMetricSeries {
                    key,
                    value: cf_sum,
                    monthly_values: sorted_monthly_pairs(&portfolio_cf),
                },
            );
        }
        if let Some((_, &end_inf)) = portfolio_inforce.iter().next_back() {
            let key = ScopedObservationKey {
                level: ComparisonScopeLevel::Portfolio,
                scope_id: "portfolio".to_string(),
                metric_id: "inforce_exposure".to_string(),
                basis: None,
                scenario_index: None,
            };
            series.insert(
                key.clone(),
                ObservedMetricSeries {
                    key,
                    value: end_inf,
                    monthly_values: sorted_monthly_pairs(&portfolio_inforce),
                },
            );
        }
        for (basis, m_map) in portfolio_reserves {
            if let Some((_, &end_val)) = m_map.iter().next_back() {
                let key = ScopedObservationKey {
                    level: ComparisonScopeLevel::Portfolio,
                    scope_id: "portfolio".to_string(),
                    metric_id: reserve_metric_id(&basis).to_string(),
                    basis: Some(basis),
                    scenario_index: None,
                };
                series.insert(
                    key.clone(),
                    ObservedMetricSeries {
                        key,
                        value: end_val,
                        monthly_values: sorted_monthly_pairs(&m_map),
                    },
                );
            }
        }
    }

    if let Some(bundle) = &artifacts.replay_bundle {
        for snap in &bundle.output_summary.metrics {
            let basis = parse_reserve_basis(&snap.metric_name);
            let scen_idx = snap
                .scope_id
                .strip_prefix("SCEN_")
                .and_then(|s| s.parse::<u32>().ok());
            let level = if scen_idx.is_some() {
                ComparisonScopeLevel::Scenario
            } else if basis.is_some() {
                ComparisonScopeLevel::Basis
            } else {
                ComparisonScopeLevel::Block
            };
            let scope_id = if snap.metric_name == "ending_asset_market_value" {
                format!("{}::asset_mv", snap.scope_id)
            } else {
                snap.scope_id.clone()
            };
            let key = ScopedObservationKey {
                level,
                scope_id,
                metric_id: snap.metric_id.clone(),
                basis,
                scenario_index: scen_idx,
            };
            series
                .entry(key.clone())
                .or_insert_with(|| ObservedMetricSeries {
                    key,
                    value: snap.value,
                    monthly_values: Vec::new(),
                });
        }
    }

    for snap in artifacts
        .policy_snapshots
        .iter()
        .chain(extra_policy_snapshots.iter())
    {
        let mut monthly_values = snap.monthly_values.clone();
        monthly_values.sort_by_key(|(m, _)| *m);
        let key = ScopedObservationKey {
            level: ComparisonScopeLevel::Policy,
            scope_id: snap.policy_id.clone(),
            metric_id: snap.metric_id.clone(),
            basis: snap.basis.clone(),
            scenario_index: None,
        };
        series.insert(
            key.clone(),
            ObservedMetricSeries {
                key,
                value: snap.value,
                monthly_values,
            },
        );
    }

    series.into_values().collect()
}

/// Request parameters for comparing two persisted runs under `<output_dir>/runs/`.
pub struct DiskComparisonRequest<'a> {
    pub output_dir: &'a Path,
    pub compare_id: String,
    pub baseline_run_id: &'a str,
    pub candidate_run_id: &'a str,
    pub baseline_scope: ComparisonScopeMetadata,
    pub candidate_scope: ComparisonScopeMetadata,
    pub alignments: &'a [AlignmentDeclaration],
    pub policy: &'a NumericalPolicy,
    pub claimed_single_driver: Option<ChangeDriverCategory>,
    pub isolated_rerun_id: Option<String>,
}

/// Load baseline and candidate artifacts from disk and evaluate `CMP-01..03`.
pub fn compare_runs_on_disk(req: DiskComparisonRequest<'_>) -> Result<RunComparisonReport, String> {
    validate_run_id(&req.compare_id)?;
    let baseline = load_run_comparison_artifacts(req.output_dir, req.baseline_run_id)?;
    let candidate = load_run_comparison_artifacts(req.output_dir, req.candidate_run_id)?;

    let baseline_series = build_hierarchical_observations(&baseline, &[]);
    let candidate_series = build_hierarchical_observations(&candidate, &[]);

    Ok(evaluate_run_comparison(RunComparisonInput {
        compare_id: req.compare_id,
        baseline: &baseline.manifest,
        candidate: &candidate.manifest,
        baseline_scope: req.baseline_scope,
        candidate_scope: req.candidate_scope,
        alignments: req.alignments,
        policy: req.policy,
        baseline_series: &baseline_series,
        candidate_series: &candidate_series,
        claimed_single_driver: req.claimed_single_driver,
        isolated_rerun_id: req.isolated_rerun_id,
    }))
}

/// Materialized replay workspace of the baseline run with exactly one driver swapped from candidate.
#[derive(Debug)]
pub struct IsolatedDriverRerunWorkspace {
    pub workspace: MaterializedReplayWorkspace,
    pub baseline_run_id: String,
    pub candidate_run_id: String,
    pub isolated_driver: ChangeDriverCategory,
    pub applied_overrides: Vec<String>,
}

fn swap_json_field(
    base_obj: &mut Map<String, Value>,
    cand_obj: &Map<String, Value>,
    field: &str,
    applied: &mut Vec<String>,
) {
    let b = base_obj.get(field);
    let c = cand_obj.get(field);
    if b != c {
        match c {
            Some(val) => {
                base_obj.insert(field.to_string(), val.clone());
            }
            None => {
                base_obj.remove(field);
            }
        }
        applied.push(format!("config.{field}"));
    }
}

fn copy_candidate_blobs<F>(
    output_dir: &Path,
    workspace: &MaterializedReplayWorkspace,
    baseline_bundle: &ReplayBundleManifest,
    candidate_bundle: &ReplayBundleManifest,
    predicate: F,
    applied: &mut Vec<String>,
) -> Result<Vec<PinnedArtifactRecord>, String>
where
    F: Fn(&PinnedArtifactRecord) -> bool,
{
    let baseline_shas: BTreeMap<(ArtifactRole, &str), &str> = baseline_bundle
        .artifacts
        .iter()
        .map(|a| ((a.role, a.logical_path.as_str()), a.blob_sha256.as_str()))
        .collect();
    let blobs_dir = replay_blobs_dir(output_dir);
    let mut copied = Vec::new();

    for art in &candidate_bundle.artifacts {
        if !predicate(art) {
            continue;
        }
        if baseline_shas
            .get(&(art.role, art.logical_path.as_str()))
            .is_some_and(|&sha| sha == art.blob_sha256)
        {
            continue;
        }

        validate_sha256_hex(&art.blob_sha256)?;
        let rel = validate_relative_path(&art.logical_path)?;
        let blob_path = blobs_dir.join(&art.blob_sha256);
        let bytes = fs::read(&blob_path).map_err(|e| {
            format!(
                "failed to read candidate blob '{}' for '{}': {e}",
                blob_path.display(),
                art.logical_path
            )
        })?;
        let obs_sha = sha256_hex(&bytes);
        if bytes.len() as u64 != art.byte_len || obs_sha != art.blob_sha256 {
            return Err(format!(
                "candidate blob integrity check failed for '{}' (expected sha={} len={}, observed sha={obs_sha} len={})",
                art.logical_path,
                art.blob_sha256,
                art.byte_len,
                bytes.len()
            ));
        }

        let target = match art.role {
            ArtifactRole::ScenarioSource => workspace.root.join("scenarios").join(&rel),
            ArtifactRole::RawRunConfig | ArtifactRole::OutputArtifact => continue,
            _ => workspace.data_dir.join(&rel),
        };
        write_bytes_atomic(&target, &bytes)?;
        applied.push(format!("blob:{:?}:{}", art.role, art.logical_path));
        copied.push(art.clone());
    }

    Ok(copied)
}

fn rebind_single_role_field(
    base_obj: &mut Map<String, Value>,
    cand_obj: &Map<String, Value>,
    field: &str,
    copied: &[PinnedArtifactRecord],
    role: ArtifactRole,
) {
    if cand_obj.get(field).is_none_or(Value::is_null) {
        return;
    }
    if let Some(first) = copied.iter().find(|a| a.role == role) {
        base_obj.insert(field.to_string(), Value::String(first.logical_path.clone()));
    }
}

/// Apply a single `ChangeDriverCategory`'s config + verified content-addressed blob swap
/// from `candidate_bundle` onto a materialized workspace's `base_obj`.
pub(crate) fn apply_driver_swap(
    output_dir: &Path,
    workspace: &MaterializedReplayWorkspace,
    candidate_bundle: &ReplayBundleManifest,
    base_obj: &mut Map<String, Value>,
    cand_obj: &Map<String, Value>,
    driver: ChangeDriverCategory,
) -> Result<Vec<String>, String> {
    let mut applied = Vec::new();
    match driver {
        ChangeDriverCategory::ValuationRuleEdition => {
            swap_json_field(base_obj, cand_obj, "valuation_elections", &mut applied);
            copy_candidate_blobs(
                output_dir,
                workspace,
                &workspace.bundle,
                candidate_bundle,
                |a| a.role == ArtifactRole::ValuationMethod,
                &mut applied,
            )?;
        }
        ChangeDriverCategory::MortalityAssumption => {
            swap_json_field(base_obj, cand_obj, "mortality_multiplier", &mut applied);
            copy_candidate_blobs(
                output_dir,
                workspace,
                &workspace.bundle,
                candidate_bundle,
                |a| {
                    matches!(
                        a.role,
                        ArtifactRole::RateTable
                            | ArtifactRole::AssumptionBundle
                            | ArtifactRole::AssumptionComponent
                    ) && a.logical_path.to_ascii_lowercase().contains("mortality")
                },
                &mut applied,
            )?;
        }
        ChangeDriverCategory::LapseAssumption => {
            swap_json_field(base_obj, cand_obj, "lapse_scale", &mut applied);
            copy_candidate_blobs(
                output_dir,
                workspace,
                &workspace.bundle,
                candidate_bundle,
                |a| {
                    matches!(
                        a.role,
                        ArtifactRole::RateTable
                            | ArtifactRole::AssumptionBundle
                            | ArtifactRole::AssumptionComponent
                    ) && a.logical_path.to_ascii_lowercase().contains("lapse")
                },
                &mut applied,
            )?;
        }
        ChangeDriverCategory::AccountMapping => {
            swap_json_field(base_obj, cand_obj, "product_mappings", &mut applied);
            let copied = copy_candidate_blobs(
                output_dir,
                workspace,
                &workspace.bundle,
                candidate_bundle,
                |a| a.role == ArtifactRole::AccountMapping,
                &mut applied,
            )?;
            rebind_single_role_field(
                base_obj,
                cand_obj,
                "product_mappings",
                &copied,
                ArtifactRole::AccountMapping,
            );
        }
        ChangeDriverCategory::Reinsurance => {
            swap_json_field(base_obj, cand_obj, "reinsurance_config", &mut applied);
            let copied = copy_candidate_blobs(
                output_dir,
                workspace,
                &workspace.bundle,
                candidate_bundle,
                |a| a.role == ArtifactRole::ReinsuranceConfig,
                &mut applied,
            )?;
            rebind_single_role_field(
                base_obj,
                cand_obj,
                "reinsurance_config",
                &copied,
                ArtifactRole::ReinsuranceConfig,
            );
        }
        ChangeDriverCategory::NumericalOrControlPolicy => {
            swap_json_field(base_obj, cand_obj, "numerical_policy_file", &mut applied);
            let copied = copy_candidate_blobs(
                output_dir,
                workspace,
                &workspace.bundle,
                candidate_bundle,
                |a| a.role == ArtifactRole::NumericalPolicy,
                &mut applied,
            )?;
            rebind_single_role_field(
                base_obj,
                cand_obj,
                "numerical_policy_file",
                &copied,
                ArtifactRole::NumericalPolicy,
            );
        }
        ChangeDriverCategory::ProjectionDates => {
            swap_json_field(base_obj, cand_obj, "projection_date", &mut applied);
            swap_json_field(base_obj, cand_obj, "projection_months", &mut applied);
        }
        ChangeDriverCategory::Population => {
            for field in ["contract_source", "contract_file", "contract_snapshot"] {
                swap_json_field(base_obj, cand_obj, field, &mut applied);
            }
            let copied = copy_candidate_blobs(
                output_dir,
                workspace,
                &workspace.bundle,
                candidate_bundle,
                |a| a.role == ArtifactRole::ContractSnapshot,
                &mut applied,
            )?;
            if let Some(contract) = copied.first() {
                let source = if contract.logical_path.ends_with(".json") {
                    "snapshot"
                } else {
                    "csv"
                };
                base_obj.insert("contract_source".into(), Value::String(source.into()));
                base_obj.remove("contract_snapshot");
                base_obj.insert(
                    "contract_file".into(),
                    Value::String(contract.logical_path.clone()),
                );
            }
        }
        ChangeDriverCategory::ProductOrPricingDefinition => {
            for field in [
                "products",
                "premium_factor",
                "credited_rate_override",
                "credited_rate_strategies",
                "new_money_crediting",
            ] {
                swap_json_field(base_obj, cand_obj, field, &mut applied);
            }
            copy_candidate_blobs(
                output_dir,
                workspace,
                &workspace.bundle,
                candidate_bundle,
                |a| a.role == ArtifactRole::ProductDefinition,
                &mut applied,
            )?;
        }
        ChangeDriverCategory::ReinvestmentOrHedging => {
            for field in ["reinvestment", "dynamic_hedging", "krd_optimization"] {
                swap_json_field(base_obj, cand_obj, field, &mut applied);
            }
        }
        ChangeDriverCategory::ExecutionPathOrDevice => {
            for field in [
                "parallel",
                "use_gpu",
                "full_mechanics_horizon_months",
                "remote_workers",
                "cte_aggregation_grouping",
                "reconciliation_mode",
                "asset_model",
            ] {
                swap_json_field(base_obj, cand_obj, field, &mut applied);
            }
            if let Some(raw_mode) = candidate_bundle
                .execution_settings
                .reconciliation_mode
                .as_deref()
            {
                let mode = raw_mode
                    .parse::<actuarial_math::common::ReconciliationMode>()
                    .map_err(|e| format!("invalid candidate reconciliation_mode: {e}"))?;
                base_obj.insert(
                    "reconciliation_mode".to_string(),
                    Value::String(mode.as_str().to_string()),
                );
                if !applied.iter().any(|k| k == "reconciliation_mode") {
                    applied.push("reconciliation_mode".to_string());
                }
            }
        }
        ChangeDriverCategory::CreditOrEconomicScenario => {
            for field in [
                "rate_shock",
                "dirsa",
                "credit_spread_file",
                "credit_spread_ultimate_file",
                "credit_spread_grading_months",
            ] {
                swap_json_field(base_obj, cand_obj, field, &mut applied);
            }
            copy_candidate_blobs(
                output_dir,
                workspace,
                &workspace.bundle,
                candidate_bundle,
                |a| {
                    matches!(
                        a.role,
                        ArtifactRole::ScenarioSource | ArtifactRole::InnerLoopScenario
                    )
                },
                &mut applied,
            )?;
        }
        ChangeDriverCategory::RandomSeed
        | ChangeDriverCategory::EngineBuild
        | ChangeDriverCategory::OtherConfig => {
            return Err(format!(
                "isolated one-factor rerun workspace is not supported for driver '{}'",
                driver.as_str()
            ));
        }
    }
    Ok(applied)
}

/// Materialize an isolated replay workspace from `baseline_run_id`'s `#646` bundle and swap ONLY
/// the requested `driver` from `candidate_run_id`'s verified `#646` bundle (`REQ-301`, `CMP-03`).
pub fn prepare_isolated_driver_rerun_workspace(
    output_dir: &Path,
    baseline_run_id: &str,
    candidate_run_id: &str,
    driver: ChangeDriverCategory,
    explicit_workspace_dir: Option<&Path>,
) -> Result<IsolatedDriverRerunWorkspace, String> {
    validate_run_id(baseline_run_id)?;
    validate_run_id(candidate_run_id)?;

    let workspace = materialize_replay_workspace(
        output_dir,
        baseline_run_id,
        explicit_workspace_dir,
    )
    .map_err(|rep| {
        let detail = rep
            .first_missing_or_changed
            .as_ref()
            .map(|a| a.detail.as_str())
            .unwrap_or("unavailable prerequisites");
        format!(
            "failed to materialize baseline replay workspace '{baseline_run_id}' ({:?}): {detail}",
            rep.outcome
        )
    })?;

    let cand_verify = verify_replay_bundle_on_disk(output_dir, candidate_run_id);
    if !cand_verify.outcome.is_verified() {
        let detail = cand_verify
            .first_missing_or_changed
            .as_ref()
            .map(|a| a.detail.as_str())
            .unwrap_or("candidate bundle verification failed");
        return Err(format!(
            "candidate replay bundle '{candidate_run_id}' failed integrity check ({:?}): {detail}",
            cand_verify.outcome
        ));
    }

    let candidate_bundle = load_replay_bundle(output_dir, candidate_run_id).map_err(|a| {
        format!(
            "failed to load candidate replay bundle '{candidate_run_id}': {}",
            a.detail
        )
    })?;

    let mut base_val: Value =
        read_json_file(&workspace.config_path, "baseline rebound run_config")?;
    let base_obj = base_val
        .as_object_mut()
        .ok_or_else(|| "baseline rebound run_config must be a JSON object".to_string())?;
    let cand_val: Value = serde_json::from_str(&candidate_bundle.raw_run_config_json)
        .map_err(|e| format!("failed to parse candidate raw_run_config_json: {e}"))?;
    let cand_obj = cand_val
        .as_object()
        .ok_or_else(|| "candidate raw_run_config_json must be a JSON object".to_string())?;

    let applied = apply_driver_swap(
        output_dir,
        &workspace,
        &candidate_bundle,
        base_obj,
        cand_obj,
        driver,
    )?;

    if applied.is_empty() {
        return Err(format!(
            "candidate '{candidate_run_id}' and baseline '{baseline_run_id}' do not differ on driver '{}'; refusing no-op isolated rerun",
            driver.as_str()
        ));
    }

    let updated_json = serde_json::to_vec_pretty(&base_val)
        .map_err(|e| format!("failed to serialize isolated run_config JSON: {e}"))?;
    write_bytes_atomic(&workspace.config_path, &updated_json)?;

    Ok(IsolatedDriverRerunWorkspace {
        workspace,
        baseline_run_id: baseline_run_id.to_string(),
        candidate_run_id: candidate_run_id.to_string(),
        isolated_driver: driver,
        applied_overrides: applied,
    })
}

/// Atomically persist a [`RunComparisonReport`] to `<output_dir>/runs/<compare_id>_comparison.json`.
pub fn write_comparison_artifact(
    output_dir: &Path,
    compare_id: &str,
    report: &RunComparisonReport,
) -> Result<PathBuf, String> {
    validate_run_id(compare_id)?;
    let path = comparison_artifact_path(output_dir, compare_id);
    let json = serde_json::to_vec_pretty(report)
        .map_err(|e| format!("failed to serialize comparison report '{compare_id}': {e}"))?;
    write_bytes_atomic(&path, &json)?;
    Ok(path)
}

/// Load a persisted [`RunComparisonReport`] from `<output_dir>/runs/<compare_id>_comparison.json`.
pub fn load_comparison_artifact(
    output_dir: &Path,
    compare_id: &str,
) -> Result<RunComparisonReport, String> {
    validate_run_id(compare_id)?;
    let path = comparison_artifact_path(output_dir, compare_id);
    read_json_file(&path, "comparison report")
}
