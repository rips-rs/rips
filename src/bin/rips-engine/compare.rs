//! CLI runner (`rips-engine compare-runs`) for manifest-first run comparison,
//! stable-ID hierarchical diffing, and isolated one-factor reruns (`#648` CMP-01..03).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use actuarial_math::common::{
    AlignmentAxis, AlignmentDeclaration, COMPARISON_EVIDENCE_KEY, ChangeDriverCategory,
    ComparisonScopeMetadata, ControlCatalog, ControlCheckInput as Inp, ControlEvaluationReport,
    ControlOutcome as Out, EvidenceBag, NumericalPolicy, PublicationStatus, ResultQuality,
    RunComparisonInput, RunComparisonReport, RunManifest, derive_publication_status,
    evaluate_run_comparison, write_manifest,
};
use chrono::Utc;
use insurance_core::{
    DiskComparisonRequest, build_hierarchical_observations, compare_runs_on_disk,
    comparison_artifact_rel_path, load_run_comparison_artifacts,
    prepare_isolated_driver_rerun_workspace, write_comparison_artifact,
};

use crate::build_info::{BuildInfo, BuildInfoExt};
use crate::engine_cache::EngineCache;

fn parse_axis(raw: &str) -> Result<AlignmentAxis, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "currency" => Ok(AlignmentAxis::Currency),
        "identifier_scheme" | "id_scheme" | "id" => Ok(AlignmentAxis::IdentifierScheme),
        "weighting" | "weight" => Ok(AlignmentAxis::Weighting),
        "valuation_scope" | "scope" | "basis" => Ok(AlignmentAxis::ValuationScope),
        other => Err(format!("unknown alignment axis '{other}'")),
    }
}

fn parse_alignment_flag(raw: &str) -> Result<AlignmentDeclaration, String> {
    let parts: Vec<&str> = raw.splitn(5, ':').collect();
    if parts.len() != 5 {
        return Err(format!(
            "invalid --align '{raw}': expected 'axis:baseline:candidate:mapping_rule:approved_by'"
        ));
    }
    Ok(AlignmentDeclaration {
        axis: parse_axis(parts[0])?,
        baseline_label: parts[1].to_string(),
        candidate_label: parts[2].to_string(),
        mapping_rule: parts[3].to_string(),
        approved_by: parts[4].to_string(),
    })
}

fn parse_scope_flag(raw: &str) -> Result<ComparisonScopeMetadata, String> {
    let parts: Vec<&str> = raw.splitn(4, ':').collect();
    if parts.len() != 4 {
        return Err(format!(
            "invalid scope '{raw}': expected 'currency:identifier_scheme:weighting:valuation_scope'"
        ));
    }
    Ok(ComparisonScopeMetadata {
        currency: parts[0].to_string(),
        identifier_scheme: parts[1].to_string(),
        weighting: parts[2].to_string(),
        valuation_scope: parts[3].to_string(),
    })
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
        "no isolated RunManifest written under '{}'",
        runs_dir.display()
    ))
}

fn execute_isolated_driver_comparison(
    req: DiskComparisonRequest<'_>,
    isolate_driver: ChangeDriverCategory,
) -> Result<RunComparisonReport, String> {
    let iso = prepare_isolated_driver_rerun_workspace(
        req.output_dir,
        req.baseline_run_id,
        req.candidate_run_id,
        isolate_driver,
        None,
    )?;

    let inner_out = std::env::temp_dir().join(format!("rips-cmp-iso-{}", uuid::Uuid::new_v4()));
    let mut cache = EngineCache::new_single_shot();
    let max_scen = (iso
        .workspace
        .bundle
        .nested_dependencies
        .outer_scenario_count
        > 0)
    .then_some(
        iso.workspace
            .bundle
            .nested_dependencies
            .outer_scenario_count as u32,
    );

    let exit_code = match iso.workspace.bundle.execution_settings.run_mode.as_str() {
        "projection" => crate::projection::run_projection_with_cache(
            iso.workspace.config_path.clone(),
            iso.workspace.data_dir.clone(),
            inner_out.clone(),
            true,
            true,
            None,
            None,
            &mut cache,
        ),
        "scenarios" => match iso.workspace.scenario_dir.clone() {
            Some(sdir) => crate::scenarios::run_scenario_projection_with_cache(
                iso.workspace.config_path.clone(),
                sdir,
                iso.workspace.data_dir.clone(),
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
            iso.workspace.config_path.clone(),
            iso.workspace.data_dir.clone(),
            inner_out.clone(),
            None,
            None,
            &mut cache,
        ),
        other => {
            let _ = fs::remove_dir_all(&inner_out);
            return Err(format!("unsupported isolated rerun run_mode '{other}'"));
        }
    };

    if exit_code != 0 {
        let _ = fs::remove_dir_all(&inner_out);
        return Err(format!(
            "isolated one-factor rerun exited with code {exit_code}"
        ));
    }

    let iso_run_id = match find_single_run_id(&inner_out) {
        Ok(id) => id,
        Err(e) => {
            let _ = fs::remove_dir_all(&inner_out);
            return Err(e);
        }
    };

    let res = (|| -> Result<RunComparisonReport, String> {
        let base_art = load_run_comparison_artifacts(req.output_dir, req.baseline_run_id)?;
        let iso_art = load_run_comparison_artifacts(&inner_out, &iso_run_id)?;
        let base_series = build_hierarchical_observations(&base_art, &[]);
        let iso_series = build_hierarchical_observations(&iso_art, &[]);

        let mut report = evaluate_run_comparison(RunComparisonInput {
            compare_id: req.compare_id,
            baseline: &base_art.manifest,
            candidate: &iso_art.manifest,
            baseline_scope: req.baseline_scope,
            candidate_scope: req.candidate_scope,
            alignments: req.alignments,
            policy: req.policy,
            baseline_series: &base_series,
            candidate_series: &iso_series,
            claimed_single_driver: req.claimed_single_driver.or(Some(isolate_driver)),
            isolated_rerun_id: Some(iso_run_id),
        });
        report.candidate_run_id = req.candidate_run_id.to_string();
        Ok(report)
    })();

    let _ = fs::remove_dir_all(&inner_out);
    res
}

fn evaluate_comparison_controls(
    report: &RunComparisonReport,
    omit_evidence: bool,
) -> (ResultQuality, PublicationStatus, ControlEvaluationReport) {
    let catalog = ControlCatalog::current();
    let mut evidence = EvidenceBag::new();
    evidence.insert("control_inventory_frozen");
    evidence.insert("numerical_policy_frozen");
    if !omit_evidence {
        evidence.insert(COMPARISON_EVIDENCE_KEY);
    }

    let mut checks = BTreeMap::new();
    for def in &catalog.controls {
        let inp = match def.control_id.as_str() {
            "NUM-01" => Inp::Evaluate(Out::Passed),
            "CMP-01" => Inp::Evaluate(if report.cmp01_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: format!("CMP-01 failed: {}", report.detail),
                }
            }),
            "CMP-02" => Inp::Evaluate(if report.cmp02_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: format!("CMP-02 failed: {}", report.detail),
                }
            }),
            "CMP-03" => Inp::Evaluate(if report.cmp03_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: format!("CMP-03 failed: {}", report.detail),
                }
            }),
            "MOV-01" | "MOV-02" | "MOV-03" => Inp::Exclude {
                reason: "movement_bridge_command_only".into(),
            },
            "AUD-01" | "AUD-02" | "AUD-03" => Inp::Exclude {
                reason: "assurance_export_command_only".into(),
            },
            "OPS-01" | "OPS-02" | "OPS-03" => Inp::Exclude {
                reason: "operations_command_only".into(),
            },
            "CTL-03" => {
                let ok = report.all_passed() && !omit_evidence;
                Inp::Evaluate(if ok {
                    Out::Passed
                } else {
                    Out::Failed {
                        reason: "CMP verification failed or evidence omitted".into(),
                    }
                })
            }
            _ => Inp::Exclude {
                reason: "carrier_projection_only (not applicable to run comparison)".into(),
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
pub(crate) fn run_compare_runs(
    baseline_run_id: String,
    candidate_run_id: String,
    output_dir: PathBuf,
    compare_id: Option<String>,
    claim_driver: Option<String>,
    isolate_driver: Option<String>,
    align: Vec<String>,
    baseline_scope: Option<String>,
    candidate_scope: Option<String>,
    numerical_policy_file: Option<PathBuf>,
    omit_comparison_evidence: bool,
) -> ExitCode {
    let eff_id = compare_id.unwrap_or_else(|| format!("compare-{}", uuid::Uuid::new_v4()));

    let claimed = match claim_driver.as_deref() {
        Some(raw) => match ChangeDriverCategory::parse_label(raw) {
            Ok(c) => Some(c),
            Err(e) => {
                eprintln!("compare-runs: invalid --claim-driver: {e}");
                return ExitCode::from(1);
            }
        },
        None => None,
    };

    let isolated = match isolate_driver.as_deref() {
        Some(raw) => match ChangeDriverCategory::parse_label(raw) {
            Ok(c) => Some(c),
            Err(e) => {
                eprintln!("compare-runs: invalid --isolate-driver: {e}");
                return ExitCode::from(1);
            }
        },
        None => None,
    };

    let mut alignments = Vec::with_capacity(align.len());
    for raw in &align {
        match parse_alignment_flag(raw) {
            Ok(a) => alignments.push(a),
            Err(e) => {
                eprintln!("compare-runs: {e}");
                return ExitCode::from(1);
            }
        }
    }

    let b_scope = match baseline_scope.as_deref() {
        Some(raw) => match parse_scope_flag(raw) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("compare-runs: {e}");
                return ExitCode::from(1);
            }
        },
        None => ComparisonScopeMetadata::default(),
    };
    let c_scope = match candidate_scope.as_deref() {
        Some(raw) => match parse_scope_flag(raw) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("compare-runs: {e}");
                return ExitCode::from(1);
            }
        },
        None => ComparisonScopeMetadata::default(),
    };

    let base_policy = NumericalPolicy::default_policy();
    let policy = match numerical_policy_file {
        Some(ref path) => {
            let toml_str = match fs::read_to_string(path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("compare-runs: failed reading {}: {e}", path.display());
                    return ExitCode::from(1);
                }
            };
            match base_policy.apply_toml_override(&toml_str, None) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("compare-runs: invalid numerical policy override: {e}");
                    return ExitCode::from(1);
                }
            }
        }
        None => base_policy,
    };

    let req = DiskComparisonRequest {
        output_dir: &output_dir,
        compare_id: eff_id.clone(),
        baseline_run_id: &baseline_run_id,
        candidate_run_id: &candidate_run_id,
        baseline_scope: b_scope,
        candidate_scope: c_scope,
        alignments: &alignments,
        policy: &policy,
        claimed_single_driver: claimed,
        isolated_rerun_id: None,
    };
    let report_res = match isolated {
        Some(drv) => execute_isolated_driver_comparison(req, drv),
        None => compare_runs_on_disk(req),
    };

    let report = match report_res {
        Ok(r) => r,
        Err(e) => {
            eprintln!("compare-runs: {e}");
            return ExitCode::from(1);
        }
    };

    if let Err(e) = write_comparison_artifact(&output_dir, &eff_id, &report) {
        eprintln!("compare-runs: failed writing comparison artifact: {e}");
        return ExitCode::from(2);
    }

    let (rq, ps, control_report) = evaluate_comparison_controls(&report, omit_comparison_evidence);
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
    manifest.run_comparison = Some(report.clone());

    if let Err(e) = write_manifest(&manifest, &output_dir) {
        eprintln!("compare-runs: failed writing manifest: {e}");
        return ExitCode::from(2);
    }

    let summary = serde_json::json!({
        "compare_id": eff_id,
        "baseline_run_id": report.baseline_run_id,
        "candidate_run_id": report.candidate_run_id,
        "classification": report.classification,
        "publication_status": ps,
        "comparison_artifact": comparison_artifact_rel_path(&eff_id),
        "cmp01_passed": report.cmp01_passed,
        "cmp02_passed": report.cmp02_passed,
        "cmp03_passed": report.cmp03_passed,
        "isolated_rerun_used": report.isolated_rerun_used,
        "changed_categories": report.manifest_diff.changed_categories,
        "affected_cohorts_count": report.manifest_diff.affected_cohorts.len(),
        "bridge_contributions_count": report.bridge_contributions.len(),
    });
    match serde_json::to_string(&summary) {
        Ok(line) => println!("{line}"),
        Err(e) => {
            eprintln!("compare-runs: failed serializing summary: {e}");
            return ExitCode::from(2);
        }
    }

    if ps == PublicationStatus::Eligible && report.all_passed() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
