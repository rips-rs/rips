//! CLI runner (`rips-engine export-assurance`) for immutable per-family assurance
//! summaries, 7-axis exception filtering, evidence-store probing, and append-only
//! corrective rerun linkage (`#649` AUD-01..03).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use actuarial_math::common::{
    ASSURANCE_EVIDENCE_KEY, AssuranceEvidenceSummary, AssuranceExceptionSeverity, AssuranceFilter,
    ControlCatalog, ControlCheckInput as Inp, ControlEvaluationReport, ControlOutcome as Out,
    CorrectiveRerunLink, EvidenceBag, EvidenceStoreKind, NumericalPolicy, PublicationStatus,
    ResultQuality, RunManifest, derive_publication_status, filter_assurance_exceptions,
    write_manifest,
};
use chrono::Utc;
use insurance_core::{
    DiskAssuranceRequest, assurance_artifact_rel_path, build_assurance_summary_on_disk,
    link_corrective_rerun_on_disk, write_assurance_artifact,
};

use crate::build_info::{BuildInfo, BuildInfoExt};

fn parse_unavailable_store(raw: &str) -> Result<(EvidenceStoreKind, String, String), String> {
    let parts: Vec<&str> = raw.splitn(3, ':').collect();
    match parts.as_slice() {
        [kind, reason] if !reason.trim().is_empty() => {
            let k = EvidenceStoreKind::parse_label(kind)?;
            Ok((k, k.as_str().to_string(), reason.trim().to_string()))
        }
        [kind, name, reason] if !name.trim().is_empty() && !reason.trim().is_empty() => Ok((
            EvidenceStoreKind::parse_label(kind)?,
            name.trim().to_string(),
            reason.trim().to_string(),
        )),
        _ => Err(format!(
            "invalid --simulate-unavailable-store '{raw}': expected 'store_kind:reason' or 'store_kind:store_name:reason'"
        )),
    }
}

fn evaluate_assurance_controls(
    summary: &AssuranceEvidenceSummary,
    omit_evidence: bool,
) -> (ResultQuality, PublicationStatus, ControlEvaluationReport) {
    let catalog = ControlCatalog::current();
    let mut evidence = EvidenceBag::new();
    evidence.insert("control_inventory_frozen");
    evidence.insert("numerical_policy_frozen");
    if !omit_evidence {
        evidence.insert(ASSURANCE_EVIDENCE_KEY);
    }

    let mut checks = BTreeMap::new();
    for def in &catalog.controls {
        let inp = match def.control_id.as_str() {
            "NUM-01" => Inp::Evaluate(Out::Passed),
            "AUD-01" => Inp::Evaluate(if summary.aud01_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: format!("AUD-01 failed: {}", summary.detail),
                }
            }),
            "AUD-02" => Inp::Evaluate(if summary.aud02_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: format!("AUD-02 failed: {}", summary.detail),
                }
            }),
            "AUD-03" => Inp::Evaluate(if summary.aud03_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: format!("AUD-03 failed: {}", summary.detail),
                }
            }),
            "CTL-03" => {
                let ok = summary.all_passed()
                    && !summary.has_unavailable_required_store
                    && !omit_evidence
                    && summary.publication_status.allows_production_release();
                Inp::Evaluate(if ok {
                    Out::Passed
                } else {
                    Out::Failed {
                        reason: format!(
                            "target publication_status={} or AUD verification incomplete",
                            summary.publication_status
                        ),
                    }
                })
            }
            _ => Inp::Exclude {
                reason: "carrier_projection_only (not applicable to assurance export)".into(),
            },
        };
        checks.insert(def.control_id.clone(), inp);
    }

    let control_report = catalog.evaluate(&checks, &evidence);
    let ok = summary.all_passed()
        && !summary.has_unavailable_required_store
        && !omit_evidence
        && summary.publication_status.allows_production_release();
    let rq = if ok {
        ResultQuality::Completed
    } else {
        ResultQuality::Failed
    };
    let ps = derive_publication_status(rq, &control_report, None);
    (rq, ps, control_report)
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn run_export_assurance(
    run_id: String,
    output_dir: PathBuf,
    assurance_id: Option<String>,
    link_original_run_id: Option<String>,
    rationale: String,
    simulate_unavailable_stores: Vec<String>,
    filter_severity: Option<String>,
    filter_control: Option<String>,
    filter_basis: Option<String>,
    filter_block: Option<String>,
    filter_scenario: Option<u32>,
    filter_contract: Option<String>,
    filter_period: Option<u32>,
    omit_assurance_evidence: bool,
) -> ExitCode {
    let eff_id = assurance_id.unwrap_or_else(|| format!("assurance-{}", uuid::Uuid::new_v4()));

    let mut simulated = Vec::with_capacity(simulate_unavailable_stores.len());
    for raw in &simulate_unavailable_stores {
        match parse_unavailable_store(raw) {
            Ok(v) => simulated.push(v),
            Err(e) => {
                eprintln!("export-assurance: {e}");
                return ExitCode::from(1);
            }
        }
    }

    let sev_filter = match filter_severity.as_deref() {
        Some(raw) => match AssuranceExceptionSeverity::parse_label(raw) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("export-assurance: invalid --filter-severity: {e}");
                return ExitCode::from(1);
            }
        },
        None => None,
    };

    if let Some(orig_id) = link_original_run_id
        && let Err(e) = link_corrective_rerun_on_disk(
            &output_dir,
            CorrectiveRerunLink {
                original_run_id: orig_id,
                corrective_run_id: run_id.clone(),
                linked_control_ids: filter_control.iter().cloned().collect(),
                rationale,
                linked_at_utc: Utc::now().to_rfc3339(),
            },
        )
    {
        eprintln!("export-assurance: failed linking corrective rerun: {e}");
        return ExitCode::from(1);
    }

    let summary = match build_assurance_summary_on_disk(DiskAssuranceRequest {
        output_dir: &output_dir,
        run_id: &run_id,
        assurance_id: eff_id.clone(),
        simulated_unavailable_stores: &simulated,
    }) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("export-assurance: {e}");
            return ExitCode::from(1);
        }
    };

    if let Err(e) = write_assurance_artifact(&output_dir, &eff_id, &summary) {
        eprintln!("export-assurance: failed writing assurance artifact: {e}");
        return ExitCode::from(2);
    }

    let (rq, ps, control_report) = evaluate_assurance_controls(&summary, omit_assurance_evidence);
    let mut manifest = RunManifest::new_completed(
        eff_id.clone(),
        Utc::now().date_naive(),
        output_dir.to_string_lossy().into_owned(),
    );
    manifest.status = if ps.allows_production_release() && summary.all_passed() {
        "completed".to_string()
    } else {
        "failed".to_string()
    };
    manifest.engine_build = Some(BuildInfo::current());
    manifest.numerical_policy = Some(NumericalPolicy::default_policy());
    manifest.result_quality = Some(rq);
    manifest.publication_status = Some(ps);
    manifest.control_report = Some(control_report);
    manifest.assurance_summary = Some(summary.clone());

    if let Err(e) = write_manifest(&manifest, &output_dir) {
        eprintln!("export-assurance: failed writing manifest: {e}");
        return ExitCode::from(2);
    }

    let filter = AssuranceFilter {
        severity: sev_filter,
        family: None,
        control_id: filter_control,
        basis: filter_basis,
        block_id: filter_block,
        scenario_index: filter_scenario,
        policy_id: filter_contract,
        period_month: filter_period,
    };
    let filtered = filter_assurance_exceptions(&summary.exceptions, &filter);

    let out_json = serde_json::json!({
        "assurance_id": eff_id,
        "run_id": summary.run_id,
        "manifest_sha256": summary.manifest_sha256,
        "summary_digest": summary.summary_digest,
        "publication_status": ps,
        "target_publication_status": summary.publication_status,
        "assurance_artifact": assurance_artifact_rel_path(&eff_id),
        "aud01_passed": summary.aud01_passed,
        "aud02_passed": summary.aud02_passed,
        "aud03_passed": summary.aud03_passed,
        "has_unavailable_required_store": summary.has_unavailable_required_store,
        "checks_count": summary.checks_count,
        "observations_count": summary.observations_count,
        "affected_policy_count": summary.affected_policy_count,
        "total_exception_count": summary.total_exception_count,
        "filtered_exception_count": filtered.len(),
        "filtered_exceptions": filtered,
        "corrective_links_count": summary.corrective_links.len(),
        "detail": summary.detail,
    });
    match serde_json::to_string(&out_json) {
        Ok(line) => println!("{line}"),
        Err(e) => {
            eprintln!("export-assurance: failed serializing summary: {e}");
            return ExitCode::from(2);
        }
    }

    if ps.allows_production_release()
        && summary.all_passed()
        && !summary.has_unavailable_required_store
    {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
