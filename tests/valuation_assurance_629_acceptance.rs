//! Final `#629` end-to-end valuation assurance acceptance test.
//!
//! Exercises every requirement under `#629` ("Delivery and verification")
//! against the compiled `rips-engine` binary:
//! 1. Clean valuation (`ControlCatalog v2026.12.19`, `61` controls) + `#646` replay verification + `export-assurance`.
//! 2. Preflight refusal on an unsupported assumption bundle (`pricing_2025Q1`, `ASM-02`).
//! 3. Preflight refusal on a duplicate AIRG `Scenario` ID before projection starts.
//! 4. Blocked incomplete run with a missing policy reserve (`RSV-02`), 7-axis traceable exception lookup, and `#314` replay reference.
//! 5. Corrected rerun + append-only corrective linkage without mutating the blocked original manifest.
//! 6. Independently reviewed multi-worker control benchmark and release report (`verify-operations`, `OPS-01..03`).
//! 7. `rips-engine inspect` parity surfacing `v2026.12.19`, `assurance_summary`, and `operations_governance` with zero sidecar warnings.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use actuarial_math::common::{
    ControlCatalog, ControlCheckInput, ControlOutcome, EvidenceBag, NumericalPolicy,
    PublicationStatus, ReserveCoverageException, ReserveCoverageExceptionKind,
    ReserveCoverageVerificationReport, ResultQuality, RunManifest, evaluate_cohort_bias,
    write_manifest,
};
use chrono::NaiveDate;

fn engine_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rips-engine"))
}

fn run_cli_json(bin: &Path, args: &[&str]) -> (bool, serde_json::Value, String, String) {
    let out = Command::new(bin).args(args).output().expect("spawn binary");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let line = stdout
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_else(|| {
            panic!(
                "empty stdout for {:?} (status={:?}); stderr={stderr}",
                args,
                out.status.code()
            )
        });
    let json = serde_json::from_str(line)
        .unwrap_or_else(|e| panic!("invalid JSON line '{line}' for {:?}: {e}", args));
    (out.status.success(), json, stdout, stderr)
}

fn write_csv_and_cfg(
    dir: &Path,
    cfg_name: &str,
    csv_path: &Path,
    extra_bundle: Option<&str>,
) -> PathBuf {
    let mut cfg = serde_json::json!({
        "projection_date": "2026-01-01",
        "contract_file": csv_path.to_str().unwrap(),
        "projection_months": 3,
        "products": ["ul_standard"],
        "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
    });
    if let Some(bundle) = extra_bundle {
        cfg["outer_loop_assumption_bundle"] = serde_json::json!(bundle);
    }
    let path = dir.join(cfg_name);
    std::fs::write(&path, cfg.to_string()).unwrap();
    path
}

#[test]
fn valuation_assurance_629_final_acceptance_end_to_end() {
    let bin = engine_binary();
    let tmp = tempfile::TempDir::new().unwrap();
    let out_dir = tmp.path().join("out");
    let runs_dir = out_dir.join("runs");
    let data_s = common::synthetic_data_dir().to_str().unwrap().to_string();
    let out_s = out_dir.to_str().unwrap();

    let csv_path = tmp.path().join("contracts.csv");
    std::fs::write(
        &csv_path,
        "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n\
         301,ul_standard,35,M,NS,100000,2400,2026-01-01\n",
    )
    .unwrap();
    let clean_cfg = write_csv_and_cfg(tmp.path(), "clean_cfg.json", &csv_path, None);

    // 1. Clean baseline valuation -> v2026.12.19 (61 controls), replay verify-run, export-assurance.
    let (clean_ok, clean_evt, _, _) = run_cli_json(
        &bin,
        &[
            "run",
            "--config",
            clean_cfg.to_str().unwrap(),
            "--data-dir",
            &data_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ],
    );
    assert!(clean_ok, "clean run failed: {clean_evt}");
    let clean_id = clean_evt["run_id"].as_str().unwrap().to_string();
    let clean_man: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(runs_dir.join(format!("{clean_id}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(clean_man["control_report"]["catalog_version"], "2026.12.19");
    assert_eq!(clean_man["control_report"]["summary"]["total_due"], 61);
    assert_eq!(clean_man["result_quality"], "completed");
    assert_eq!(clean_man["publication_status"], "eligible");

    let (rep_ok, rep_js, _, _) = run_cli_json(
        &bin,
        &[
            "verify-run",
            "--run-id",
            &clean_id,
            "--output-dir",
            out_s,
            "--verify-run-id",
            "verify-629-clean",
        ],
    );
    assert!(rep_ok, "verify-run failed: {rep_js}");
    assert_eq!(rep_js["outcome"], "exact_reproduction");

    let (aud_clean_ok, aud_clean_js, _, _) = run_cli_json(
        &bin,
        &[
            "export-assurance",
            "--run-id",
            &clean_id,
            "--output-dir",
            out_s,
            "--assurance-id",
            "aud-629-clean",
        ],
    );
    assert!(
        aud_clean_ok,
        "clean export-assurance failed: {aud_clean_js}"
    );
    assert_eq!(aud_clean_js["publication_status"], "eligible");
    assert_eq!(aud_clean_js["checks_count"], 61);
    assert_eq!(aud_clean_js["total_exception_count"], 0);

    // 2. Unsupported assumption bundle fails strict preflight before month 0.
    let unsup_cfg = write_csv_and_cfg(
        tmp.path(),
        "unsup_cfg.json",
        &csv_path,
        Some("pricing_2025Q1"),
    );
    let unsup_out = Command::new(&bin)
        .args([
            "run",
            "--config",
            unsup_cfg.to_str().unwrap(),
            "--data-dir",
            &data_s,
            "--output-dir",
            out_s,
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert_eq!(unsup_out.status.code(), Some(1));
    let unsup_stdout = String::from_utf8_lossy(&unsup_out.stdout);
    assert!(
        unsup_stdout.contains("assumption coverage gap (ASM-02)"),
        "expected ASM-02 preflight refusal, got: {unsup_stdout}"
    );
    assert!(unsup_stdout.contains("behavior.lapse.shock"));

    // 3. Duplicate AIRG Scenario ID fails preflight before running scenarios.
    let dup_scen_dir = tmp.path().join("dup_airg");
    std::fs::create_dir_all(&dup_scen_dir).unwrap();
    let dup_csv = "Scenario,Period1,Period2,Period3,Period4\n\
                   1,0.04,0.04,0.04,0.04\n\
                   1,0.05,0.05,0.05,0.05\n";
    std::fs::write(dup_scen_dir.join("UST_3m.csv"), dup_csv).unwrap();
    std::fs::write(dup_scen_dir.join("UST_10y.csv"), dup_csv).unwrap();
    let dup_out = Command::new(&bin)
        .args([
            "run-scenarios",
            "--config",
            clean_cfg.to_str().unwrap(),
            "--scenario-dir",
            dup_scen_dir.to_str().unwrap(),
            "--data-dir",
            &data_s,
            "--output-dir",
            out_s,
        ])
        .output()
        .unwrap();
    assert!(!dup_out.status.success());
    let dup_stdout = String::from_utf8_lossy(&dup_out.stdout);
    let dup_stderr = String::from_utf8_lossy(&dup_out.stderr);
    assert!(
        dup_stdout.contains("Duplicate scenario ID '1'")
            || dup_stderr.contains("Duplicate scenario ID '1'"),
        "expected duplicate scenario refusal; stdout={dup_stdout} stderr={dup_stderr}"
    );

    // 4. Missing reserve -> blocked incomplete manifest, filtered traceable exception & replay ref.
    let catalog = ControlCatalog::current();
    let mut evidence = EvidenceBag::new();
    let mut inputs = BTreeMap::new();
    for def in &catalog.controls {
        for k in &def.required_evidence {
            evidence.insert(k.clone());
        }
        let inp = if def.control_id == "RSV-02" {
            ControlCheckInput::Evaluate(ControlOutcome::Failed {
                reason: "policy 301 missing statutory reserve in month 3".into(),
            })
        } else {
            ControlCheckInput::Evaluate(ControlOutcome::Passed)
        };
        inputs.insert(def.control_id.clone(), inp);
    }
    let mut fail_man = RunManifest::new_completed(
        "run-629-missing-rsv".into(),
        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        data_s.clone(),
    );
    fail_man.result_quality = Some(ResultQuality::Incomplete);
    fail_man.publication_status = Some(PublicationStatus::Blocked);
    fail_man.control_report = Some(catalog.evaluate(&inputs, &evidence));
    fail_man.reserve_coverage_verification = Some(ReserveCoverageVerificationReport {
        numerical_policy_hash: NumericalPolicy::default_policy().policy_hash,
        expected_units_checked: 12,
        produced_observations_checked: 11,
        block_bridges_checked: 1,
        basis_scopes: Vec::new(),
        cohort_bias: evaluate_cohort_bias("reserve_coverage", &[], None),
        first_differing_event: None,
        total_exception_count: 1,
        exceptions_truncated: false,
        exception_counts_by_kind: BTreeMap::new(),
        exceptions: vec![ReserveCoverageException {
            scenario_id: 0,
            block_id: "UL_STD".into(),
            month: 3,
            policy_id: "301".into(),
            basis: "statutory".into(),
            kind: ReserveCoverageExceptionKind::MissingPolicyReserve,
            expected: Some(9_250.0),
            actual: Some(0.0),
            abs_diff: Some(9_250.0),
            reason: "missing policy 301 statutory reserve in month 3".into(),
        }],
        rsv01_passed: true,
        rsv02_passed: false,
        rsv03_passed: false,
    });
    write_manifest(&fail_man, &out_dir).unwrap();
    let fail_bytes_before = std::fs::read(runs_dir.join("run-629-missing-rsv.json")).unwrap();

    let (fail_aud_ok, fail_aud_js, _, _) = run_cli_json(
        &bin,
        &[
            "export-assurance",
            "--run-id",
            "run-629-missing-rsv",
            "--output-dir",
            out_s,
            "--assurance-id",
            "aud-629-missing-rsv",
            "--filter-control",
            "RSV-02",
            "--filter-contract",
            "301",
            "--filter-basis",
            "statutory",
            "--filter-period",
            "3",
        ],
    );
    assert!(!fail_aud_ok);
    assert_eq!(fail_aud_js["publication_status"], "blocked");
    assert_eq!(fail_aud_js["checks_count"], 61);
    assert_eq!(fail_aud_js["affected_policy_count"], 1);
    assert_eq!(fail_aud_js["filtered_exception_count"], 1);
    assert_eq!(fail_aud_js["filtered_exceptions"][0]["policy_id"], "301");
    assert_eq!(fail_aud_js["filtered_exceptions"][0]["period_month"], 3);
    assert!(
        !fail_aud_js["filtered_exceptions"][0]["replay_reference"]
            .as_str()
            .unwrap()
            .is_empty()
    );

    // 5. Corrected clean rerun + append-only corrective link preserving immutable original manifest.
    let (corr_ok, corr_evt, _, _) = run_cli_json(
        &bin,
        &[
            "run",
            "--config",
            clean_cfg.to_str().unwrap(),
            "--data-dir",
            &data_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ],
    );
    assert!(corr_ok, "corrected run failed: {corr_evt}");
    let corrected_id = corr_evt["run_id"].as_str().unwrap().to_string();

    let (link_ok, link_js, _, _) = run_cli_json(
        &bin,
        &[
            "export-assurance",
            "--run-id",
            &corrected_id,
            "--output-dir",
            out_s,
            "--assurance-id",
            "aud-629-corrected",
            "--link-original-run-id",
            "run-629-missing-rsv",
            "--rationale",
            "restored missing policy 301 statutory reserve and reran",
        ],
    );
    assert!(link_ok, "linked corrective export failed: {link_js}");
    assert_eq!(link_js["publication_status"], "eligible");
    assert_eq!(link_js["corrective_links_count"], 1);
    assert_eq!(
        std::fs::read(runs_dir.join("run-629-missing-rsv.json")).unwrap(),
        fail_bytes_before
    );

    // 6. Independently reviewed multi-worker control benchmark & release report (`OPS-01..03`).
    let (ops_ok, ops_js, _, _) = run_cli_json(
        &bin,
        &[
            "verify-operations",
            "--ops-id",
            "ops-629-release",
            "--output-dir",
            out_s,
            "--worker-counts",
            "1,4",
            "--sample-size",
            "4",
            "--release-id",
            "rel-2026.12-final",
            "--reviewer-role",
            "independent_model_validation",
            "--reviewer-actor",
            "validator@carrier.example",
            "--release-disposition",
            "approved",
            "--release-rationale",
            "independent review of 61-control valuation assurance and production benchmarks",
        ],
    );
    assert!(ops_ok, "verify-operations failed: {ops_js}");
    assert_eq!(ops_js["publication_status"], "eligible");
    assert_eq!(ops_js["ops01_passed"], true);
    assert_eq!(ops_js["ops02_passed"], true);
    assert_eq!(ops_js["ops03_passed"], true);
    assert_eq!(ops_js["worker_selection_invariant"], true);
    assert_eq!(ops_js["out_of_sample_exceptions_caught"], 1);
    assert_eq!(ops_js["benchmarks_count"], 2);
    assert_eq!(ops_js["evidence_gaps_count"], 0);

    let ops_man: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(runs_dir.join("ops-629-release.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        ops_man["operations_governance"]["release_report"]["reviewer_role"],
        "independent_model_validation"
    );
    assert_eq!(
        ops_man["operations_governance"]["release_report"]["disposition"],
        "approved"
    );

    // 7. `inspect` surfaces all artifacts cleanly with zero sidecar parse warnings.
    let insp_out = Command::new(&bin)
        .args(["inspect", "--data-dir", &data_s, "--output-dir", out_s])
        .output()
        .unwrap();
    assert!(insp_out.status.success());
    let insp: serde_json::Value = serde_json::from_slice(&insp_out.stdout).unwrap();
    let bad_warn = insp["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| w.as_str())
        .find(|w| w.contains("_assurance") || w.contains("_operations"));
    assert!(
        bad_warn.is_none(),
        "unexpected sidecar warning: {bad_warn:?}"
    );

    let insp_ops = insp["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["run_id"] == "ops-629-release")
        .expect("ops-629-release in inspect");
    assert_eq!(
        insp_ops["operations_governance"]["report_digest"],
        ops_js["report_digest"]
    );
}
