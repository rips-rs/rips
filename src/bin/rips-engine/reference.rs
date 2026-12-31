//! Standalone CLI runner (`rips-engine verify-reference`) for `#644` reference portfolios.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use actuarial_math::common::{
    ControlCatalog, ControlCheckInput as Inp, ControlEvaluationReport, ControlOutcome as Out,
    EvidenceBag, NumericalPolicy, PublicationStatus, REFERENCE_COHORT_ID, REFERENCE_EVIDENCE_KEY,
    ReferencePortfolioVerificationReport, ResultQuality, RunManifest, build_coverage_matrix,
    derive_publication_status, evaluate_cohort_bias, write_manifest,
};
use chrono::Utc;
use insurance_core::reference_runner::{ExecutionMode, verify_reference_portfolio_dir};

use crate::build_info::{BuildInfo, BuildInfoExt};

fn ref_failure_reason(cid: &str, rep: &ReferencePortfolioVerificationReport) -> String {
    match cid {
        "REF-01" if !rep.integrity_errors.is_empty() => {
            format!("REF-01: {}", rep.integrity_errors.join("; "))
        }
        "REF-02" => {
            let failing: Vec<String> = rep
                .case_results
                .iter()
                .filter(|c| !c.passed)
                .take(3)
                .map(|c| format!("{}: {}", c.case_id, c.failure_reasons.join(", ")))
                .collect();
            if failing.is_empty() {
                format!(
                    "REF-02: cases_failed={} of cases_total={}",
                    rep.cases_failed, rep.cases_total
                )
            } else {
                format!("REF-02: {}", failing.join("; "))
            }
        }
        "REF-03" if rep.cohort_bias.materiality_breached => format!(
            "REF-03: cohort materiality breached ({})",
            rep.cohort_bias.breach_reasons.join("; ")
        ),
        _ => format!(
            "{cid}: cases_failed={}, integrity_errors={}",
            rep.cases_failed,
            rep.integrity_errors.len()
        ),
    }
}

/// Evaluate `ControlCatalog::current()` for a reference-portfolio verification run.
///
/// Carrier-projection-only controls are explicitly excluded (`NotApplicable`);
/// missing `report` omits `"reference_portfolio_verification"` so `REF-01..03`
/// become `NotEvaluated` and force `PublicationStatus::Blocked`.
pub(crate) fn evaluate_reference_controls(
    report: Option<&ReferencePortfolioVerificationReport>,
    numerical_policy_frozen: bool,
) -> (ResultQuality, PublicationStatus, ControlEvaluationReport) {
    let catalog = ControlCatalog::current();
    let mut evidence = EvidenceBag::new();
    evidence.insert("control_inventory_frozen");

    let mut checks: BTreeMap<String, Inp> = BTreeMap::new();
    for def in &catalog.controls {
        match def.control_id.as_str() {
            "NUM-01" => {
                if numerical_policy_frozen {
                    evidence.insert("numerical_policy_frozen");
                    checks.insert("NUM-01".into(), Inp::Evaluate(Out::Passed));
                } else {
                    checks.insert(
                        "NUM-01".into(),
                        Inp::Evaluate(Out::Failed {
                            reason: "NUM-01: numerical policy not frozen".into(),
                        }),
                    );
                }
            }
            "REF-01" | "REF-02" | "REF-03" => {}
            "CTL-03" => {
                let out = if numerical_policy_frozen
                    && report.is_some_and(ReferencePortfolioVerificationReport::all_passed)
                {
                    Out::Passed
                } else {
                    Out::Failed {
                        reason: "REF verification failed or missing evidence".into(),
                    }
                };
                checks.insert("CTL-03".into(), Inp::Evaluate(out));
            }
            other => {
                checks.insert(
                    other.to_string(),
                    Inp::Exclude {
                        reason: "carrier_projection_only (not applicable to verify-reference)"
                            .to_string(),
                    },
                );
            }
        }
    }

    if let Some(rep) = report {
        evidence.insert(REFERENCE_EVIDENCE_KEY);
        for (cid, passed) in [
            ("REF-01", rep.ref01_passed),
            ("REF-02", rep.ref02_passed),
            ("REF-03", rep.ref03_passed),
        ] {
            let out = if passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: ref_failure_reason(cid, rep),
                }
            };
            checks.insert(cid.into(), Inp::Evaluate(out));
        }
    }

    let control_report = catalog.evaluate(&checks, &evidence);
    let result_quality = if report.is_some_and(ReferencePortfolioVerificationReport::all_passed) {
        ResultQuality::Completed
    } else {
        ResultQuality::Failed
    };
    let pub_status = derive_publication_status(result_quality, &control_report, None);
    (result_quality, pub_status, control_report)
}

fn failed_integrity_report(
    portfolio_dir: &Path,
    policy_hash: String,
    integrity_errors: Vec<String>,
) -> ReferencePortfolioVerificationReport {
    let version = portfolio_dir
        .file_name()
        .and_then(|s| s.to_str())
        .map_or_else(|| "unknown".to_string(), ToString::to_string);
    ReferencePortfolioVerificationReport {
        portfolio_version: version,
        manifest_hash: String::new(),
        numerical_policy_hash: policy_hash,
        cases_total: 0,
        cases_evaluated: 0,
        cases_passed: 0,
        cases_failed: 0,
        revision_verified: None,
        coverage_matrix: build_coverage_matrix(&[]),
        cohort_bias: evaluate_cohort_bias(REFERENCE_COHORT_ID, &[], None),
        case_results: Vec::new(),
        integrity_errors,
        ref01_passed: false,
        ref02_passed: false,
        ref03_passed: false,
    }
}

pub(crate) fn run_verify_reference(
    portfolio_dir: PathBuf,
    prior_portfolio_dir: Option<PathBuf>,
    numerical_policy_file: Option<PathBuf>,
    output_dir: PathBuf,
    parallel: bool,
    run_id: Option<String>,
) -> ExitCode {
    let base_policy = NumericalPolicy::default_policy();
    let policy = match numerical_policy_file {
        Some(ref path) => {
            let toml_str = match std::fs::read_to_string(path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("verify-reference: failed reading {}: {e}", path.display());
                    return ExitCode::from(1);
                }
            };
            match base_policy.apply_toml_override(&toml_str, None) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("verify-reference: invalid numerical policy override: {e}");
                    return ExitCode::from(1);
                }
            }
        }
        None => base_policy,
    };
    let mode = if parallel {
        ExecutionMode::Parallel
    } else {
        ExecutionMode::Sequential
    };
    let ref_report = match verify_reference_portfolio_dir(
        &portfolio_dir,
        prior_portfolio_dir.as_deref(),
        &policy,
        mode,
    ) {
        Ok(rep) => rep,
        Err(errs) => failed_integrity_report(&portfolio_dir, policy.policy_hash.clone(), errs),
    };

    let (result_quality, pub_status, control_report) =
        evaluate_reference_controls(Some(&ref_report), true);
    let effective_run_id = run_id.unwrap_or_else(|| format!("ref-{}", uuid::Uuid::new_v4()));

    let mut manifest = RunManifest::new_completed(
        effective_run_id.clone(),
        Utc::now().date_naive(),
        portfolio_dir.to_string_lossy().into_owned(),
    );
    manifest.status = if pub_status == PublicationStatus::Eligible && ref_report.all_passed() {
        "completed".to_string()
    } else {
        "failed".to_string()
    };
    manifest.engine_build = Some(BuildInfo::current());
    manifest.numerical_policy = Some(policy);
    manifest.result_quality = Some(result_quality);
    manifest.publication_status = Some(pub_status);
    manifest.control_report = Some(control_report);
    manifest.reference_verification = Some(ref_report.clone());

    if let Err(e) = write_manifest(&manifest, &output_dir) {
        eprintln!("verify-reference: failed writing manifest: {e}");
        return ExitCode::from(2);
    }
    let manifest_path = output_dir
        .join("runs")
        .join(format!("{effective_run_id}.json"));

    let summary = serde_json::json!({
        "run_id": effective_run_id,
        "manifest_path": manifest_path,
        "portfolio_version": ref_report.portfolio_version,
        "cases_total": ref_report.cases_total,
        "cases_passed": ref_report.cases_passed,
        "cases_failed": ref_report.cases_failed,
        "revision_verified": ref_report.revision_verified,
        "ref01_passed": ref_report.ref01_passed,
        "ref02_passed": ref_report.ref02_passed,
        "ref03_passed": ref_report.ref03_passed,
        "result_quality": result_quality,
        "publication_status": pub_status,
        "integrity_errors": ref_report.integrity_errors,
    });
    match serde_json::to_string(&summary) {
        Ok(line) => println!("{line}"),
        Err(e) => {
            eprintln!("verify-reference: failed serializing summary: {e}");
            return ExitCode::from(2);
        }
    }

    if pub_status == PublicationStatus::Eligible && ref_report.all_passed() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_reference_evidence_forces_not_evaluated_and_blocked() {
        let (_rq, pub_status, report) = evaluate_reference_controls(None, true);
        assert_eq!(pub_status, PublicationStatus::Blocked);
        assert_eq!(report.summary.not_evaluated_required_count, 3);
        for cid in ["REF-01", "REF-02", "REF-03"] {
            let eval = report
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .expect(cid);
            assert!(matches!(eval.outcome, Out::NotEvaluated { .. }));
        }
    }
}
