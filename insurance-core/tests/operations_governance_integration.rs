//! Integration tests for `#650` multi-worker sample invariance, mandatory
//! out-of-sample inline exception catch, missing release benchmark blocking,
//! lost evidence writes, budget breaches, and atomic `<ops_id>_operations.json`.

use std::fs;

use actuarial_math::common::{
    EvidenceGapKind, ModelReleaseReport, PerformanceBudget, ReviewerDisposition,
};
use insurance_core::{
    OperationsGovernanceRequest, load_operations_artifact, run_operations_governance,
    write_operations_artifact,
};

fn default_budget() -> PerformanceBudget {
    PerformanceBudget {
        max_elapsed_ms: 10_000,
        max_memory_mib: 512.0,
        max_evidence_bytes: 1_048_576,
    }
}

fn approved_release() -> ModelReleaseReport {
    ModelReleaseReport {
        release_id: "rel-2026.12".into(),
        baseline_release_id: Some("rel-2026.11".into()),
        changes: vec!["enable OPS-01..03 tier governance".into()],
        omissions: Vec::new(),
        unresolved_exceptions: Vec::new(),
        reviewer_role: "chief_actuary".into(),
        reviewer_actor: "chief@carrier.example".into(),
        disposition: ReviewerDisposition::Approved,
        reviewed_at_utc: "2026-12-15T19:00:00Z".into(),
        rationale: "multi-worker invariance and production benchmarks verified".into(),
    }
}

#[test]
fn worker_count_invariance_catches_out_of_sample_exception_and_exports_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let report = run_operations_governance(OperationsGovernanceRequest {
        ops_id: "ops-clean-release".into(),
        seed: 20261215,
        worker_counts: vec![1, 4],
        sample_size: 4,
        small_policy_count: 30,
        production_policy_count: 1500,
        require_release_review: true,
        include_production_benchmark: true,
        simulate_lost_evidence_write: false,
        inject_out_of_sample_exception: true,
        small_budget: default_budget(),
        production_budget: default_budget(),
        release_report: Some(approved_release()),
    })
    .expect("run operations governance");

    assert!(report.all_passed(), "detail={}", report.detail);
    assert!(report.worker_selection_invariant);
    assert_eq!(report.worker_counts_verified, vec![1, 4]);
    assert_eq!(report.sample_plan.selected_ids.len(), 4);
    assert_eq!(report.retention.total_exception_count, 1);
    assert_eq!(report.retention.out_of_sample_exceptions_caught, 1);
    assert_eq!(report.retention.preserved_exception_ids.len(), 1);
    assert_eq!(report.benchmarks.len(), 2);

    let path = write_operations_artifact(tmp.path(), "ops-clean-release", &report).unwrap();
    let reloaded = load_operations_artifact(tmp.path(), "ops-clean-release").unwrap();
    assert_eq!(reloaded, report);

    // Tampering fails report_digest check; path traversal refused.
    let raw = fs::read_to_string(&path)
        .unwrap()
        .replace("ops-clean-release", "tampered-id");
    fs::write(&path, raw).unwrap();
    assert!(load_operations_artifact(tmp.path(), "ops-clean-release").is_err());
    assert!(load_operations_artifact(tmp.path(), "../escape").is_err());
}

#[test]
fn missing_release_benchmark_and_lost_write_or_budget_exceeded_block_review() {
    let missing_bench = run_operations_governance(OperationsGovernanceRequest {
        ops_id: "ops-missing-bench".into(),
        seed: 99,
        worker_counts: vec![1, 2],
        sample_size: 4,
        small_policy_count: 25,
        production_policy_count: 500,
        require_release_review: true,
        include_production_benchmark: false,
        simulate_lost_evidence_write: false,
        inject_out_of_sample_exception: false,
        small_budget: default_budget(),
        production_budget: default_budget(),
        release_report: Some(approved_release()),
    })
    .unwrap();
    assert!(missing_bench.ops01_passed);
    assert!(missing_bench.ops02_passed);
    assert!(!missing_bench.ops03_passed);
    assert!(missing_bench.detail.contains("ProductionScale"));

    let tight_budget = PerformanceBudget {
        max_elapsed_ms: 10_000,
        max_memory_mib: 512.0,
        max_evidence_bytes: 1,
    };
    let lost_and_over = run_operations_governance(OperationsGovernanceRequest {
        ops_id: "ops-lost-write".into(),
        seed: 99,
        worker_counts: vec![1, 4],
        sample_size: 4,
        small_policy_count: 25,
        production_policy_count: 500,
        require_release_review: true,
        include_production_benchmark: true,
        simulate_lost_evidence_write: true,
        inject_out_of_sample_exception: true,
        small_budget: tight_budget,
        production_budget: default_budget(),
        release_report: Some(approved_release()),
    })
    .unwrap();
    assert!(!lost_and_over.ops02_passed);
    assert!(!lost_and_over.ops03_passed);
    assert_eq!(lost_and_over.retention.evidence_gaps.len(), 1);
    assert_eq!(
        lost_and_over.retention.evidence_gaps[0].kind,
        EvidenceGapKind::StorageWriteFailure
    );
    assert!(
        lost_and_over.retention.evidence_gaps[0].retained_count
            < lost_and_over.retention.evidence_gaps[0].expected_count
    );
    assert!(lost_and_over.benchmarks[0].budget_exceeded);
}
