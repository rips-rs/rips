//! CLI runner (`rips-engine explain-movement`) for signed reserve movement
//! bridges, cumulative `#646` stepwise counterfactual reruns, `#648` comparison
//! bridges, and pre-netting residual isolation (`#640` MOV-01..03).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use actuarial_math::common::{
    BridgeAllocationMethod, ChangeDriverCategory, ControlCatalog, ControlCheckInput as Inp,
    ControlEvaluationReport, ControlOutcome as Out, CounterfactualStepSpec, EvidenceBag,
    ExperienceOrigin, InteractionConvention, MOVEMENT_BRIDGE_EVIDENCE_KEY, MovementDriverCategory,
    MovementDriverLeg, MovementScopeKey, NumericalPolicy, PublicationStatus,
    ReserveMovementBridgeReport, ResultQuality, RunManifest, derive_publication_status,
    write_manifest,
};
use chrono::Utc;
use insurance_core::{
    DiskMovementRequest, compute_stepwise_marginal_legs, explain_movement_on_disk,
    load_comparison_artifact, load_run_comparison_artifacts, movement_artifact_rel_path,
    prepare_cumulative_stepwise_workspace, write_movement_artifact,
};

use crate::build_info::{BuildInfo, BuildInfoExt};
use crate::engine_cache::EngineCache;

fn parse_unmeasured_flag(raw: &str) -> Result<(MovementDriverCategory, String), String> {
    let parts: Vec<&str> = raw.splitn(2, ':').collect();
    if parts.len() != 2 || parts[1].trim().is_empty() {
        return Err(format!(
            "invalid --unmeasured '{raw}': expected 'driver:reason' with non-empty reason"
        ));
    }
    Ok((
        MovementDriverCategory::parse_label(parts[0])?,
        parts[1].trim().to_string(),
    ))
}

fn find_single_run_id(output_dir: &Path) -> Result<String, String> {
    let runs_dir = output_dir.join("runs");
    let entries =
        fs::read_dir(&runs_dir).map_err(|e| format!("read '{}': {e}", runs_dir.display()))?;
    for ent in entries {
        let p = ent
            .map_err(|e| format!("read entry in '{}': {e}", runs_dir.display()))?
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
        let man: RunManifest =
            serde_json::from_str(&raw).map_err(|e| format!("parse '{}': {e}", p.display()))?;
        return Ok(man.run_id);
    }
    Err(format!(
        "no stepwise RunManifest written under '{}'",
        runs_dir.display()
    ))
}

type StepwiseLegs = (
    Vec<CounterfactualStepSpec>,
    Vec<(MovementScopeKey, MovementDriverLeg)>,
);

fn execute_cumulative_stepwise_legs(
    output_dir: &Path,
    opening_run_id: &str,
    closing_run_id: &str,
    step_drivers: &[ChangeDriverCategory],
    population: &str,
) -> Result<StepwiseLegs, String> {
    let mut prev_art = load_run_comparison_artifacts(output_dir, opening_run_id)?;
    let mut steps = Vec::with_capacity(step_drivers.len());
    let mut extra_legs = Vec::new();

    for idx in 0..step_drivers.len() {
        let prefix = &step_drivers[..=idx];
        let drv = step_drivers[idx];
        let step_index = (idx + 1) as u32;
        let ws = prepare_cumulative_stepwise_workspace(
            output_dir,
            opening_run_id,
            closing_run_id,
            prefix,
            None,
        )?;

        let inner_out =
            std::env::temp_dir().join(format!("rips-mov-step-{}", uuid::Uuid::new_v4()));
        let mut cache = EngineCache::new_single_shot();
        let max_scen = (ws.workspace.bundle.nested_dependencies.outer_scenario_count > 0)
            .then_some(ws.workspace.bundle.nested_dependencies.outer_scenario_count as u32);

        let exit_code = match ws.workspace.bundle.execution_settings.run_mode.as_str() {
            "projection" => crate::projection::run_projection_with_cache(
                ws.workspace.config_path.clone(),
                ws.workspace.data_dir.clone(),
                inner_out.clone(),
                true,
                true,
                None,
                None,
                &mut cache,
            ),
            "scenarios" => match ws.workspace.scenario_dir.clone() {
                Some(sdir) => crate::scenarios::run_scenario_projection_with_cache(
                    ws.workspace.config_path.clone(),
                    sdir,
                    ws.workspace.data_dir.clone(),
                    inner_out.clone(),
                    0.01,
                    max_scen,
                    None,
                    None,
                    &mut cache,
                ),
                None => 1,
            },
            "dirsa" => crate::dirsa::run_dirsa_projection_with_cache(
                ws.workspace.config_path.clone(),
                ws.workspace.data_dir.clone(),
                inner_out.clone(),
                None,
                None,
                &mut cache,
            ),
            other => {
                let _ = fs::remove_dir_all(&inner_out);
                return Err(format!("unsupported stepwise rerun run_mode '{other}'"));
            }
        };

        if exit_code != 0 {
            let _ = fs::remove_dir_all(&inner_out);
            return Err(format!(
                "stepwise rerun {step_index} ('{}') exited with code {exit_code}",
                drv.as_str()
            ));
        }

        let step_res = (|| -> Result<_, String> {
            let step_run_id = find_single_run_id(&inner_out)?;
            let step_art = load_run_comparison_artifacts(&inner_out, &step_run_id)?;
            let mov_drv = MovementDriverCategory::from_comparison_driver(drv);
            let detail = format!("cumulative stepwise rerun {step_index}: {}", drv.as_str());
            let legs = compute_stepwise_marginal_legs(
                &prev_art,
                &step_art,
                step_index,
                mov_drv,
                ExperienceOrigin::Modeled,
                &detail,
            );
            extra_legs.extend(legs);

            let inputs_summary = ws
                .applied_overrides_by_driver
                .iter()
                .map(|(d, ov)| format!("{}:[{}]", d.as_str(), ov.join(",")))
                .collect::<Vec<_>>()
                .join("; ");
            steps.push(CounterfactualStepSpec {
                step_index,
                driver: mov_drv,
                origin: ExperienceOrigin::Modeled,
                counterfactual_inputs: if inputs_summary.is_empty() {
                    format!("step_{step_index}:{}", drv.as_str())
                } else {
                    inputs_summary
                },
                comparison_population: population.to_string(),
                step_run_id: Some(step_run_id),
            });
            Ok(step_art)
        })();

        let _ = fs::remove_dir_all(&inner_out);
        prev_art = step_res?;
    }

    Ok((steps, extra_legs))
}

fn build_compare_id_steps(
    output_dir: &Path,
    compare_ids: &[String],
    population: &str,
) -> Result<Vec<CounterfactualStepSpec>, String> {
    let mut steps = Vec::with_capacity(compare_ids.len());
    for (idx, cid) in compare_ids.iter().enumerate() {
        let cmp = load_comparison_artifact(output_dir, cid)?;
        let driver = cmp
            .claimed_single_driver
            .or_else(|| cmp.manifest_diff.changed_categories.first().copied())
            .map(MovementDriverCategory::from_comparison_driver)
            .unwrap_or(MovementDriverCategory::OtherModeledTrueUp);
        steps.push(CounterfactualStepSpec {
            step_index: (idx + 1) as u32,
            driver,
            origin: ExperienceOrigin::Modeled,
            counterfactual_inputs: format!(
                "compare_id={} ({} -> {})",
                cmp.compare_id, cmp.baseline_run_id, cmp.candidate_run_id
            ),
            comparison_population: population.to_string(),
            step_run_id: cmp
                .isolated_rerun_id
                .clone()
                .or_else(|| Some(cmp.candidate_run_id.clone())),
        });
    }
    Ok(steps)
}

fn evaluate_movement_controls(
    report: &ReserveMovementBridgeReport,
    omit_evidence: bool,
) -> (ResultQuality, PublicationStatus, ControlEvaluationReport) {
    let catalog = ControlCatalog::current();
    let mut evidence = EvidenceBag::new();
    evidence.insert("control_inventory_frozen");
    evidence.insert("numerical_policy_frozen");
    if !omit_evidence {
        evidence.insert(MOVEMENT_BRIDGE_EVIDENCE_KEY);
    }

    let mut checks = BTreeMap::new();
    for def in &catalog.controls {
        let inp = match def.control_id.as_str() {
            "NUM-01" => Inp::Evaluate(Out::Passed),
            "MOV-01" => Inp::Evaluate(if report.mov01_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: format!("MOV-01 failed: {}", report.detail),
                }
            }),
            "MOV-02" => Inp::Evaluate(if report.mov02_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: format!("MOV-02 failed: {}", report.detail),
                }
            }),
            "MOV-03" => Inp::Evaluate(if report.mov03_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: format!("MOV-03 failed: {}", report.detail),
                }
            }),
            "CTL-03" => {
                let ok = report.all_passed() && !omit_evidence;
                Inp::Evaluate(if ok {
                    Out::Passed
                } else {
                    Out::Failed {
                        reason: "MOV verification failed or evidence omitted".into(),
                    }
                })
            }
            "AUD-01" | "AUD-02" | "AUD-03" => Inp::Exclude {
                reason: "assurance_export_command_only".into(),
            },
            "OPS-01" | "OPS-02" | "OPS-03" => Inp::Exclude {
                reason: "operations_command_only".into(),
            },
            _ => Inp::Exclude {
                reason: "carrier_projection_only (not applicable to movement bridge)".into(),
            },
        };
        checks.insert(def.control_id.clone(), inp);
    }

    let control_report = catalog.evaluate(&checks, &evidence);
    let ok = report.all_passed() && !omit_evidence;
    let rq = if ok {
        ResultQuality::Completed
    } else {
        ResultQuality::Failed
    };
    let ps = derive_publication_status(rq, &control_report, None);
    (rq, ps, control_report)
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn run_explain_movement(
    opening_run_id: String,
    closing_run_id: String,
    output_dir: PathBuf,
    bridge_id: Option<String>,
    compare_ids: Vec<String>,
    step_drivers: Vec<String>,
    allocation_method: Option<String>,
    interaction_convention: String,
    population: String,
    unmeasured: Vec<String>,
    residual_metric_id: String,
    residual_tolerance: Option<f64>,
    numerical_policy_file: Option<PathBuf>,
    omit_movement_evidence: bool,
) -> ExitCode {
    let eff_id = bridge_id.unwrap_or_else(|| format!("bridge-{}", uuid::Uuid::new_v4()));

    let mut parsed_step_drivers = Vec::with_capacity(step_drivers.len());
    for raw in &step_drivers {
        match ChangeDriverCategory::parse_label(raw) {
            Ok(d) => parsed_step_drivers.push(d),
            Err(e) => {
                eprintln!("explain-movement: invalid --step-driver '{raw}': {e}");
                return ExitCode::from(1);
            }
        }
    }

    let alloc_method = match allocation_method.as_deref() {
        Some(raw) => match BridgeAllocationMethod::parse_label(raw) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("explain-movement: {e}");
                return ExitCode::from(1);
            }
        },
        None => {
            if !parsed_step_drivers.is_empty() || !compare_ids.is_empty() {
                BridgeAllocationMethod::ControlledReruns
            } else {
                BridgeAllocationMethod::DirectRollForward
            }
        }
    };

    let convention = match InteractionConvention::parse_label(&interaction_convention) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("explain-movement: {e}");
            return ExitCode::from(1);
        }
    };

    let mut unmeasured_drivers = Vec::with_capacity(unmeasured.len());
    for raw in &unmeasured {
        match parse_unmeasured_flag(raw) {
            Ok(u) => unmeasured_drivers.push(u),
            Err(e) => {
                eprintln!("explain-movement: {e}");
                return ExitCode::from(1);
            }
        }
    }

    let base_policy = NumericalPolicy::default_policy();
    let policy = match numerical_policy_file {
        Some(ref path) => {
            let toml_str = match fs::read_to_string(path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("explain-movement: failed reading {}: {e}", path.display());
                    return ExitCode::from(1);
                }
            };
            match base_policy.apply_toml_override(&toml_str, None) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("explain-movement: invalid numerical policy override: {e}");
                    return ExitCode::from(1);
                }
            }
        }
        None => base_policy,
    };

    let (counterfactual_steps, extra_legs) = if !parsed_step_drivers.is_empty() {
        match execute_cumulative_stepwise_legs(
            &output_dir,
            &opening_run_id,
            &closing_run_id,
            &parsed_step_drivers,
            &population,
        ) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("explain-movement: {e}");
                return ExitCode::from(1);
            }
        }
    } else if !compare_ids.is_empty() {
        match build_compare_id_steps(&output_dir, &compare_ids, &population) {
            Ok(steps) => (steps, Vec::new()),
            Err(e) => {
                eprintln!("explain-movement: {e}");
                return ExitCode::from(1);
            }
        }
    } else {
        (Vec::new(), Vec::new())
    };

    let include_direct_rollforward = opening_run_id == closing_run_id
        && compare_ids.is_empty()
        && parsed_step_drivers.is_empty();

    let report = match explain_movement_on_disk(DiskMovementRequest {
        output_dir: &output_dir,
        bridge_id: eff_id.clone(),
        opening_run_id: &opening_run_id,
        closing_run_id: &closing_run_id,
        comparison_ids: &compare_ids,
        allocation_method: alloc_method,
        interaction_convention: convention,
        comparison_population: population,
        counterfactual_steps,
        unmeasured_drivers,
        extra_legs,
        include_direct_monthly_rollforward: include_direct_rollforward,
        policy: &policy,
        residual_metric_id,
        residual_tolerance_override: residual_tolerance,
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("explain-movement: {e}");
            return ExitCode::from(1);
        }
    };

    if let Err(e) = write_movement_artifact(&output_dir, &eff_id, &report) {
        eprintln!("explain-movement: failed writing movement artifact: {e}");
        return ExitCode::from(2);
    }

    let (rq, ps, control_report) = evaluate_movement_controls(&report, omit_movement_evidence);
    let mut manifest = RunManifest::new_completed(
        eff_id.clone(),
        Utc::now().date_naive(),
        output_dir.to_string_lossy().into_owned(),
    );
    manifest.status = if ps == PublicationStatus::Eligible && report.all_passed() {
        "completed".to_string()
    } else {
        "failed".to_string()
    };
    manifest.engine_build = Some(BuildInfo::current());
    manifest.numerical_policy = Some(policy);
    manifest.result_quality = Some(rq);
    manifest.publication_status = Some(ps);
    manifest.control_report = Some(control_report);
    manifest.reserve_movement_bridge = Some(report.clone());

    if let Err(e) = write_manifest(&manifest, &output_dir) {
        eprintln!("explain-movement: failed writing manifest: {e}");
        return ExitCode::from(2);
    }

    let summary = serde_json::json!({
        "bridge_id": eff_id,
        "opening_run_id": report.opening_run_id,
        "closing_run_id": report.closing_run_id,
        "publication_status": ps,
        "movement_artifact": movement_artifact_rel_path(&eff_id),
        "mov01_passed": report.mov01_passed,
        "mov02_passed": report.mov02_passed,
        "mov03_passed": report.mov03_passed,
        "net_unexplained_residual": report.net_unexplained_residual,
        "gross_abs_unexplained_residual": report.gross_abs_unexplained_residual,
        "breaching_scope_count": report.breaching_scope_count,
        "unmeasured_driver_count": report.unmeasured_driver_count,
        "deduplicated_contribution_count": report.deduplicated_contribution_count,
        "detail": report.detail,
    });
    match serde_json::to_string(&summary) {
        Ok(line) => println!("{line}"),
        Err(e) => {
            eprintln!("explain-movement: failed serializing summary: {e}");
            return ExitCode::from(2);
        }
    }

    if ps == PublicationStatus::Eligible && report.all_passed() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
