//! Integration tests for `#649` disk assurance exception extraction, `#646`
//! evidence-store health probing, append-only corrective rerun linking, and
//! `<id>_assurance.json` persistence/digest verification.

use std::collections::BTreeMap;
use std::fs;

use actuarial_math::common::{
    ArtifactRole, AssuranceExceptionSeverity, AssuranceFilter, BuildInfo,
    CURRENT_CONTROL_CATALOG_VERSION, ControlCatalog, ControlCheckInput, ControlOutcome,
    CorrectiveRerunLink, EvidenceBag, EvidenceStoreKind, ExecutionSettingsRecord,
    NestedScenarioDependencies, NumericalPolicy, OutputSummaryDigest, PublicationStatus,
    ReproducibilityClass, ReserveCoverageException, ReserveCoverageExceptionKind,
    ReserveCoverageVerificationReport, ResultQuality, RetentionTier, RunManifest,
    StoreAvailability, evaluate_cohort_bias, filter_assurance_exceptions, sha256_hex,
    write_manifest,
};
use chrono::NaiveDate;
use insurance_core::{
    DiskAssuranceRequest, ReplayBlobInput, ReplayBlobSource, ReplayBundleInput,
    build_assurance_summary_on_disk, link_corrective_rerun_on_disk, load_assurance_artifact,
    load_corrective_links, replay_bundle_path, run_manifest_path, write_assurance_artifact,
    write_replay_bundle,
};

fn build_info() -> BuildInfo {
    BuildInfo {
        version: "0.1.0".into(),
        git_sha: "0123456789abcdef0123456789abcdef01234567".into(),
        git_short: "01234567".into(),
        git_dirty: false,
        build_timestamp: "2026-12-15T00:00:00Z".into(),
        rustc_version: "rustc 1.94.0".into(),
        rustc_target: "x86_64-unknown-linux-gnu".into(),
        features: vec!["default".into()],
    }
}

fn persist_manifest_with_rsv_exceptions(
    out_dir: &std::path::Path,
    run_id: &str,
    exceptions: Vec<ReserveCoverageException>,
) {
    let catalog = ControlCatalog::current();
    let mut evidence = EvidenceBag::new();
    let mut inputs = BTreeMap::new();
    let has_failures = !exceptions.is_empty();
    for def in &catalog.controls {
        for req in &def.required_evidence {
            evidence.insert(req.clone());
        }
        let inp = if def.control_id == "RSV-02" && has_failures {
            ControlCheckInput::Evaluate(ControlOutcome::Failed {
                reason: format!("{} missing policy reserves", exceptions.len()),
            })
        } else {
            ControlCheckInput::Evaluate(ControlOutcome::Passed)
        };
        inputs.insert(def.control_id.clone(), inp);
    }

    let report = catalog.evaluate(&inputs, &evidence);
    let rq = if has_failures {
        ResultQuality::Incomplete
    } else {
        ResultQuality::Completed
    };
    let ps = if has_failures {
        PublicationStatus::Blocked
    } else {
        PublicationStatus::Eligible
    };

    let mut manifest = RunManifest::new_completed(
        run_id.to_string(),
        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        "data".to_string(),
    );
    manifest.engine_build = Some(build_info());
    manifest.numerical_policy = Some(NumericalPolicy::default_policy());
    manifest.result_quality = Some(rq);
    manifest.publication_status = Some(ps);
    manifest.control_report = Some(report);

    let rsv_report = ReserveCoverageVerificationReport {
        numerical_policy_hash: NumericalPolicy::default_policy().policy_hash,
        expected_units_checked: 20,
        produced_observations_checked: if has_failures { 18 } else { 20 },
        block_bridges_checked: 2,
        basis_scopes: Vec::new(),
        cohort_bias: evaluate_cohort_bias("reserve_coverage", &[], None),
        first_differing_event: exceptions.first().cloned(),
        total_exception_count: exceptions.len(),
        exceptions_truncated: false,
        exception_counts_by_kind: BTreeMap::new(),
        exceptions,
        rsv01_passed: true,
        rsv02_passed: !has_failures,
        rsv03_passed: !has_failures,
    };
    manifest.reserve_coverage_verification = Some(rsv_report);

    let policy = NumericalPolicy::default_policy();
    let (_bundle, prov) = write_replay_bundle(
        out_dir,
        ReplayBundleInput {
            run_id: run_id.into(),
            created_at_utc: "2026-12-15T12:00:00Z".into(),
            engine_build: build_info(),
            raw_run_config_json: r#"{"projection_date":"2026-01-01"}"#.into(),
            execution_settings: ExecutionSettingsRecord {
                settings_version: None,
                run_mode: "projection".into(),
                parallel: false,
                asset_model: "bond_portfolio".into(),
                inner_loop_frequency: Some("annual".into()),
                inner_loop_bases: vec!["statutory".into()],
                monthly_until: None,
                use_gpu_requested: Some(false),
                gpu_attached: false,
                gpu_backend: None,
                gpu_device: None,
                full_mechanics_horizon_months: None,
                remote_workers: None,
                cte_aggregation_grouping: Some("block".into()),
                reconciliation_mode: None,
                decrement_mode: None,
                krd_method: None,
                scenario_credit_spread: None,
                gpu_routing: None,
                fallback_counts: BTreeMap::new(),
                control_catalog_version: CURRENT_CONTROL_CATALOG_VERSION.into(),
                control_catalog_hash: catalog.catalog_hash,
                numerical_policy_version: policy.policy_version.clone(),
                numerical_policy_hash: policy.policy_hash.clone(),
                control_evidence_digest: sha256_hex(b"aud-ev"),
            },
            numerical_policy: policy,
            nested_dependencies: NestedScenarioDependencies {
                outer_scenario_count: 1,
                outer_source_kind: "deterministic".into(),
                inner_mode: "none".into(),
                inner_scenario_count: 0,
                cte_level: None,
                common_random_numbers: false,
                seed_derivation_formula: "none".into(),
                reserve_model_tier: "FullEngine".into(),
                access_dependencies: Vec::new(),
            },
            random_streams: Vec::new(),
            output_summary: OutputSummaryDigest {
                total_policies: 10,
                successful_policies: if has_failures { 8 } else { 10 },
                failed_policies: if has_failures { 2 } else { 0 },
                total_transactions: 20,
                blocks_processed: 1,
                aggregate_checksum: String::new(),
                metrics: Vec::new(),
            }
            .with_computed_checksum(),
            inputs: vec![ReplayBlobInput {
                artifact_id: "cfg".into(),
                role: ArtifactRole::RawRunConfig,
                logical_path: "run_config.json".into(),
                reproducibility_class: ReproducibilityClass::MarketInput,
                retention_tier: RetentionTier::ImmutableContentAddressedBlob,
                access_note: "test".into(),
                required: true,
                config_path: Vec::new(),
                source: ReplayBlobSource::Bytes(br#"{"projection_date":"2026-01-01"}"#.to_vec()),
            }],
        },
    )
    .expect("write replay bundle");
    manifest.replay_provenance = Some(prov);

    write_manifest(&manifest, out_dir).expect("write manifest");
}

#[test]
fn two_missing_reserves_filter_and_export_with_exact_parity() {
    let tmp = tempfile::tempdir().unwrap();
    let out_dir = tmp.path();

    let missing_two = vec![
        ReserveCoverageException {
            scenario_id: 0,
            block_id: "UL_STD".into(),
            month: 4,
            policy_id: "P101".into(),
            basis: "statutory".into(),
            kind: ReserveCoverageExceptionKind::MissingPolicyReserve,
            expected: Some(12_000.0),
            actual: Some(0.0),
            abs_diff: Some(12_000.0),
            reason: "policy reserve omitted on month 4".into(),
        },
        ReserveCoverageException {
            scenario_id: 1,
            block_id: "TERM_A".into(),
            month: 9,
            policy_id: "P202".into(),
            basis: "gaap".into(),
            kind: ReserveCoverageExceptionKind::MissingPolicyReserve,
            expected: Some(8_500.0),
            actual: Some(0.0),
            abs_diff: Some(8_500.0),
            reason: "policy reserve omitted on month 9".into(),
        },
    ];
    persist_manifest_with_rsv_exceptions(out_dir, "run-missing-two", missing_two);

    let summary = build_assurance_summary_on_disk(DiskAssuranceRequest {
        output_dir: out_dir,
        run_id: "run-missing-two",
        assurance_id: "aud-missing-two".into(),
        simulated_unavailable_stores: &[],
    })
    .expect("build assurance summary");

    assert!(summary.all_passed());
    assert_eq!(summary.publication_status, PublicationStatus::Blocked);
    assert_eq!(summary.portfolio_totals.total_due, 61);
    assert_eq!(summary.portfolio_totals.failed_count, 1);
    assert_eq!(summary.affected_policy_count, 2);

    let f_p101 = filter_assurance_exceptions(
        &summary.exceptions,
        &AssuranceFilter {
            severity: Some(AssuranceExceptionSeverity::RequiredFailure),
            control_id: Some("RSV-02".into()),
            policy_id: Some("P101".into()),
            basis: Some("statutory".into()),
            period_month: Some(4),
            ..Default::default()
        },
    );
    assert_eq!(f_p101.len(), 1);
    assert_eq!(f_p101[0].block_id.as_deref(), Some("UL_STD"));
    assert_eq!(f_p101[0].signed_difference, Some(-12_000.0));
    assert!(
        f_p101[0]
            .replay_reference
            .as_deref()
            .unwrap()
            .contains("policy=P101")
    );

    let artifact_path = write_assurance_artifact(out_dir, "aud-missing-two", &summary).unwrap();
    let loaded = load_assurance_artifact(out_dir, "aud-missing-two").unwrap();
    assert_eq!(loaded, summary);

    // Tampering with persisted export fails summary_digest verification.
    let mut tampered = fs::read_to_string(&artifact_path).unwrap();
    tampered = tampered.replace("\"aud-missing-two\"", "\"tampered-id\"");
    fs::write(&artifact_path, tampered).unwrap();
    assert!(load_assurance_artifact(out_dir, "aud-missing-two").is_err());

    // Path traversal IDs rejected cleanly.
    assert!(load_assurance_artifact(out_dir, "../escape").is_err());
}

#[test]
fn unavailable_store_blocks_clean_pass_and_corrective_link_preserves_original() {
    let tmp = tempfile::tempdir().unwrap();
    let out_dir = tmp.path();

    persist_manifest_with_rsv_exceptions(
        out_dir,
        "run-orig-fail",
        vec![ReserveCoverageException {
            scenario_id: 0,
            block_id: "UL_STD".into(),
            month: 3,
            policy_id: "P101".into(),
            basis: "statutory".into(),
            kind: ReserveCoverageExceptionKind::MissingPolicyReserve,
            expected: Some(5_000.0),
            actual: Some(0.0),
            abs_diff: Some(5_000.0),
            reason: "missing month 3".into(),
        }],
    );
    persist_manifest_with_rsv_exceptions(out_dir, "run-clean-fix", Vec::new());

    // 1. Simulated unavailable store blocks clean pass on clean run.
    let sim_blocked = build_assurance_summary_on_disk(DiskAssuranceRequest {
        output_dir: out_dir,
        run_id: "run-clean-fix",
        assurance_id: "aud-sim-unavail".into(),
        simulated_unavailable_stores: &[(
            EvidenceStoreKind::TraceStore,
            "clickhouse_traces".into(),
            "simulated outage".into(),
        )],
    })
    .unwrap();
    assert!(sim_blocked.has_unavailable_required_store);
    assert!(!sim_blocked.aud03_passed);
    assert_eq!(sim_blocked.publication_status, PublicationStatus::Blocked);

    // 2. Append-only corrective rerun linkage leaves original manifest bytes 100% intact.
    let orig_bytes_before = fs::read(run_manifest_path(out_dir, "run-orig-fail")).unwrap();
    let link = CorrectiveRerunLink {
        original_run_id: "run-orig-fail".into(),
        corrective_run_id: "run-clean-fix".into(),
        linked_control_ids: vec!["RSV-02".into()],
        rationale: "restored statutory spot curve and re-ran".into(),
        linked_at_utc: "2026-12-15T18:00:00Z".into(),
    };
    let links_first = link_corrective_rerun_on_disk(out_dir, link.clone()).unwrap();
    let links_repeat = link_corrective_rerun_on_disk(out_dir, link).unwrap();
    assert_eq!(links_first.len(), 1);
    assert_eq!(links_repeat.len(), 1);

    let orig_bytes_after = fs::read(run_manifest_path(out_dir, "run-orig-fail")).unwrap();
    assert_eq!(orig_bytes_before, orig_bytes_after);
    assert_eq!(
        load_corrective_links(out_dir, "run-clean-fix")
            .unwrap()
            .len(),
        1
    );

    // 3. Removing the #646 replay bundle marks ReplayBundleStore unavailable and blocks clean pass.
    fs::remove_file(replay_bundle_path(out_dir, "run-clean-fix")).unwrap();
    let missing_bundle = build_assurance_summary_on_disk(DiskAssuranceRequest {
        output_dir: out_dir,
        run_id: "run-clean-fix",
        assurance_id: "aud-missing-bundle".into(),
        simulated_unavailable_stores: &[],
    })
    .unwrap();
    assert!(missing_bundle.has_unavailable_required_store);
    assert!(!missing_bundle.aud03_passed);
    assert_eq!(
        missing_bundle.publication_status,
        PublicationStatus::Blocked
    );
    let replay_st = missing_bundle
        .evidence_stores
        .iter()
        .find(|s| s.store == EvidenceStoreKind::ReplayBundleStore)
        .unwrap();
    assert_eq!(replay_st.status, StoreAvailability::Unavailable);
    assert_eq!(missing_bundle.corrective_links.len(), 1);
}
