//! Integration tests for `#646` content-addressed replay store, zero-recalculation
//! disk integrity verification, and isolated replay workspace materialization.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use actuarial_math::common::{
    ArtifactRole, BuildInfo, CURRENT_CONTROL_CATALOG_VERSION, ControlCatalog,
    DependencyAnomalyKind, DeviceChangeDisclosure, ExecutionSettingsRecord,
    NestedScenarioDependencies, NumericalPolicy, OutputMetricSnapshot, OutputSummaryDigest,
    ReplayCheckMode, ReplayOutcome, ReproducibilityClass, RetentionTier,
    evaluate_replay_comparison, sha256_hex,
};
use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
use actuarial_math::fixed::{FixedProductSpec, ProjectionAssumptions, TermLifeProduct};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::{PolicyMonthState, PremiumTerms, step_month};
use insurance_core::{
    ReplayBlobInput, ReplayBlobSource, ReplayBundleInput, materialize_replay_workspace,
    replay_blobs_dir, replay_bundle_path, verify_replay_bundle_on_disk, write_replay_bundle,
};

fn test_build_info() -> BuildInfo {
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

fn read_qx_from_csv(path: &Path) -> f64 {
    let text = fs::read_to_string(path).expect("read mort csv");
    let line = text.lines().nth(1).expect("second csv row");
    line.split(',')
        .nth(1)
        .expect("qx col")
        .trim()
        .parse::<f64>()
        .expect("parse qx")
}

fn project_12m_from_mort_csv(mort_csv: &Path) -> OutputSummaryDigest {
    let qx = read_qx_from_csv(mort_csv);
    let spec = FixedProductSpec::Term(TermLifeProduct::new("term_rep", 40, 10, 100_000.0, 600.0));
    let mort_tbl = MortalityTable::new(vec![qx; 4], 40, 40, 4, 0);
    let mort = MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &mort_tbl,
        &[],
    ));
    let lapse_meta = LapseMetadata::new(
        "rep_lapse".into(),
        "MIT".into(),
        "v1".into(),
        LapseBasis::HealthyLife,
    );
    let lapse = LapseTable::new_simple(vec![0.02; 4], lapse_meta, 1, 4).expect("lapse table");
    let assumptions = ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse);
    let mut state = PolicyMonthState::<()>::at_issue(40);
    let prem = PremiumTerms {
        annual: 600.0,
        mode: 12,
    };

    let mut total_claims = 0.0;
    let mut total_net_cf = 0.0;
    for _ in 1..=12 {
        if let Some(step) =
            step_month(&spec.as_ref(), &mut state, &assumptions, prem, &()).expect("step_month")
        {
            total_claims += step.death_claims;
            total_net_cf += step.premium - step.death_claims - step.surrender_benefits;
        }
    }

    OutputSummaryDigest {
        total_policies: 1,
        successful_policies: 1,
        failed_policies: 0,
        total_transactions: 24,
        blocks_processed: 1,
        aggregate_checksum: String::new(),
        metrics: vec![
            OutputMetricSnapshot {
                metric_id: "statutory_reserve".into(),
                scope_id: "BLK_TERM".into(),
                metric_name: "total_death_claims_12m".into(),
                reproducibility_class: ReproducibilityClass::ComputationalArtifact,
                value: total_claims,
            },
            OutputMetricSnapshot {
                metric_id: "cash_flow".into(),
                scope_id: "BLK_TERM".into(),
                metric_name: "net_cash_flow_12m".into(),
                reproducibility_class: ReproducibilityClass::ComputationalArtifact,
                value: total_net_cf,
            },
        ],
    }
    .with_computed_checksum()
}

fn base_bundle_input(
    run_id: &str,
    raw_cfg: &str,
    output_summary: OutputSummaryDigest,
    inputs: Vec<ReplayBlobInput>,
) -> ReplayBundleInput {
    let policy = NumericalPolicy::default_policy();
    ReplayBundleInput {
        run_id: run_id.into(),
        created_at_utc: "2026-12-15T09:00:00Z".into(),
        engine_build: test_build_info(),
        raw_run_config_json: raw_cfg.into(),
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
            control_catalog_hash: ControlCatalog::current().catalog_hash,
            numerical_policy_version: policy.policy_version.clone(),
            numerical_policy_hash: policy.policy_hash.clone(),
            control_evidence_digest: sha256_hex(b"rep-ev"),
        },
        nested_dependencies: NestedScenarioDependencies {
            outer_scenario_count: 1,
            outer_source_kind: "deterministic_projection".into(),
            inner_mode: "none".into(),
            inner_scenario_count: 0,
            cte_level: None,
            common_random_numbers: false,
            seed_derivation_formula: "none".into(),
            reserve_model_tier: "full_engine".into(),
            access_dependencies: vec![],
        },
        numerical_policy: policy,
        random_streams: vec![],
        output_summary,
        inputs,
    }
}

#[test]
fn replacing_live_table_preserves_pinned_historical_replay() {
    let live_dir = tempfile::tempdir().expect("live temp");
    let out_dir = tempfile::tempdir().expect("out temp");
    let live_mort = live_dir.path().join("tables/mort.csv");
    fs::create_dir_all(live_mort.parent().expect("parent")).expect("mkdir");
    fs::write(&live_mort, b"age,qx\n40,0.002\n").expect("write historical mort");

    let recorded_out = project_12m_from_mort_csv(&live_mort);
    let raw_cfg = serde_json::json!({
        "projection_date": "2026-01-01",
        "contract_source": "csv",
        "contract_file": live_dir.path().join("inforce/contracts.csv"),
        "projection_months": 12
    })
    .to_string();

    let (bundle, prov) = write_replay_bundle(
        out_dir.path(),
        base_bundle_input(
            "run-live-replace-001",
            &raw_cfg,
            recorded_out.clone(),
            vec![
                ReplayBlobInput {
                    artifact_id: "mort_table".into(),
                    role: ArtifactRole::RateTable,
                    logical_path: "tables/mort.csv".into(),
                    reproducibility_class: ReproducibilityClass::MarketInput,
                    retention_tier: RetentionTier::ImmutableContentAddressedBlob,
                    access_note: "historical mortality CSV".into(),
                    required: true,
                    config_path: Vec::new(),
                    source: ReplayBlobSource::FilePath(live_mort.clone()),
                },
                ReplayBlobInput {
                    artifact_id: "contracts".into(),
                    role: ArtifactRole::ContractSnapshot,
                    logical_path: "inforce/contracts.csv".into(),
                    reproducibility_class: ReproducibilityClass::MarketInput,
                    retention_tier: RetentionTier::ImmutableContentAddressedBlob,
                    access_note: "inforce CSV".into(),
                    required: true,
                    config_path: Vec::new(),
                    source: ReplayBlobSource::Bytes(b"policy_id,product\nP1,term\n".to_vec()),
                },
            ],
        ),
    )
    .expect("write bundle");
    assert_eq!(prov.artifact_count, 3); // mort + contracts + auto raw run config

    // Mutate/replace the current mortality table in live data/.
    fs::write(&live_mort, b"age,qx\n40,0.080\n").expect("overwrite live table");

    // Zero-recalculation integrity check still passes against pinned blob.
    let integrity = verify_replay_bundle_on_disk(out_dir.path(), "run-live-replace-001");
    assert_eq!(integrity.outcome, ReplayOutcome::ExactReproduction);
    assert!(integrity.all_passed());

    // Replay from materialized isolated workspace uses the historical qx=0.002.
    let root_path = {
        let ws = materialize_replay_workspace(out_dir.path(), "run-live-replace-001", None)
            .expect("materialize workspace");
        assert!(ws.root.exists());
        let pinned_out = project_12m_from_mort_csv(&ws.data_dir.join("tables/mort.csv"));
        let rep_ok = evaluate_replay_comparison(
            &ws.bundle,
            ReplayCheckMode::IsolatedRunReplay,
            &pinned_out,
            "cpu_f64",
            "cpu_f64",
            None,
            Vec::new(),
        );
        assert_eq!(rep_ok.outcome, ReplayOutcome::ExactReproduction);
        assert!(rep_ok.all_passed());

        // Sanity contrast: running against the replaced live table fails loudly.
        let drifted_out = project_12m_from_mort_csv(&live_mort);
        let rep_drift = evaluate_replay_comparison(
            &bundle,
            ReplayCheckMode::IsolatedRunReplay,
            &drifted_out,
            "cpu_f64",
            "cpu_f64",
            None,
            Vec::new(),
        );
        assert_eq!(rep_drift.outcome, ReplayOutcome::Mismatch);
        assert_eq!(
            rep_drift
                .first_divergence
                .as_ref()
                .expect("first div")
                .metric_name,
            "net_cash_flow_12m"
        );
        ws.root.clone()
    };
    assert!(
        !root_path.exists(),
        "temp workspace should clean up on drop"
    );
}

#[test]
fn missing_or_tampered_blob_blocks_verification_and_materialization() {
    let out_dir = tempfile::tempdir().expect("out temp");
    let mort_bytes = b"age,qx\n40,0.002\n".to_vec();
    let mort_sha = sha256_hex(&mort_bytes);
    let summary = OutputSummaryDigest {
        total_policies: 1,
        successful_policies: 1,
        failed_policies: 0,
        total_transactions: 1,
        blocks_processed: 1,
        aggregate_checksum: String::new(),
        metrics: vec![],
    }
    .with_computed_checksum();

    write_replay_bundle(
        out_dir.path(),
        base_bundle_input(
            "run-tamper-001",
            r#"{"projection_months":12}"#,
            summary.clone(),
            vec![ReplayBlobInput {
                artifact_id: "mort_table".into(),
                role: ArtifactRole::RateTable,
                logical_path: "tables/mort.csv".into(),
                reproducibility_class: ReproducibilityClass::MarketInput,
                retention_tier: RetentionTier::ImmutableContentAddressedBlob,
                access_note: "mort".into(),
                required: true,
                config_path: Vec::new(),
                source: ReplayBlobSource::Bytes(mort_bytes.clone()),
            }],
        ),
    )
    .expect("write initial bundle");

    // 1. Delete blob -> MissingBlob in verify_replay_bundle_on_disk & materialize_replay_workspace.
    let blob_path = replay_blobs_dir(out_dir.path()).join(&mort_sha);
    fs::remove_file(&blob_path).expect("delete blob");
    let v_miss = verify_replay_bundle_on_disk(out_dir.path(), "run-tamper-001");
    assert_eq!(v_miss.outcome, ReplayOutcome::UnavailablePrerequisites);
    let anom = v_miss.first_missing_or_changed.as_ref().expect("anomaly");
    assert_eq!(anom.kind, DependencyAnomalyKind::MissingBlob);
    assert_eq!(anom.logical_path, "tables/mort.csv");
    let m_miss = materialize_replay_workspace(out_dir.path(), "run-tamper-001", None)
        .expect_err("must refuse materialization when blob missing");
    assert_eq!(m_miss.outcome, ReplayOutcome::UnavailablePrerequisites);

    // 2. Corrupt blob bytes -> HashMismatch & ByteLengthMismatch rejected everywhere.
    fs::write(&blob_path, b"age,qx\n40,0.999\n").expect("tamper same len");
    let v_hash = verify_replay_bundle_on_disk(out_dir.path(), "run-tamper-001");
    assert_eq!(v_hash.outcome, ReplayOutcome::UnavailablePrerequisites);
    let hash_anom = v_hash
        .first_missing_or_changed
        .as_ref()
        .expect("hash anomaly");
    assert_eq!(hash_anom.kind, DependencyAnomalyKind::HashMismatch);
    assert_eq!(hash_anom.logical_path, "tables/mort.csv");
    assert!(materialize_replay_workspace(out_dir.path(), "run-tamper-001", None).is_err());

    // 3. Attempting to write another run touching that corrupt existing blob fails loudly.
    let err = write_replay_bundle(
        out_dir.path(),
        base_bundle_input(
            "run-tamper-002",
            r#"{"projection_months":12}"#,
            summary,
            vec![ReplayBlobInput {
                artifact_id: "mort_table".into(),
                role: ArtifactRole::RateTable,
                logical_path: "tables/mort.csv".into(),
                reproducibility_class: ReproducibilityClass::MarketInput,
                retention_tier: RetentionTier::ImmutableContentAddressedBlob,
                access_note: "mort".into(),
                required: true,
                config_path: Vec::new(),
                source: ReplayBlobSource::Bytes(mort_bytes),
            }],
        ),
    )
    .expect_err("must detect pre-existing corrupt content-addressed blob");
    assert!(err.contains("corrupted existing content-addressed blob"));
}

#[test]
fn db_contract_snapshot_rebinds_to_isolated_csv_and_device_disclosure_works() {
    let out_dir = tempfile::tempdir().expect("out temp");
    let iso_dir = tempfile::tempdir().expect("iso temp");
    let raw_cfg = serde_json::json!({
        "projection_date": "2026-01-01",
        "contract_source": "database",
        "contract_snapshot": "2026-Q4",
        "product_mappings": "/abs/mutable/config/product_mappings.toml",
        "inner_loop": {
            "frequency": "annual",
            "stochastic": {
                "num_scenarios": 20,
                "cte_level": 0.7,
                "seed": 42,
                "scenario_template_file": "/abs/mutable/scenarios/stoch.toml"
            }
        }
    })
    .to_string();

    let recorded = OutputSummaryDigest {
        total_policies: 1,
        successful_policies: 1,
        failed_policies: 0,
        total_transactions: 12,
        blocks_processed: 1,
        aggregate_checksum: String::new(),
        metrics: vec![OutputMetricSnapshot {
            metric_id: "statutory_reserve".into(),
            scope_id: "BLK_UL".into(),
            metric_name: "ending_reserve".into(),
            reproducibility_class: ReproducibilityClass::ComputationalArtifact,
            value: 1000.0,
        }],
    }
    .with_computed_checksum();

    let (bundle, _) = write_replay_bundle(
        out_dir.path(),
        base_bundle_input(
            "run-db-snapshot-001",
            &raw_cfg,
            recorded.clone(),
            vec![
                ReplayBlobInput {
                    artifact_id: "db_contracts".into(),
                    role: ArtifactRole::ContractSnapshot,
                    logical_path: "snapshots/contracts_2026_q4.csv".into(),
                    reproducibility_class: ReproducibilityClass::MarketInput,
                    retention_tier: RetentionTier::ImmutableContentAddressedBlob,
                    access_note: "canonical CSV export of PostgreSQL snapshot 2026-Q4".into(),
                    required: true,
                    config_path: Vec::new(),
                    source: ReplayBlobSource::Bytes(b"policy_id,product\nDB1,ul\n".to_vec()),
                },
                ReplayBlobInput {
                    artifact_id: "mappings".into(),
                    role: ArtifactRole::AccountMapping,
                    logical_path: "config/product_mappings.toml".into(),
                    reproducibility_class: ReproducibilityClass::MarketInput,
                    retention_tier: RetentionTier::ImmutableContentAddressedBlob,
                    access_note: "pinned account mappings".into(),
                    required: true,
                    config_path: Vec::new(),
                    source: ReplayBlobSource::Bytes(b"[presentation]\n".to_vec()),
                },
                ReplayBlobInput {
                    artifact_id: "stoch_tmpl".into(),
                    role: ArtifactRole::InnerLoopScenario,
                    logical_path: "scenarios/stoch.toml".into(),
                    reproducibility_class: ReproducibilityClass::MarketInput,
                    retention_tier: RetentionTier::ImmutableContentAddressedBlob,
                    access_note: "inner scenario template".into(),
                    required: true,
                    config_path: Vec::new(),
                    source: ReplayBlobSource::Bytes(b"seed = 42\n".to_vec()),
                },
            ],
        ),
    )
    .expect("write db snapshot bundle");

    let bundle_path = replay_bundle_path(out_dir.path(), "run-db-snapshot-001");
    let pre_bundle_sha = sha256_hex(&fs::read(&bundle_path).expect("read bundle pre"));

    let ws =
        materialize_replay_workspace(out_dir.path(), "run-db-snapshot-001", Some(iso_dir.path()))
            .expect("materialize db snapshot workspace");

    let rebound: serde_json::Value =
        serde_json::from_slice(&fs::read(&ws.config_path).expect("read rebound cfg"))
            .expect("json");
    assert_eq!(rebound["contract_source"], "csv");
    assert!(rebound.get("contract_snapshot").is_none());
    assert_eq!(rebound["contract_file"], "snapshots/contracts_2026_q4.csv");
    assert_eq!(rebound["product_mappings"], "config/product_mappings.toml");
    assert_eq!(
        rebound["inner_loop"]["stochastic"]["scenario_template_file"],
        "scenarios/stoch.toml"
    );
    assert!(
        ws.data_dir
            .join("snapshots/contracts_2026_q4.csv")
            .is_file()
    );

    // Original bundle file remained untouched by isolated materialization.
    let post_bundle_sha = sha256_hex(&fs::read(&bundle_path).expect("read bundle post"));
    assert_eq!(pre_bundle_sha, post_bundle_sha);

    // Cross-device equivalence disclosure check vs undisclosed failure.
    let mut gpu_obs = recorded;
    gpu_obs.metrics[0].value = 1000.05;
    let undisclosed = evaluate_replay_comparison(
        &bundle,
        ReplayCheckMode::IsolatedRunReplay,
        &gpu_obs,
        "cpu_f64",
        "gpu_f32:Metal",
        None,
        Vec::new(),
    );
    assert_eq!(undisclosed.outcome, ReplayOutcome::Mismatch);

    let approved = evaluate_replay_comparison(
        &bundle,
        ReplayCheckMode::IsolatedRunReplay,
        &gpu_obs,
        "cpu_f64",
        "gpu_f32:Metal",
        Some(DeviceChangeDisclosure {
            expected_device: "cpu_f64".into(),
            observed_device: "gpu_f32:Metal".into(),
            approved_by: "reviewer".into(),
            reason: "Reproduce historical CPU run on Metal GPU".into(),
            equivalence_metric_id: Some("gpu_f32_reserve".into()),
        }),
        Vec::new(),
    );
    assert_eq!(approved.outcome, ReplayOutcome::ApprovedEquivalence);
    assert!(approved.all_passed());
}

#[test]
fn unsafe_run_id_path_traversal_and_overlapping_workspace_rejected() {
    let out_dir = tempfile::tempdir().expect("out temp");
    let summary = OutputSummaryDigest {
        total_policies: 0,
        successful_policies: 0,
        failed_policies: 0,
        total_transactions: 0,
        blocks_processed: 0,
        aggregate_checksum: String::new(),
        metrics: vec![],
    }
    .with_computed_checksum();

    assert!(
        write_replay_bundle(
            out_dir.path(),
            base_bundle_input("../escape", "{}", summary.clone(), vec![])
        )
        .is_err()
    );
    assert!(
        write_replay_bundle(
            out_dir.path(),
            base_bundle_input(
                "ok-id",
                "{}",
                summary.clone(),
                vec![ReplayBlobInput {
                    artifact_id: "bad".into(),
                    role: ArtifactRole::RateTable,
                    logical_path: "../etc/passwd".into(),
                    reproducibility_class: ReproducibilityClass::MarketInput,
                    retention_tier: RetentionTier::ImmutableContentAddressedBlob,
                    access_note: "bad".into(),
                    required: true,
                    config_path: Vec::new(),
                    source: ReplayBlobSource::Bytes(b"x".to_vec()),
                }]
            )
        )
        .is_err()
    );

    let missing_rep = verify_replay_bundle_on_disk(out_dir.path(), "does-not-exist");
    assert_eq!(missing_rep.outcome, ReplayOutcome::UnavailablePrerequisites);
    assert_eq!(
        missing_rep
            .first_missing_or_changed
            .as_ref()
            .expect("missing")
            .kind,
        DependencyAnomalyKind::MissingBundle
    );

    write_replay_bundle(
        out_dir.path(),
        base_bundle_input("valid-run", r#"{"projection_months":1}"#, summary, vec![]),
    )
    .expect("write valid run");

    let overlapping = out_dir.path().join("runs/nested_ws");
    let overlap_err = materialize_replay_workspace(out_dir.path(), "valid-run", Some(&overlapping))
        .expect_err("must forbid overlapping original runs directory");
    assert_eq!(overlap_err.outcome, ReplayOutcome::UnavailablePrerequisites);
}
