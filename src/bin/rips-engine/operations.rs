//! CLI runner (`rips-engine verify-operations`) for six-tier control scheduling,
//! multi-worker deterministic sample invariance, aggregate success retention with
//! explicit gap honesty, and model release performance budgets (`#650` OPS-01..03).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use actuarial_math::common::{
    ControlCatalog, ControlCheckInput as Inp, ControlEvaluationReport, ControlOutcome as Out,
    EvidenceBag, ModelReleaseReport, NumericalPolicy, OPS_EVIDENCE_KEY, OperationsGovernanceReport,
    PerformanceBudget, PublicationStatus, ResultQuality, ReviewerDisposition, RunManifest,
    derive_publication_status, write_manifest,
};
use chrono::Utc;
use insurance_core::{
    OperationsGovernanceRequest, operations_artifact_rel_path, run_operations_governance,
    write_operations_artifact,
};

use crate::build_info::{BuildInfo, BuildInfoExt};

fn parse_worker_counts(raw: &str) -> Result<Vec<usize>, String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let n: usize = trimmed
            .parse()
            .map_err(|e| format!("invalid worker count '{trimmed}': {e}"))?;
        if n == 0 {
            return Err("worker count must be >= 1".to_string());
        }
        out.push(n);
    }
    if out.is_empty() {
        return Err("at least one worker count is required".to_string());
    }
    Ok(out)
}

fn evaluate_operations_controls(
    report: &OperationsGovernanceReport,
    omit_evidence: bool,
) -> (ResultQuality, PublicationStatus, ControlEvaluationReport) {
    let catalog = ControlCatalog::current();
    let mut evidence = EvidenceBag::new();
    evidence.insert("control_inventory_frozen");
    evidence.insert("numerical_policy_frozen");
    if !omit_evidence {
        evidence.insert(OPS_EVIDENCE_KEY);
    }

    let mut checks = BTreeMap::new();
    for def in &catalog.controls {
        let inp = match def.control_id.as_str() {
            "NUM-01" => Inp::Evaluate(Out::Passed),
            "OPS-01" => Inp::Evaluate(if report.ops01_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: format!("OPS-01 failed: {}", report.detail),
                }
            }),
            "OPS-02" => Inp::Evaluate(if report.ops02_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: format!("OPS-02 failed: {}", report.detail),
                }
            }),
            "OPS-03" => Inp::Evaluate(if report.ops03_passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: format!("OPS-03 failed: {}", report.detail),
                }
            }),
            "CTL-03" => {
                let ok = report.all_passed() && !omit_evidence;
                Inp::Evaluate(if ok {
                    Out::Passed
                } else {
                    Out::Failed {
                        reason: format!("OPS governance failed or omitted: {}", report.detail),
                    }
                })
            }
            _ => Inp::Exclude {
                reason: "carrier_projection_only (not applicable to operations governance)".into(),
            },
        };
        checks.insert(def.control_id.clone(), inp);
    }

    let control_report = catalog.evaluate(&checks, &evidence);
    let rq = if report.all_passed() && !omit_evidence {
        ResultQuality::Completed
    } else {
        ResultQuality::Failed
    };
    let ps = derive_publication_status(rq, &control_report, None);
    (rq, ps, control_report)
}

#[derive(Debug, Clone)]
pub(crate) struct VerifyOperationsCliArgs {
    pub ops_id: Option<String>,
    pub output_dir: PathBuf,
    pub seed: u64,
    pub worker_counts: String,
    pub sample_size: usize,
    pub small_policy_count: usize,
    pub production_policy_count: usize,
    pub skip_release_review: bool,
    pub omit_production_benchmark: bool,
    pub simulate_lost_evidence_write: bool,
    pub no_out_of_sample_exception: bool,
    pub max_elapsed_ms: u64,
    pub max_memory_mib: f64,
    pub max_evidence_bytes: u64,
    pub release_id: String,
    pub reviewer_role: String,
    pub reviewer_actor: String,
    pub release_disposition: String,
    pub release_rationale: String,
    pub omit_operations_evidence: bool,
}

pub(crate) fn run_verify_operations(args: VerifyOperationsCliArgs) -> ExitCode {
    let counts = match parse_worker_counts(&args.worker_counts) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("verify-operations: {e}");
            return ExitCode::from(1);
        }
    };
    let disposition = match ReviewerDisposition::parse_label(&args.release_disposition) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("verify-operations: {e}");
            return ExitCode::from(1);
        }
    };

    let eff_id = args
        .ops_id
        .unwrap_or_else(|| format!("ops-{}", Utc::now().format("%Y%m%dT%H%M%SZ")));
    let require_release_review = !args.skip_release_review;
    let budget = PerformanceBudget {
        max_elapsed_ms: args.max_elapsed_ms,
        max_memory_mib: args.max_memory_mib,
        max_evidence_bytes: args.max_evidence_bytes,
    };
    let release_report = require_release_review.then(|| ModelReleaseReport {
        release_id: args.release_id.clone(),
        baseline_release_id: Some("rel-baseline".to_string()),
        changes: vec!["verify operational control tiers OPS-01..03".to_string()],
        omissions: Vec::new(),
        unresolved_exceptions: Vec::new(),
        reviewer_role: args.reviewer_role.clone(),
        reviewer_actor: args.reviewer_actor.clone(),
        disposition,
        reviewed_at_utc: Utc::now().to_rfc3339(),
        rationale: args.release_rationale.clone(),
    });

    let report = match run_operations_governance(OperationsGovernanceRequest {
        ops_id: eff_id.clone(),
        seed: args.seed,
        worker_counts: counts,
        sample_size: args.sample_size,
        small_policy_count: args.small_policy_count,
        production_policy_count: args.production_policy_count,
        require_release_review,
        include_production_benchmark: !args.omit_production_benchmark,
        simulate_lost_evidence_write: args.simulate_lost_evidence_write,
        inject_out_of_sample_exception: !args.no_out_of_sample_exception,
        small_budget: budget,
        production_budget: budget,
        release_report,
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("verify-operations: {e}");
            return ExitCode::from(1);
        }
    };

    if let Err(e) = write_operations_artifact(&args.output_dir, &eff_id, &report) {
        eprintln!("verify-operations: failed writing operations artifact: {e}");
        return ExitCode::from(2);
    }

    let (rq, ps, control_report) =
        evaluate_operations_controls(&report, args.omit_operations_evidence);
    let mut manifest = RunManifest::new_completed(
        eff_id.clone(),
        Utc::now().date_naive(),
        args.output_dir.to_string_lossy().into_owned(),
    );
    manifest.status = if ps.allows_production_release() && report.all_passed() {
        "completed".to_string()
    } else {
        "failed".to_string()
    };
    manifest.engine_build = Some(BuildInfo::current());
    manifest.numerical_policy = Some(NumericalPolicy::default_policy());
    manifest.result_quality = Some(rq);
    manifest.publication_status = Some(ps);
    manifest.control_report = Some(control_report);
    manifest.operations_governance = Some(report.clone());

    if let Err(e) = write_manifest(&manifest, &args.output_dir) {
        eprintln!("verify-operations: failed writing manifest: {e}");
        return ExitCode::from(2);
    }

    let out_json = serde_json::json!({
        "ops_id": eff_id,
        "publication_status": ps,
        "operations_artifact": operations_artifact_rel_path(&eff_id),
        "ops01_passed": report.ops01_passed,
        "ops02_passed": report.ops02_passed,
        "ops03_passed": report.ops03_passed,
        "worker_counts_verified": report.worker_counts_verified,
        "worker_selection_invariant": report.worker_selection_invariant,
        "selected_sample_count": report.sample_plan.selected_ids.len(),
        "selected_sample_ids": report.sample_plan.selected_ids,
        "out_of_sample_exceptions_caught": report.retention.out_of_sample_exceptions_caught,
        "evidence_gaps_count": report.retention.evidence_gaps.len(),
        "benchmarks_count": report.benchmarks.len(),
        "report_digest": report.report_digest,
        "detail": report.detail,
    });
    match serde_json::to_string(&out_json) {
        Ok(line) => println!("{line}"),
        Err(e) => {
            eprintln!("verify-operations: failed serializing summary: {e}");
            return ExitCode::from(2);
        }
    }

    if ps.allows_production_release() && report.all_passed() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
