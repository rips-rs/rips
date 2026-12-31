//! Disk bridge assembler, `#648` comparison ingestion, cumulative `#646`
//! stepwise counterfactual workspace builder, and `<bridge_id>_movement.json`
//! export (`spec/reserve-movement-bridge/`, `#640` MOV-01..03).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use actuarial_math::common::{
    BridgeAllocationMethod, ChangeDriverCategory, CounterfactualStepSpec, ExperienceOrigin,
    InteractionConvention, MovementDriverCategory, MovementDriverLeg, MovementScopeInput,
    MovementScopeKey, NumericalPolicy, ReserveMovementBridgeInput, ReserveMovementBridgeReport,
    RunComparisonReport, driver_leg_from_comparison_contribution, evaluate_reserve_movement_bridge,
};
use serde_json::Value;

use crate::replay_store::{
    MaterializedReplayWorkspace, load_replay_bundle, materialize_replay_workspace, validate_run_id,
    verify_replay_bundle_on_disk, write_bytes_atomic,
};
use crate::run_comparison::{
    LoadedRunArtifacts, apply_driver_swap, load_comparison_artifact, load_run_comparison_artifacts,
    read_json_file,
};

/// Relative path to an exported movement bridge JSON artifact (`MOV-03`).
pub fn movement_artifact_rel_path(bridge_id: &str) -> String {
    format!("runs/{bridge_id}_movement.json")
}

/// Full path to an exported movement bridge JSON artifact (`<output_dir>/runs/<bridge_id>_movement.json`).
pub fn movement_artifact_path(output_dir: &Path, bridge_id: &str) -> PathBuf {
    output_dir
        .join("runs")
        .join(format!("{bridge_id}_movement.json"))
}

/// Atomically persist a [`ReserveMovementBridgeReport`] to `<output_dir>/runs/<bridge_id>_movement.json`.
pub fn write_movement_artifact(
    output_dir: &Path,
    bridge_id: &str,
    report: &ReserveMovementBridgeReport,
) -> Result<PathBuf, String> {
    validate_run_id(bridge_id)?;
    let path = movement_artifact_path(output_dir, bridge_id);
    let json = serde_json::to_vec_pretty(report)
        .map_err(|e| format!("failed to serialize movement report '{bridge_id}': {e}"))?;
    write_bytes_atomic(&path, &json)?;
    Ok(path)
}

/// Load a persisted [`ReserveMovementBridgeReport`] from `<output_dir>/runs/<bridge_id>_movement.json`.
pub fn load_movement_artifact(
    output_dir: &Path,
    bridge_id: &str,
) -> Result<ReserveMovementBridgeReport, String> {
    validate_run_id(bridge_id)?;
    let path = movement_artifact_path(output_dir, bridge_id);
    read_json_file(&path, "movement bridge report")
}

fn reserve_metric_id(basis: &str) -> &'static str {
    match basis {
        "gaap" => "gaap_reserve",
        "tax" => "tax_reserve",
        _ => "statutory_reserve",
    }
}

fn parse_bundle_reserve_basis(metric_name: &str) -> Option<&str> {
    metric_name
        .strip_prefix("ending_reserve:")
        .or_else(|| metric_name.strip_prefix("final_reserve:"))
}

/// Extract ending reserve per `(block_id, basis, scenario_index)` from `_monthly.json` and
/// `replay_bundle.output_summary`, preserving sparse reserve months without fabricating zeros.
pub(crate) fn extract_ending_reserves(
    art: &LoadedRunArtifacts,
) -> BTreeMap<(String, String, u32), (Option<u32>, f64)> {
    let mut out: BTreeMap<(String, String, u32), (Option<u32>, f64)> = BTreeMap::new();

    if let Some(blocks) = &art.monthly_blocks {
        for (block_id, raw_rows) in blocks {
            let mut rows = raw_rows.clone();
            rows.sort_by_key(|r| r.month);
            for r in &rows {
                for (basis, &val) in &r.total_reserves {
                    out.insert((block_id.clone(), basis.clone(), 0), (Some(r.month), val));
                }
            }
        }
    }

    if let Some(bundle) = &art.replay_bundle {
        for snap in &bundle.output_summary.metrics {
            let Some(basis) = parse_bundle_reserve_basis(&snap.metric_name) else {
                continue;
            };
            let scen = snap
                .scope_id
                .strip_prefix("SCEN_")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            out.entry((snap.scope_id.clone(), basis.to_string(), scen))
                .or_insert((None, snap.value));
        }
    }

    out
}

/// Options controlling how opening/closing artifacts, `#648` comparison bridges,
/// monthly roll-forward legs, and unmeasured disclosures are assembled.
pub struct MovementAssemblyOptions<'a> {
    pub comparison_reports: &'a [&'a RunComparisonReport],
    pub unmeasured_drivers: &'a [(MovementDriverCategory, String)],
    pub extra_legs: &'a [(MovementScopeKey, MovementDriverLeg)],
    pub include_direct_monthly_rollforward: bool,
}

fn append_unmeasured(
    legs: &mut Vec<MovementDriverLeg>,
    unmeasured: &[(MovementDriverCategory, String)],
) {
    for (cat, reason) in unmeasured {
        legs.push(MovementDriverLeg::unmeasured(
            *cat,
            ExperienceOrigin::Observed,
            reason.clone(),
            "unavailable driver disclosed as unmeasured",
        ));
    }
}

/// Project opening & closing run artifacts, ingested `#648` comparisons, monthly
/// `ReserveMovement` legs, and extra counterfactual legs into deterministic [`MovementScopeInput`]s.
pub fn assemble_movement_scopes(
    opening: &LoadedRunArtifacts,
    closing: &LoadedRunArtifacts,
    opts: &MovementAssemblyOptions<'_>,
) -> Vec<MovementScopeInput> {
    let mut extra_by_key: BTreeMap<MovementScopeKey, Vec<MovementDriverLeg>> = BTreeMap::new();
    for (k, leg) in opts.extra_legs {
        extra_by_key.entry(k.clone()).or_default().push(leg.clone());
    }
    for cmp_rep in opts.comparison_reports {
        for c in &cmp_rep.bridge_contributions {
            // Skip block-level non-reserve metrics (`account_value`, `cash_flow`, `inforce_exposure`)
            // which #648 tags with `basis == "all"`; reserve bridges reconcile named reserve bases.
            if c.basis == "all" {
                continue;
            }
            let (k, leg) = driver_leg_from_comparison_contribution(
                c,
                ExperienceOrigin::Modeled,
                format!("from comparison '{}'", cmp_rep.compare_id),
            );
            extra_by_key.entry(k).or_default().push(leg);
        }
    }

    let mut out = Vec::new();
    if opening.run_id == closing.run_id
        && let Some(blocks) = &closing.monthly_blocks
    {
        for (block_id, raw_rows) in blocks {
            let mut rows = raw_rows.clone();
            rows.sort_by_key(|r| r.month);
            let mut bases = BTreeSet::new();
            for r in &rows {
                for b in r.total_reserves.keys() {
                    bases.insert(b.clone());
                }
            }
            for basis in bases {
                let populated: Vec<_> = rows
                    .iter()
                    .filter_map(|r| r.total_reserves.get(&basis).map(|&v| (r.month, r, v)))
                    .collect();
                let (Some(&(first_m, _, open_v)), Some(&(last_m, _, close_v))) =
                    (populated.first(), populated.last())
                else {
                    continue;
                };
                if populated.len() < 2 {
                    continue;
                }
                let mut drivers = Vec::new();
                if opts.include_direct_monthly_rollforward {
                    let mut rel_sum = 0.0;
                    let mut acc_sum = 0.0;
                    let mut tu_sum = 0.0;
                    for &(m, row, _) in &populated {
                        if m > first_m
                            && let Some(mv) = row.reserve_movements.get(&basis)
                        {
                            rel_sum += mv.release;
                            acc_sum += mv.accrual;
                            tu_sum += mv.true_up;
                        }
                    }
                    if rel_sum != 0.0 {
                        drivers.push(MovementDriverLeg::measured(
                            MovementDriverCategory::ExpectedRelease,
                            ExperienceOrigin::Modeled,
                            rel_sum,
                            "monthly reserve_movements release",
                        ));
                    }
                    if acc_sum != 0.0 {
                        drivers.push(MovementDriverLeg::measured(
                            MovementDriverCategory::InterestAccretion,
                            ExperienceOrigin::Modeled,
                            acc_sum,
                            "monthly reserve_movements accrual",
                        ));
                    }
                    if tu_sum != 0.0 {
                        drivers.push(MovementDriverLeg::measured(
                            MovementDriverCategory::OtherModeledTrueUp,
                            ExperienceOrigin::Modeled,
                            tu_sum,
                            "monthly reserve_movements true_up",
                        ));
                    }
                }

                let key = MovementScopeKey {
                    period_month: Some(last_m),
                    block_id: block_id.clone(),
                    basis: basis.clone(),
                    scenario_index: 0,
                };
                if let Some(extra) = extra_by_key.remove(&key) {
                    drivers.extend(extra);
                }
                append_unmeasured(&mut drivers, opts.unmeasured_drivers);

                out.push(MovementScopeInput {
                    metric_id: reserve_metric_id(&basis).to_string(),
                    key,
                    opening_reserve: open_v,
                    closing_reserve: close_v,
                    drivers,
                });
            }
        }
        if !out.is_empty() {
            return out;
        }
    }

    let open_res = extract_ending_reserves(opening);
    let close_res = extract_ending_reserves(closing);
    type BbsKey = (String, String, u32);
    type ExtraLegsEntry = (Option<u32>, Vec<MovementDriverLeg>);
    let mut extra_by_bbs: BTreeMap<BbsKey, ExtraLegsEntry> = BTreeMap::new();
    for (k, legs) in extra_by_key {
        let entry = extra_by_bbs
            .entry((k.block_id, k.basis, k.scenario_index))
            .or_insert((k.period_month, Vec::new()));
        if entry.0.is_none() {
            entry.0 = k.period_month;
        }
        entry.1.extend(legs);
    }

    let all_keys: BTreeSet<(String, String, u32)> = open_res
        .keys()
        .chain(close_res.keys())
        .chain(extra_by_bbs.keys())
        .cloned()
        .collect();

    for (block_id, basis, scen_idx) in all_keys {
        let (open_m, open_v) = open_res
            .get(&(block_id.clone(), basis.clone(), scen_idx))
            .copied()
            .unwrap_or((None, 0.0));
        let (close_m, close_v) = close_res
            .get(&(block_id.clone(), basis.clone(), scen_idx))
            .copied()
            .unwrap_or((None, 0.0));
        let extra = extra_by_bbs.remove(&(block_id.clone(), basis.clone(), scen_idx));
        let period_month = close_m
            .or(open_m)
            .or_else(|| extra.as_ref().and_then(|(m, _)| *m));
        let mut drivers = extra.map(|(_, l)| l).unwrap_or_default();
        append_unmeasured(&mut drivers, opts.unmeasured_drivers);

        out.push(MovementScopeInput {
            key: MovementScopeKey {
                period_month,
                block_id,
                basis: basis.clone(),
                scenario_index: scen_idx,
            },
            metric_id: reserve_metric_id(&basis).to_string(),
            opening_reserve: open_v,
            closing_reserve: close_v,
            drivers,
        });
    }

    out
}

/// Extract ordered marginal driver deltas (`step_art - prev_art`) across `(block, basis, scenario)`.
pub fn compute_stepwise_marginal_legs(
    prev_art: &LoadedRunArtifacts,
    step_art: &LoadedRunArtifacts,
    step_index: u32,
    driver: MovementDriverCategory,
    origin: ExperienceOrigin,
    detail: &str,
) -> Vec<(MovementScopeKey, MovementDriverLeg)> {
    let prev_res = extract_ending_reserves(prev_art);
    let step_res = extract_ending_reserves(step_art);
    let keys: BTreeSet<(String, String, u32)> =
        prev_res.keys().chain(step_res.keys()).cloned().collect();

    let mut out = Vec::with_capacity(keys.len());
    for (block_id, basis, scenario_index) in keys {
        let (pm, pv) = prev_res
            .get(&(block_id.clone(), basis.clone(), scenario_index))
            .copied()
            .unwrap_or((None, 0.0));
        let (sm, sv) = step_res
            .get(&(block_id.clone(), basis.clone(), scenario_index))
            .copied()
            .unwrap_or((None, 0.0));
        let key = MovementScopeKey {
            period_month: sm.or(pm),
            block_id,
            basis,
            scenario_index,
        };
        let mut leg = MovementDriverLeg::measured(driver, origin, sv - pv, detail);
        leg.step_order_index = Some(step_index);
        out.push((key, leg));
    }
    out
}

/// Request parameters for evaluating a persisted movement bridge under `<output_dir>/runs/`.
pub struct DiskMovementRequest<'a> {
    pub output_dir: &'a Path,
    pub bridge_id: String,
    pub opening_run_id: &'a str,
    pub closing_run_id: &'a str,
    pub comparison_ids: &'a [String],
    pub allocation_method: BridgeAllocationMethod,
    pub interaction_convention: InteractionConvention,
    pub comparison_population: String,
    pub counterfactual_steps: Vec<CounterfactualStepSpec>,
    pub unmeasured_drivers: Vec<(MovementDriverCategory, String)>,
    pub extra_legs: Vec<(MovementScopeKey, MovementDriverLeg)>,
    pub include_direct_monthly_rollforward: bool,
    pub policy: &'a NumericalPolicy,
    pub residual_metric_id: String,
    pub residual_tolerance_override: Option<f64>,
}

/// Load opening/closing runs and optional `#648` comparison artifacts and evaluate `MOV-01..03`.
pub fn explain_movement_on_disk(
    req: DiskMovementRequest<'_>,
) -> Result<ReserveMovementBridgeReport, String> {
    validate_run_id(&req.bridge_id)?;
    let opening = load_run_comparison_artifacts(req.output_dir, req.opening_run_id)?;
    let closing = load_run_comparison_artifacts(req.output_dir, req.closing_run_id)?;

    let mut loaded_cmps = Vec::with_capacity(req.comparison_ids.len());
    for cid in req.comparison_ids {
        loaded_cmps.push(load_comparison_artifact(req.output_dir, cid)?);
    }
    let cmp_refs: Vec<&RunComparisonReport> = loaded_cmps.iter().collect();

    let scopes = assemble_movement_scopes(
        &opening,
        &closing,
        &MovementAssemblyOptions {
            comparison_reports: &cmp_refs,
            unmeasured_drivers: &req.unmeasured_drivers,
            extra_legs: &req.extra_legs,
            include_direct_monthly_rollforward: req.include_direct_monthly_rollforward,
        },
    );

    Ok(evaluate_reserve_movement_bridge(
        ReserveMovementBridgeInput {
            bridge_id: req.bridge_id,
            opening_run_id: req.opening_run_id.to_string(),
            closing_run_id: req.closing_run_id.to_string(),
            source_compare_id: req.comparison_ids.first().cloned(),
            allocation_method: req.allocation_method,
            interaction_convention: req.interaction_convention,
            comparison_population: req.comparison_population,
            counterfactual_steps: req.counterfactual_steps,
            scopes,
            policy: req.policy,
            residual_metric_id: req.residual_metric_id,
            residual_tolerance_override: req.residual_tolerance_override,
        },
    ))
}

/// Materialized opening `#646` workspace with an ordered prefix `[d_1, ..., d_k]`
/// of closing drivers applied cumulatively (`MOV-02`, `REQ-201`).
#[derive(Debug)]
pub struct CumulativeStepwiseWorkspace {
    pub workspace: MaterializedReplayWorkspace,
    pub opening_run_id: String,
    pub closing_run_id: String,
    pub applied_drivers: Vec<ChangeDriverCategory>,
    pub applied_overrides_by_driver: Vec<(ChangeDriverCategory, Vec<String>)>,
}

/// Materialize an isolated `#646` opening workspace and progressively apply `drivers_prefix`
/// from `closing_run_id` without mutating any original run files on disk.
pub fn prepare_cumulative_stepwise_workspace(
    output_dir: &Path,
    opening_run_id: &str,
    closing_run_id: &str,
    drivers_prefix: &[ChangeDriverCategory],
    explicit_workspace_dir: Option<&Path>,
) -> Result<CumulativeStepwiseWorkspace, String> {
    validate_run_id(opening_run_id)?;
    validate_run_id(closing_run_id)?;
    if drivers_prefix.is_empty() {
        return Err("drivers_prefix must contain at least one driver".to_string());
    }
    let mut seen_drivers = BTreeSet::new();
    for &drv in drivers_prefix {
        if !seen_drivers.insert(drv) {
            return Err(format!(
                "duplicate driver '{}' in cumulative stepwise drivers_prefix",
                drv.as_str()
            ));
        }
    }

    let workspace = materialize_replay_workspace(
        output_dir,
        opening_run_id,
        explicit_workspace_dir,
    )
    .map_err(|rep| {
        let detail = rep
            .first_missing_or_changed
            .as_ref()
            .map(|a| a.detail.as_str())
            .unwrap_or("unavailable prerequisites");
        format!(
            "failed to materialize opening replay workspace '{opening_run_id}' ({:?}): {detail}",
            rep.outcome
        )
    })?;

    let close_verify = verify_replay_bundle_on_disk(output_dir, closing_run_id);
    if !close_verify.outcome.is_verified() {
        let detail = close_verify
            .first_missing_or_changed
            .as_ref()
            .map(|a| a.detail.as_str())
            .unwrap_or("closing bundle verification failed");
        return Err(format!(
            "closing replay bundle '{closing_run_id}' failed integrity check ({:?}): {detail}",
            close_verify.outcome
        ));
    }

    let closing_bundle = load_replay_bundle(output_dir, closing_run_id).map_err(|a| {
        format!(
            "failed to load closing replay bundle '{closing_run_id}': {}",
            a.detail
        )
    })?;

    let mut base_val: Value = read_json_file(&workspace.config_path, "opening rebound run_config")?;
    let base_obj = base_val
        .as_object_mut()
        .ok_or_else(|| "opening rebound run_config must be a JSON object".to_string())?;
    let close_val: Value = serde_json::from_str(&closing_bundle.raw_run_config_json)
        .map_err(|e| format!("failed to parse closing raw_run_config_json: {e}"))?;
    let close_obj = close_val
        .as_object()
        .ok_or_else(|| "closing raw_run_config_json must be a JSON object".to_string())?;

    let mut by_driver = Vec::with_capacity(drivers_prefix.len());
    for &drv in drivers_prefix {
        let applied = apply_driver_swap(
            output_dir,
            &workspace,
            &closing_bundle,
            base_obj,
            close_obj,
            drv,
        )?;
        if applied.is_empty() {
            return Err(format!(
                "closing '{closing_run_id}' and opening '{opening_run_id}' do not differ on driver '{}'; refusing no-op cumulative step",
                drv.as_str()
            ));
        }
        by_driver.push((drv, applied));
    }

    let updated_json = serde_json::to_vec_pretty(&base_val)
        .map_err(|e| format!("failed to serialize cumulative stepwise run_config JSON: {e}"))?;
    write_bytes_atomic(&workspace.config_path, &updated_json)?;

    Ok(CumulativeStepwiseWorkspace {
        workspace,
        opening_run_id: opening_run_id.to_string(),
        closing_run_id: closing_run_id.to_string(),
        applied_drivers: drivers_prefix.to_vec(),
        applied_overrides_by_driver: by_driver,
    })
}
