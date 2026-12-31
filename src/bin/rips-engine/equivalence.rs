//! Standalone CLI runner (`rips-engine verify-equivalence`) for `#643` EQV-01..03.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use actuarial_math::common::{
    ControlCatalog, ControlCheckInput as Inp, ControlEvaluationReport, ControlOutcome as Out,
    EQUIVALENCE_COHORT_ID, EQUIVALENCE_EVIDENCE_KEY, EvidenceBag, ExecutionEquivalenceReport,
    NumericalPolicy, PublicationStatus, ResultQuality, RunManifest, derive_publication_status,
    evaluate_cohort_bias, write_manifest,
};
use chrono::Utc;
use insurance_core::equivalence_runner::run_default_equivalence_suite;

use crate::build_info::{BuildInfo, BuildInfoExt};
use crate::engine_cache::EngineCache;

fn eqv_failure_reason(cid: &str, rep: &ExecutionEquivalenceReport) -> String {
    match cid {
        "EQV-01" if !rep.integrity_errors.is_empty() => {
            format!("EQV-01: {}", rep.integrity_errors.join("; "))
        }
        "EQV-02" => {
            let failing: Vec<String> = rep
                .comparisons
                .iter()
                .filter(|c| !c.coverage.exact_bijection)
                .take(3)
                .map(|c| format!("{}: {}", c.candidate_route_id, c.failure_reasons.join(", ")))
                .collect();
            if failing.is_empty() {
                format!("EQV-02: integrity_errors={}", rep.integrity_errors.len())
            } else {
                format!("EQV-02: {}", failing.join("; "))
            }
        }
        "EQV-03" => {
            let failing: Vec<String> = rep
                .comparisons
                .iter()
                .filter(|c| !c.passed || c.fallback_refused)
                .take(3)
                .map(|c| format!("{}: {}", c.candidate_route_id, c.failure_reasons.join(", ")))
                .collect();
            if !failing.is_empty() {
                format!("EQV-03: {}", failing.join("; "))
            } else if rep.cohort_bias.materiality_breached {
                format!(
                    "EQV-03: cohort materiality breached ({})",
                    rep.cohort_bias.breach_reasons.join("; ")
                )
            } else {
                format!("EQV-03: integrity_errors={}", rep.integrity_errors.len())
            }
        }
        _ => format!("{cid}: integrity_errors={}", rep.integrity_errors.len()),
    }
}

/// Evaluate `ControlCatalog::current()` for an execution-equivalence verification run.
///
/// Carrier-projection-only controls are explicitly excluded (`NotApplicable`);
/// missing `report` omits `"execution_equivalence_verification"` and `"scenario_coverage_ledger"`
/// so `EQV-01`, `EQV-02`, and `EQV-03` become `NotEvaluated` and force `PublicationStatus::Blocked`.
pub(crate) fn evaluate_equivalence_controls(
    report: Option<&ExecutionEquivalenceReport>,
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
            "EQV-01" | "EQV-02" | "EQV-03" => {}
            "CTL-03" => {
                let out = if numerical_policy_frozen
                    && report.is_some_and(ExecutionEquivalenceReport::all_passed)
                {
                    Out::Passed
                } else {
                    Out::Failed {
                        reason: "EQV verification failed or missing evidence".into(),
                    }
                };
                checks.insert("CTL-03".into(), Inp::Evaluate(out));
            }
            other => {
                checks.insert(
                    other.to_string(),
                    Inp::Exclude {
                        reason: "carrier_projection_only (not applicable to verify-equivalence)"
                            .to_string(),
                    },
                );
            }
        }
    }

    if let Some(rep) = report {
        evidence.insert(EQUIVALENCE_EVIDENCE_KEY);
        evidence.insert("scenario_coverage_ledger");
        for (cid, passed) in [
            ("EQV-01", rep.eqv01_passed),
            ("EQV-02", rep.eqv02_passed),
            ("EQV-03", rep.eqv03_passed),
        ] {
            let out = if passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: eqv_failure_reason(cid, rep),
                }
            };
            checks.insert(cid.into(), Inp::Evaluate(out));
        }
    }

    let control_report = catalog.evaluate(&checks, &evidence);
    let result_quality = if report.is_some_and(ExecutionEquivalenceReport::all_passed) {
        ResultQuality::Completed
    } else {
        ResultQuality::Failed
    };
    let pub_status = derive_publication_status(result_quality, &control_report, None);
    (result_quality, pub_status, control_report)
}

fn failed_equivalence_report(
    policy_hash: String,
    integrity_errors: Vec<String>,
) -> ExecutionEquivalenceReport {
    ExecutionEquivalenceReport {
        numerical_policy_hash: policy_hash,
        routes: Vec::new(),
        comparisons: Vec::new(),
        cohort_bias: evaluate_cohort_bias(EQUIVALENCE_COHORT_ID, &[], None),
        coverage_gaps: Vec::new(),
        first_divergence: None,
        integrity_errors,
        eqv01_passed: false,
        eqv02_passed: false,
        eqv03_passed: false,
    }
}

/// Verify that a cold load followed by a warm load from `EngineCache` yields identical
/// static assets and manifest input digests.
fn verify_engine_cache_cold_vs_warm(data_dir: &Path) -> Result<bool, String> {
    if !data_dir.is_dir() {
        return Err(format!(
            "cold/warm EngineCache check: data directory does not exist: {}",
            data_dir.display()
        ));
    }

    let mut cache = EngineCache::new();
    let cold = cache.get_or_load(data_dir).map_err(|e| {
        format!(
            "cold EngineCache load failed for {}: {e}",
            data_dir.display()
        )
    })?;
    if cold.cache_hit {
        return Err("expected first EngineCache load to be a cold miss".to_string());
    }

    let warm = cache.get_or_load(data_dir).map_err(|e| {
        format!(
            "warm EngineCache load failed for {}: {e}",
            data_dir.display()
        )
    })?;
    if !warm.cache_hit {
        return Err("expected second EngineCache load to be a warm cache hit".to_string());
    }

    if !Arc::ptr_eq(&cold.registry, &warm.registry)
        || !Arc::ptr_eq(&cold.assumption_registry, &warm.assumption_registry)
        || !Arc::ptr_eq(&cold.method_library, &warm.method_library)
    {
        return Err("warm EngineCache returned distinct shared asset instances".to_string());
    }

    match (&cold.manifest_inputs, &warm.manifest_inputs) {
        (Ok(c), Ok(w)) => {
            if c.product_hashes != w.product_hashes
                || c.assumption_hashes != w.assumption_hashes
                || c.rate_table_hashes != w.rate_table_hashes
                || c.lineage_fingerprints != w.lineage_fingerprints
            {
                return Err("cold vs. warm EngineCache ManifestInputs hashes diverged".to_string());
            }
        }
        (Err(ce), Err(we)) if ce == we => {}
        (Err(ce), _) | (_, Err(ce)) => {
            return Err(format!(
                "cold vs. warm EngineCache manifest input verification failed: {ce}"
            ));
        }
    }

    Ok(true)
}

pub(crate) fn run_verify_equivalence(
    numerical_policy_file: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    output_dir: PathBuf,
    run_id: Option<String>,
) -> ExitCode {
    let base_policy = NumericalPolicy::default_policy();
    let policy = match numerical_policy_file {
        Some(ref path) => {
            let toml_str = match std::fs::read_to_string(path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("verify-equivalence: failed reading {}: {e}", path.display());
                    return ExitCode::from(1);
                }
            };
            match base_policy.apply_toml_override(&toml_str, None) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("verify-equivalence: invalid numerical policy override: {e}");
                    return ExitCode::from(1);
                }
            }
        }
        None => base_policy,
    };

    let mut eqv_report = match run_default_equivalence_suite(&policy) {
        Ok(rep) => rep,
        Err(err) => failed_equivalence_report(policy.policy_hash.clone(), vec![err]),
    };

    let cache_verified = match data_dir.as_deref() {
        Some(dir) => match verify_engine_cache_cold_vs_warm(dir) {
            Ok(ok) => Some(ok),
            Err(err) => {
                eqv_report.integrity_errors.push(err);
                eqv_report.eqv01_passed = false;
                eqv_report.eqv03_passed = false;
                Some(false)
            }
        },
        None => None,
    };

    let (result_quality, pub_status, control_report) =
        evaluate_equivalence_controls(Some(&eqv_report), true);
    let effective_run_id = run_id.unwrap_or_else(|| format!("eqv-{}", uuid::Uuid::new_v4()));
    let scenario_label = data_dir
        .as_ref()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_else(|| "execution_equivalence_default_suite".to_string());

    let mut manifest = RunManifest::new_completed(
        effective_run_id.clone(),
        Utc::now().date_naive(),
        scenario_label,
    );
    manifest.status = if pub_status == PublicationStatus::Eligible && eqv_report.all_passed() {
        "completed".to_string()
    } else {
        "failed".to_string()
    };
    manifest.engine_build = Some(BuildInfo::current());
    manifest.numerical_policy = Some(policy);
    manifest.result_quality = Some(result_quality);
    manifest.publication_status = Some(pub_status);
    manifest.control_report = Some(control_report);
    manifest.execution_equivalence = Some(eqv_report.clone());

    if let Err(e) = write_manifest(&manifest, &output_dir) {
        eprintln!("verify-equivalence: failed writing manifest: {e}");
        return ExitCode::from(2);
    }
    let manifest_path = output_dir
        .join("runs")
        .join(format!("{effective_run_id}.json"));

    let summary = serde_json::json!({
        "run_id": effective_run_id,
        "manifest_path": manifest_path,
        "routes_count": eqv_report.routes.len(),
        "comparisons_count": eqv_report.comparisons.len(),
        "coverage_gaps_count": eqv_report.coverage_gaps.len(),
        "has_first_divergence": eqv_report.first_divergence.is_some(),
        "cache_verified": cache_verified,
        "eqv01_passed": eqv_report.eqv01_passed,
        "eqv02_passed": eqv_report.eqv02_passed,
        "eqv03_passed": eqv_report.eqv03_passed,
        "result_quality": result_quality,
        "publication_status": pub_status,
        "integrity_errors": eqv_report.integrity_errors,
    });
    match serde_json::to_string(&summary) {
        Ok(line) => println!("{line}"),
        Err(e) => {
            eprintln!("verify-equivalence: failed serializing summary: {e}");
            return ExitCode::from(2);
        }
    }

    if pub_status == PublicationStatus::Eligible && eqv_report.all_passed() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_equivalence_evidence_forces_not_evaluated_and_blocked() {
        let (_rq, pub_status, report) = evaluate_equivalence_controls(None, true);
        assert_eq!(pub_status, PublicationStatus::Blocked);
        assert_eq!(report.summary.not_evaluated_required_count, 3);
        for cid in ["EQV-01", "EQV-02", "EQV-03"] {
            let eval = report
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .expect(cid);
            assert!(matches!(eval.outcome, Out::NotEvaluated { .. }));
        }
    }
}
