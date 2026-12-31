//! Standalone CLI runner (`rips-engine verify-metamorphic`) for `#647` META-01..03.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use actuarial_math::common::metamorphic::{
    METAMORPHIC_VALIDATION_EVIDENCE_KEY, MetamorphicVerificationReport,
};
use actuarial_math::common::{
    ControlCatalog, ControlCheckInput as Inp, ControlEvaluationReport, ControlOutcome as Out,
    EvidenceBag, NumericalPolicy, PublicationStatus, ResultQuality, RunManifest,
    derive_publication_status, write_manifest,
};
use chrono::Utc;
use insurance_core::metamorphic_runner::{
    MetamorphicFaultInjection, MetamorphicRunConfig, run_metamorphic_validation_suite,
};

use crate::build_info::{BuildInfo, BuildInfoExt};

fn meta_failure_reason(cid: &str, rep: &MetamorphicVerificationReport) -> String {
    if cid == "META-03" && (rep.meta03_not_evaluated || rep.vacuous) {
        return "vacuous_metamorphic_suite: applicable_count=0".to_string();
    }
    if let Some(div) = rep.first_divergence.as_ref() {
        format!(
            "{cid}: {:?} case '{}' period={} expected={} observed={} ({})",
            div.relation_id,
            div.case_id,
            div.period_or_index,
            div.expected,
            div.observed,
            div.reason
        )
    } else {
        format!(
            "{cid}: failed_count={} applicable_count={} vacuous={}",
            rep.failed_count, rep.applicable_count, rep.vacuous
        )
    }
}

/// Evaluate `ControlCatalog::current()` for a metamorphic validation run.
///
/// Carrier-projection-only controls are explicitly excluded (`NotApplicable`);
/// missing `report` omits `"metamorphic_validation"` so `META-01..03` become
/// `NotEvaluated` and force `PublicationStatus::Blocked`, while vacuous
/// coverage (`applicable_count == 0` / `meta03_not_evaluated`) marks `META-03`
/// as `NotEvaluated` and blocks publication.
pub(crate) fn evaluate_metamorphic_controls(
    report: Option<&MetamorphicVerificationReport>,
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
            "META-01" | "META-02" | "META-03" => {}
            "CTL-03" => {
                let out = if numerical_policy_frozen
                    && report.is_some_and(MetamorphicVerificationReport::all_passed)
                {
                    Out::Passed
                } else {
                    Out::Failed {
                        reason: "META validation failed or missing evidence".into(),
                    }
                };
                checks.insert("CTL-03".into(), Inp::Evaluate(out));
            }
            other => {
                checks.insert(
                    other.to_string(),
                    Inp::Exclude {
                        reason: "carrier_projection_only (not applicable to verify-metamorphic)"
                            .to_string(),
                    },
                );
            }
        }
    }

    if let Some(rep) = report {
        evidence.insert(METAMORPHIC_VALIDATION_EVIDENCE_KEY);
        checks.insert(
            "META-01".into(),
            Inp::Evaluate(if rep.meta01_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: meta_failure_reason("META-01", rep),
                }
            }),
        );
        checks.insert(
            "META-02".into(),
            Inp::Evaluate(if rep.meta02_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: meta_failure_reason("META-02", rep),
                }
            }),
        );
        let meta03_out = if rep.meta03_not_evaluated || rep.vacuous {
            Out::NotEvaluated {
                reason: "vacuous_metamorphic_suite: applicable_count=0".to_string(),
            }
        } else if rep.meta03_passed {
            Out::Passed
        } else {
            Out::Failed {
                reason: meta_failure_reason("META-03", rep),
            }
        };
        checks.insert("META-03".into(), Inp::Evaluate(meta03_out));
    }

    let control_report = catalog.evaluate(&checks, &evidence);
    let result_quality = if report.is_some_and(MetamorphicVerificationReport::all_passed) {
        ResultQuality::Completed
    } else {
        ResultQuality::Failed
    };
    let pub_status = derive_publication_status(result_quality, &control_report, None);
    (result_quality, pub_status, control_report)
}

pub(crate) fn run_verify_metamorphic(
    seed: u64,
    numerical_policy_file: Option<PathBuf>,
    output_dir: PathBuf,
    run_id: Option<String>,
) -> ExitCode {
    let base_policy = NumericalPolicy::default_policy();
    let policy = match numerical_policy_file {
        Some(ref path) => {
            let toml_str = match std::fs::read_to_string(path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("verify-metamorphic: failed reading {}: {e}", path.display());
                    return ExitCode::from(1);
                }
            };
            match base_policy.apply_toml_override(&toml_str, None) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("verify-metamorphic: invalid numerical policy override: {e}");
                    return ExitCode::from(1);
                }
            }
        }
        None => base_policy,
    };

    let cfg = MetamorphicRunConfig {
        seed,
        fault_injection: MetamorphicFaultInjection::None,
    };
    let (meta_report, exec_error) = match run_metamorphic_validation_suite(&cfg, &policy) {
        Ok(rep) => (Some(rep), None),
        Err(err) => (None, Some(err)),
    };

    let (result_quality, pub_status, control_report) =
        evaluate_metamorphic_controls(meta_report.as_ref(), true);
    let effective_run_id = run_id.unwrap_or_else(|| format!("meta-{}", uuid::Uuid::new_v4()));

    let mut manifest = RunManifest::new_completed(
        effective_run_id.clone(),
        Utc::now().date_naive(),
        "metamorphic_suite".to_string(),
    );
    let all_ok = pub_status == PublicationStatus::Eligible
        && meta_report
            .as_ref()
            .is_some_and(MetamorphicVerificationReport::all_passed);
    manifest.status = if all_ok {
        "completed".to_string()
    } else {
        "failed".to_string()
    };
    manifest.engine_build = Some(BuildInfo::current());
    manifest.numerical_policy = Some(policy);
    manifest.result_quality = Some(result_quality);
    manifest.publication_status = Some(pub_status);
    manifest.control_report = Some(control_report);
    manifest.metamorphic_verification = meta_report.clone();

    if let Err(e) = write_manifest(&manifest, &output_dir) {
        eprintln!("verify-metamorphic: failed writing manifest: {e}");
        return ExitCode::from(2);
    }
    let manifest_path = output_dir
        .join("runs")
        .join(format!("{effective_run_id}.json"));

    let summary = match meta_report.as_ref() {
        Some(rep) => serde_json::json!({
            "run_id": effective_run_id,
            "manifest_path": manifest_path,
            "seed": rep.seed,
            "spec_version": rep.spec_version,
            "total_cases": rep.total_cases,
            "applicable_count": rep.applicable_count,
            "excluded_count": rep.excluded_count,
            "passed_count": rep.passed_count,
            "failed_count": rep.failed_count,
            "vacuous": rep.vacuous,
            "meta01_passed": rep.meta01_passed,
            "meta02_passed": rep.meta02_passed,
            "meta03_passed": rep.meta03_passed,
            "meta03_not_evaluated": rep.meta03_not_evaluated,
            "result_quality": result_quality,
            "publication_status": pub_status,
        }),
        None => serde_json::json!({
            "run_id": effective_run_id,
            "manifest_path": manifest_path,
            "seed": seed,
            "applicable_count": 0,
            "vacuous": true,
            "meta01_passed": false,
            "meta02_passed": false,
            "meta03_passed": false,
            "meta03_not_evaluated": true,
            "result_quality": result_quality,
            "publication_status": pub_status,
            "error": exec_error,
        }),
    };
    match serde_json::to_string(&summary) {
        Ok(line) => println!("{line}"),
        Err(e) => {
            eprintln!("verify-metamorphic: failed serializing summary: {e}");
            return ExitCode::from(2);
        }
    }

    if all_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_metamorphic_evidence_forces_not_evaluated_and_blocked() {
        let (_rq, pub_status, report) = evaluate_metamorphic_controls(None, true);
        assert_eq!(pub_status, PublicationStatus::Blocked);
        assert_eq!(report.summary.not_evaluated_required_count, 3);
        for cid in ["META-01", "META-02", "META-03"] {
            let eval = report
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .expect(cid);
            assert!(matches!(eval.outcome, Out::NotEvaluated { .. }));
        }
    }

    #[test]
    fn vacuous_all_excluded_suite_forces_meta03_not_evaluated_and_blocked() {
        let policy = NumericalPolicy::default_policy();
        let cfg = MetamorphicRunConfig {
            seed: 42,
            fault_injection: MetamorphicFaultInjection::AllExcludedVacuous,
        };
        let rep = run_metamorphic_validation_suite(&cfg, &policy).expect("vacuous suite");
        assert!(rep.vacuous && rep.meta03_not_evaluated);

        let (_rq, pub_status, ctrl_rep) = evaluate_metamorphic_controls(Some(&rep), true);
        assert_eq!(pub_status, PublicationStatus::Blocked);
        let meta03 = ctrl_rep
            .evaluations
            .iter()
            .find(|e| e.control_id == "META-03")
            .expect("META-03");
        assert!(matches!(
            &meta03.outcome,
            Out::NotEvaluated { reason } if reason.contains("vacuous_metamorphic_suite")
        ));
    }

    #[test]
    fn injected_split_and_lapse_divergences_block_publication() {
        let policy = NumericalPolicy::default_policy();
        for (fault, expected_cid) in [
            (MetamorphicFaultInjection::BrokenExposureSplit, "META-01"),
            (MetamorphicFaultInjection::BrokenZeroLapse, "META-02"),
        ] {
            let cfg = MetamorphicRunConfig {
                seed: 77,
                fault_injection: fault,
            };
            let rep = run_metamorphic_validation_suite(&cfg, &policy).expect("fault suite");
            assert!(rep.first_divergence.is_some());
            let (_rq, pub_status, ctrl_rep) = evaluate_metamorphic_controls(Some(&rep), true);
            assert_eq!(pub_status, PublicationStatus::Blocked);
            let eval = ctrl_rep
                .evaluations
                .iter()
                .find(|e| e.control_id == expected_cid)
                .expect(expected_cid);
            assert!(matches!(eval.outcome, Out::Failed { .. }));
        }
    }
}
