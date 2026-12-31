//! Standalone CLI runner (`rips-engine verify-property`) for `#645` contract invariants.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use actuarial_math::common::property_invariants::{
    PROPERTY_GENERATOR_VERSION, PROPERTY_INVARIANTS_EVIDENCE_KEY, PropertyVerificationReport,
};
use actuarial_math::common::{
    ControlCatalog, ControlCheckInput as Inp, ControlEvaluationReport, ControlOutcome as Out,
    EvidenceBag, NumericalPolicy, PublicationStatus, ResultQuality, RunManifest,
    derive_publication_status, write_manifest,
};
use chrono::Utc;
use insurance_core::property_runner::{
    PropertyFaultInjection, PropertyRunConfig, run_property_verification_suite,
};

use crate::build_info::{BuildInfo, BuildInfoExt};

fn prop_failure_reason(cid: &str, rep: &PropertyVerificationReport) -> String {
    match cid {
        "PROP-01" => format!(
            "PROP-01: cases_executed={} prop01_passed={}",
            rep.total_cases_executed, rep.prop01_passed
        ),
        "PROP-02" => {
            if let Some(first) = rep.failures.first() {
                format!(
                    "PROP-02: {:?} in {:?} (seed={}, shrink_steps={}): expected {}, observed {}",
                    first.rule_id,
                    first.family,
                    first.seed,
                    first.shrink_steps,
                    first.expected,
                    first.observed
                )
            } else {
                format!(
                    "PROP-02: total_failures={} any_vacuous={}",
                    rep.total_failures, rep.any_vacuous
                )
            }
        }
        "PROP-03" if rep.prop03_not_evaluated || rep.any_vacuous => {
            "vacuous_generator: executed_cases=0".to_string()
        }
        _ => format!(
            "{cid}: total_failures={}, any_vacuous={}",
            rep.total_failures, rep.any_vacuous
        ),
    }
}

/// Evaluate `ControlCatalog::current()` for a property-based contract invariant run.
///
/// Carrier-projection-only controls are explicitly excluded (`NotApplicable`);
/// missing `report` omits `"property_invariants_verification"` so `PROP-01..03`
/// become `NotEvaluated` and force `PublicationStatus::Blocked`, while vacuous
/// family coverage (`any_vacuous` / `prop03_not_evaluated`) marks `PROP-03` as
/// `NotEvaluated` (`vacuous_generator: executed_cases=0`) and blocks publication.
pub(crate) fn evaluate_property_controls(
    report: Option<&PropertyVerificationReport>,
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
            "PROP-01" | "PROP-02" | "PROP-03" => {}
            "CTL-03" => {
                let out = if numerical_policy_frozen
                    && report.is_some_and(PropertyVerificationReport::all_passed)
                {
                    Out::Passed
                } else {
                    Out::Failed {
                        reason: "PROP verification failed or missing evidence".into(),
                    }
                };
                checks.insert("CTL-03".into(), Inp::Evaluate(out));
            }
            other => {
                checks.insert(
                    other.to_string(),
                    Inp::Exclude {
                        reason: "carrier_projection_only (not applicable to verify-property)"
                            .to_string(),
                    },
                );
            }
        }
    }

    if let Some(rep) = report {
        evidence.insert(PROPERTY_INVARIANTS_EVIDENCE_KEY);
        checks.insert(
            "PROP-01".into(),
            Inp::Evaluate(if rep.prop01_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: prop_failure_reason("PROP-01", rep),
                }
            }),
        );
        checks.insert(
            "PROP-02".into(),
            Inp::Evaluate(if rep.prop02_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: prop_failure_reason("PROP-02", rep),
                }
            }),
        );
        let prop03_out = if rep.prop03_not_evaluated || rep.any_vacuous {
            Out::NotEvaluated {
                reason: "vacuous_generator: executed_cases=0".to_string(),
            }
        } else if rep.prop03_passed {
            Out::Passed
        } else {
            Out::Failed {
                reason: prop_failure_reason("PROP-03", rep),
            }
        };
        checks.insert("PROP-03".into(), Inp::Evaluate(prop03_out));
    }

    let control_report = catalog.evaluate(&checks, &evidence);
    let result_quality = if report.is_some_and(PropertyVerificationReport::all_passed) {
        ResultQuality::Completed
    } else {
        ResultQuality::Failed
    };
    let pub_status = derive_publication_status(result_quality, &control_report, None);
    (result_quality, pub_status, control_report)
}

pub(crate) fn run_verify_property(
    seed: u64,
    cases_per_family: usize,
    regressions_dir: PathBuf,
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
                    eprintln!("verify-property: failed reading {}: {e}", path.display());
                    return ExitCode::from(1);
                }
            };
            match base_policy.apply_toml_override(&toml_str, None) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("verify-property: invalid numerical policy override: {e}");
                    return ExitCode::from(1);
                }
            }
        }
        None => base_policy,
    };

    let cfg = PropertyRunConfig {
        seed,
        cases_per_family,
        regressions_dir: Some(regressions_dir.clone()),
        fault_injection: PropertyFaultInjection::None,
    };

    let (prop_report, exec_error) = match run_property_verification_suite(&cfg, &policy) {
        Ok(rep) => (Some(rep), None),
        Err(err) => (None, Some(err)),
    };

    let (result_quality, pub_status, control_report) =
        evaluate_property_controls(prop_report.as_ref(), true);
    let effective_run_id = run_id.unwrap_or_else(|| format!("prop-{}", uuid::Uuid::new_v4()));

    let mut manifest = RunManifest::new_completed(
        effective_run_id.clone(),
        Utc::now().date_naive(),
        regressions_dir.to_string_lossy().into_owned(),
    );
    let all_ok = pub_status == PublicationStatus::Eligible
        && prop_report
            .as_ref()
            .is_some_and(PropertyVerificationReport::all_passed);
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
    manifest.property_verification = prop_report.clone();

    if let Err(e) = write_manifest(&manifest, &output_dir) {
        eprintln!("verify-property: failed writing manifest: {e}");
        return ExitCode::from(2);
    }
    let manifest_path = output_dir
        .join("runs")
        .join(format!("{effective_run_id}.json"));

    let summary = match prop_report.as_ref() {
        Some(rep) => serde_json::json!({
            "run_id": effective_run_id,
            "manifest_path": manifest_path,
            "seed": rep.seed,
            "generator_version": rep.generator_version,
            "cases_per_family": rep.cases_per_family,
            "total_cases_executed": rep.total_cases_executed,
            "total_regressions_executed": rep.total_regressions_executed,
            "total_failures": rep.total_failures,
            "any_vacuous": rep.any_vacuous,
            "prop01_passed": rep.prop01_passed,
            "prop02_passed": rep.prop02_passed,
            "prop03_passed": rep.prop03_passed,
            "prop03_not_evaluated": rep.prop03_not_evaluated,
            "result_quality": result_quality,
            "publication_status": pub_status,
        }),
        None => serde_json::json!({
            "run_id": effective_run_id,
            "manifest_path": manifest_path,
            "seed": seed,
            "generator_version": PROPERTY_GENERATOR_VERSION,
            "cases_per_family": cases_per_family,
            "total_cases_executed": 0,
            "total_regressions_executed": 0,
            "total_failures": 0,
            "any_vacuous": true,
            "prop01_passed": false,
            "prop02_passed": false,
            "prop03_passed": false,
            "prop03_not_evaluated": true,
            "result_quality": result_quality,
            "publication_status": pub_status,
            "error": exec_error,
        }),
    };
    match serde_json::to_string(&summary) {
        Ok(line) => println!("{line}"),
        Err(e) => {
            eprintln!("verify-property: failed serializing summary: {e}");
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
    use actuarial_math::common::property_invariants::{PropertyFamily, PropertyRuleId};

    #[test]
    fn missing_property_evidence_forces_not_evaluated_and_blocked() {
        let (_rq, pub_status, report) = evaluate_property_controls(None, true);
        assert_eq!(pub_status, PublicationStatus::Blocked);
        assert_eq!(report.summary.not_evaluated_required_count, 3);
        for cid in ["PROP-01", "PROP-02", "PROP-03"] {
            let eval = report
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .expect(cid);
            assert!(matches!(eval.outcome, Out::NotEvaluated { .. }));
        }
    }

    #[test]
    fn vacuous_generator_forces_prop03_not_evaluated_and_blocked() {
        let policy = NumericalPolicy::default_policy();
        let cfg = PropertyRunConfig {
            seed: 42,
            cases_per_family: 4,
            regressions_dir: None,
            fault_injection: PropertyFaultInjection::VacuousFamily(PropertyFamily::TermLife),
        };
        let rep = run_property_verification_suite(&cfg, &policy).expect("vacuous suite");
        assert!(rep.any_vacuous && rep.prop03_not_evaluated);

        let (_rq, pub_status, ctrl_rep) = evaluate_property_controls(Some(&rep), true);
        assert_eq!(pub_status, PublicationStatus::Blocked);
        let prop03 = ctrl_rep
            .evaluations
            .iter()
            .find(|e| e.control_id == "PROP-03")
            .expect("PROP-03");
        assert!(matches!(
            &prop03.outcome,
            Out::NotEvaluated { reason } if reason.contains("vacuous_generator")
        ));
    }

    #[test]
    fn injected_prop_r3_and_r4_failures_block_with_shrunk_reproducers() {
        let policy = NumericalPolicy::default_policy();
        for (fault, expected_rule) in [
            (
                PropertyFaultInjection::SecondDecrement,
                PropertyRuleId::PropR3ExclusiveExits,
            ),
            (
                PropertyFaultInjection::ExcessLoan,
                PropertyRuleId::PropR4LoanConstraints,
            ),
        ] {
            let cfg = PropertyRunConfig {
                seed: 77,
                cases_per_family: 4,
                regressions_dir: None,
                fault_injection: fault,
            };
            let rep = run_property_verification_suite(&cfg, &policy).expect("fault suite");
            assert!(
                rep.failures.iter().any(|f| f.rule_id == expected_rule),
                "missing {expected_rule:?}"
            );
            let (_rq, pub_status, ctrl_rep) = evaluate_property_controls(Some(&rep), true);
            assert_eq!(pub_status, PublicationStatus::Blocked);
            let prop02 = ctrl_rep
                .evaluations
                .iter()
                .find(|e| e.control_id == "PROP-02")
                .expect("PROP-02");
            assert!(matches!(prop02.outcome, Out::Failed { .. }));
        }
    }
}
