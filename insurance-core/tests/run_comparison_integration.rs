//! Integration tests for `#648` disk run comparison artifact loader,
//! hierarchical multi-level observation builder, comparison JSON persistence,
//! and `#646`-backed single-factor isolated rerun workspace builder.

use std::collections::{BTreeMap, HashMap};
use std::fs;

use actuarial_math::common::valuation::{BusinessScope, ResolvedValuationRule};
use actuarial_math::common::{
    ArtifactRole, AttributionClassification, BuildInfo, CURRENT_CONTROL_CATALOG_VERSION,
    ChangeDriverCategory, ComparisonScopeLevel, ComparisonScopeMetadata, ControlCatalog,
    EntityMatchStatus, ExecutionSettingsRecord, NestedScenarioDependencies, NumericalPolicy,
    OutputSummaryDigest, PctChange, ReproducibilityClass, RetentionTier, RunManifest, sha256_hex,
    write_manifest, write_monthly_results,
};
use chrono::NaiveDate;
use insurance_core::alm::types::{
    AssetPortfolio, BlockCashFlows, MonthlyBlockResult, ParWlBlockTotals,
};
use insurance_core::{
    DiskComparisonRequest, PolicyMetricSnapshot, ReplayBlobInput, ReplayBlobSource,
    ReplayBundleInput, build_hierarchical_observations, compare_runs_on_disk,
    load_comparison_artifact, load_run_comparison_artifacts, policy_snapshots_path,
    prepare_isolated_driver_rerun_workspace, write_comparison_artifact, write_replay_bundle,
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

fn empty_portfolio(mv: f64) -> AssetPortfolio {
    AssetPortfolio {
        cash: mv,
        book_value: mv,
        market_value: mv,
        bonds: Vec::new(),
        mbs: Vec::new(),
        swaps: Vec::new(),
        policy_loans: 0.0,
        spread_baseline: None,
        phny_events: Vec::new(),
        sale_events: Vec::new(),
        liquidation_shortfalls: Vec::new(),
        liability_duration: None,
        liability_key_rate: None,
        krd_opt_events: Vec::new(),
        allocation_source: None,
        dynamic_events: Vec::new(),
        liability_account_value: 0.0,
        summary: None,
        hedge_book: None,
    }
}

fn monthly_row(
    month: u32,
    av: f64,
    net_cf: f64,
    eom_inforce: f64,
    reserves: Vec<(&str, f64)>,
) -> MonthlyBlockResult {
    let mut total_reserves = HashMap::new();
    for (k, v) in reserves {
        total_reserves.insert(k.to_string(), v);
    }
    MonthlyBlockResult {
        month,
        credited_rate: 0.04,
        earned_rate: 0.05,
        cash_flows: BlockCashFlows {
            net_cash_flow: net_cf,
            ..BlockCashFlows::default()
        },
        ending_asset_portfolio: empty_portfolio(av),
        total_account_value: av,
        total_reserves,
        reserve_movements: HashMap::new(),
        total_policy_loans: 0.0,
        total_face_amount: 100_000.0,
        total_surrender_value: av,
        total_guaranteed_cash_value: 0.0,
        total_side_fund: 0.0,
        total_side_fund_owed: 0.0,
        par_wl: ParWlBlockTotals::default(),
        by_product: BTreeMap::new(),
        policy_count: 10,
        total_eom_inforce: eom_inforce,
        realized_gains: 0.0,
        va_greeks: None,
        ul_greeks: None,
        hedge_attribution: None,
        reinsurance: None,
    }
}

fn sample_manifest(run_id: &str, edition: &str) -> RunManifest {
    let mut m = RunManifest::new_completed(
        run_id.to_string(),
        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        "data".to_string(),
    );
    m.total_policies = 10;
    m.successful_policies = 10;
    m.blocks_processed = 2;
    m.resolved_valuation_rules.insert(
        "ul_standard@c1_2027".into(),
        BTreeMap::from([(
            "statutory".into(),
            ResolvedValuationRule {
                rule_id: format!("stat_vm20_{edition}"),
                product_id: "ul_standard".into(),
                cohort_id: Some("c1_2027".into()),
                basis: "statutory".into(),
                method: "vm20_ul".into(),
                edition: edition.into(),
                assumption_set: "ul_stat".into(),
                business_scope: BusinessScope::ProspectiveIssues,
                transition_election: None,
                matched_issue_date_range: None,
                policy_count: 10,
            },
        )]),
    );
    m
}

fn make_bundle_input(
    run_id: &str,
    raw_cfg: &str,
    inputs: Vec<ReplayBlobInput>,
) -> ReplayBundleInput {
    let policy = NumericalPolicy::default_policy();
    ReplayBundleInput {
        run_id: run_id.into(),
        created_at_utc: "2026-12-15T10:00:00Z".into(),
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
            control_evidence_digest: sha256_hex(b"cmp-ev"),
        },
        numerical_policy: policy,
        nested_dependencies: NestedScenarioDependencies {
            outer_scenario_count: 1,
            outer_source_kind: "deterministic".into(),
            inner_mode: "deterministic".into(),
            inner_scenario_count: 0,
            cte_level: None,
            common_random_numbers: true,
            seed_derivation_formula: "policy_seed_v1".into(),
            reserve_model_tier: "FullEngine".into(),
            access_dependencies: Vec::new(),
        },
        random_streams: Vec::new(),
        output_summary: OutputSummaryDigest {
            total_policies: 1,
            successful_policies: 1,
            failed_policies: 0,
            total_transactions: 4,
            blocks_processed: 1,
            aggregate_checksum: String::new(),
            metrics: Vec::new(),
        }
        .with_computed_checksum(),
        inputs,
    }
}

fn blob(id: &str, role: ArtifactRole, path: &str, bytes: &[u8]) -> ReplayBlobInput {
    ReplayBlobInput {
        artifact_id: id.into(),
        role,
        logical_path: path.into(),
        reproducibility_class: ReproducibilityClass::MarketInput,
        retention_tier: RetentionTier::ImmutableContentAddressedBlob,
        access_note: format!("test fixture {path}"),
        required: true,
        config_path: Vec::new(),
        source: ReplayBlobSource::Bytes(bytes.to_vec()),
    }
}

#[test]
fn multi_month_first_differing_month_added_removed_blocks_and_zero_base() {
    let dir = tempfile::tempdir().unwrap();
    let base_manifest = sample_manifest("run-base", "2025");
    let cand_manifest = sample_manifest("run-cand", "2027");
    write_manifest(&base_manifest, dir.path()).unwrap();
    write_manifest(&cand_manifest, dir.path()).unwrap();

    // Month 0 & 1 match; month 2 diverges on UL_MAIN AV + statutory reserve and tax reserve jumps 0 -> 2500.
    // BLK_REMOVED (AV=10_000) only in baseline; BLK_ADDED (AV=10_000) only in candidate.
    let base_monthly = BTreeMap::from([
        (
            "UL_MAIN".to_string(),
            vec![
                monthly_row(0, 100_000.0, 1_000.0, 10.0, vec![("statutory", 95_000.0)]),
                monthly_row(1, 102_000.0, 1_000.0, 9.9, vec![("statutory", 97_000.0)]),
                monthly_row(
                    2,
                    104_000.0,
                    1_000.0,
                    9.8,
                    vec![("statutory", 99_000.0), ("tax", 0.0)],
                ),
            ],
        ),
        (
            "BLK_REMOVED".to_string(),
            vec![monthly_row(2, 10_000.0, 500.0, 1.0, vec![])],
        ),
    ]);
    let cand_monthly = BTreeMap::from([
        (
            "UL_MAIN".to_string(),
            vec![
                monthly_row(0, 100_000.0, 1_000.0, 10.0, vec![("statutory", 95_000.0)]),
                monthly_row(1, 102_000.0, 1_000.0, 9.9, vec![("statutory", 97_000.0)]),
                monthly_row(
                    2,
                    110_000.0,
                    1_000.0,
                    9.8,
                    vec![("statutory", 104_500.0), ("tax", 2_500.0)],
                ),
            ],
        ),
        (
            "BLK_ADDED".to_string(),
            vec![monthly_row(2, 10_000.0, 500.0, 1.0, vec![])],
        ),
    ]);
    write_monthly_results("run-base", &base_monthly, dir.path()).unwrap();
    write_monthly_results("run-cand", &cand_monthly, dir.path()).unwrap();

    let policy = NumericalPolicy::default_policy();
    let report = compare_runs_on_disk(DiskComparisonRequest {
        output_dir: dir.path(),
        compare_id: "cmp-editions".into(),
        baseline_run_id: "run-base",
        candidate_run_id: "run-cand",
        baseline_scope: ComparisonScopeMetadata::default(),
        candidate_scope: ComparisonScopeMetadata::default(),
        alignments: &[],
        policy: &policy,
        claimed_single_driver: Some(ChangeDriverCategory::ValuationRuleEdition),
        isolated_rerun_id: None,
    })
    .unwrap();

    assert!(report.all_passed(), "detail: {}", report.detail);
    assert_eq!(
        report.classification,
        AttributionClassification::SingleFactorIsolated
    );

    let ul_av = report
        .deltas
        .iter()
        .find(|d| {
            d.key.level == ComparisonScopeLevel::Block
                && d.key.scope_id == "UL_MAIN"
                && d.key.metric_id == "account_value"
        })
        .expect("UL_MAIN block account_value delta");
    assert_eq!(ul_av.first_differing_month, Some(2));

    let ul_stat = report
        .deltas
        .iter()
        .find(|d| {
            d.key.level == ComparisonScopeLevel::Basis
                && d.key.scope_id == "UL_MAIN"
                && d.key.basis.as_deref() == Some("statutory")
        })
        .expect("UL_MAIN statutory basis delta");
    assert_eq!(ul_stat.first_differing_month, Some(2));

    let ul_tax = report
        .deltas
        .iter()
        .find(|d| {
            d.key.level == ComparisonScopeLevel::Basis
                && d.key.scope_id == "UL_MAIN"
                && d.key.basis.as_deref() == Some("tax")
        })
        .expect("UL_MAIN tax basis delta");
    assert_eq!(ul_tax.pct_change, Some(PctChange::UndefinedZeroBase));

    let block_summary = report
        .summaries_by_level
        .iter()
        .find(|s| s.level == ComparisonScopeLevel::Block)
        .expect("block summary");
    assert!(block_summary.added_count >= 1);
    assert!(block_summary.removed_count >= 1);
    assert!(block_summary.gross_added_value >= 10_000.0);
    assert!(block_summary.gross_removed_value >= 10_000.0);
}

#[test]
fn policy_level_equal_value_add_remove_preserved_and_artifact_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let base_manifest = sample_manifest("pol-base", "2025");
    let cand_manifest = sample_manifest("pol-cand", "2027");
    write_manifest(&base_manifest, dir.path()).unwrap();
    write_manifest(&cand_manifest, dir.path()).unwrap();

    let base_policies = vec![
        PolicyMetricSnapshot {
            policy_id: "POL_KEEP".into(),
            block_id: Some("UL_MAIN".into()),
            basis: Some("statutory".into()),
            metric_id: "statutory_reserve".into(),
            value: 20_000.0,
            monthly_values: vec![(0, 20_000.0)],
        },
        PolicyMetricSnapshot {
            policy_id: "POL_OLD".into(),
            block_id: Some("UL_MAIN".into()),
            basis: Some("statutory".into()),
            metric_id: "statutory_reserve".into(),
            value: 50_000.0,
            monthly_values: vec![(0, 50_000.0)],
        },
    ];
    let cand_policies = vec![
        PolicyMetricSnapshot {
            policy_id: "POL_KEEP".into(),
            block_id: Some("UL_MAIN".into()),
            basis: Some("statutory".into()),
            metric_id: "statutory_reserve".into(),
            value: 20_000.0,
            monthly_values: vec![(0, 20_000.0)],
        },
        PolicyMetricSnapshot {
            policy_id: "POL_NEW".into(),
            block_id: Some("UL_MAIN".into()),
            basis: Some("statutory".into()),
            metric_id: "statutory_reserve".into(),
            value: 50_000.0,
            monthly_values: vec![(0, 50_000.0)],
        },
    ];
    fs::write(
        policy_snapshots_path(dir.path(), "pol-base"),
        serde_json::to_vec_pretty(&base_policies).unwrap(),
    )
    .unwrap();
    fs::write(
        policy_snapshots_path(dir.path(), "pol-cand"),
        serde_json::to_vec_pretty(&cand_policies).unwrap(),
    )
    .unwrap();

    let loaded_base = load_run_comparison_artifacts(dir.path(), "pol-base").unwrap();
    let series = build_hierarchical_observations(&loaded_base, &[]);
    assert_eq!(series.len(), 2);

    let policy = NumericalPolicy::default_policy();
    let report = compare_runs_on_disk(DiskComparisonRequest {
        output_dir: dir.path(),
        compare_id: "cmp-pol-roundtrip".into(),
        baseline_run_id: "pol-base",
        candidate_run_id: "pol-cand",
        baseline_scope: ComparisonScopeMetadata::default(),
        candidate_scope: ComparisonScopeMetadata::default(),
        alignments: &[],
        policy: &policy,
        claimed_single_driver: Some(ChangeDriverCategory::ValuationRuleEdition),
        isolated_rerun_id: None,
    })
    .unwrap();

    let pol_sum = report
        .summaries_by_level
        .iter()
        .find(|s| s.level == ComparisonScopeLevel::Policy)
        .expect("policy summary");
    assert_eq!(pol_sum.common_count, 1);
    assert_eq!(pol_sum.added_count, 1);
    assert_eq!(pol_sum.removed_count, 1);
    assert!((pol_sum.gross_added_value - 50_000.0).abs() < 1e-9);
    assert!((pol_sum.gross_removed_value - 50_000.0).abs() < 1e-9);
    assert!(
        report.deltas.iter().any(|d| {
            d.key.scope_id == "POL_OLD" && d.match_status == EntityMatchStatus::Removed
        })
    );
    assert!(
        report
            .deltas
            .iter()
            .any(|d| { d.key.scope_id == "POL_NEW" && d.match_status == EntityMatchStatus::Added })
    );

    let saved = write_comparison_artifact(dir.path(), "cmp-pol-roundtrip", &report).unwrap();
    assert!(saved.exists());
    let reloaded = load_comparison_artifact(dir.path(), "cmp-pol-roundtrip").unwrap();
    assert_eq!(reloaded, report);

    let err = write_comparison_artifact(dir.path(), "../bad", &report).unwrap_err();
    assert!(err.contains("invalid replay run_id"));
}

#[test]
fn isolated_single_driver_rerun_workspace_swaps_only_requested_driver() {
    let dir = tempfile::tempdir().unwrap();
    let base_cfg = serde_json::json!({
        "projection_date": "2026-01-01",
        "projection_months": 12,
        "contract_source": "csv",
        "contract_file": "inforce/policies.csv",
        "mortality_multiplier": 1.0,
        "lapse_scale": 1.0,
        "valuation_elections": { "vm20_2027_transition": "prospective_only" }
    })
    .to_string();
    let cand_cfg = serde_json::json!({
        "projection_date": "2026-01-01",
        "projection_months": 12,
        "contract_source": "csv",
        "contract_file": "inforce/policies.csv",
        "mortality_multiplier": 1.25,
        "lapse_scale": 1.0,
        "valuation_elections": { "vm20_2027_transition": "retrospective_all" }
    })
    .to_string();

    let mort_base = b"age,qx\n40,0.0010\n";
    let mort_cand = b"age,qx\n40,0.0020\n";
    let val_base = b"edition = \"2025\"\n";
    let val_cand = b"edition = \"2027\"\n";
    let inforce = b"policy_id,product\nP1,ul_standard\n";

    write_replay_bundle(
        dir.path(),
        make_bundle_input(
            "iso-base",
            &base_cfg,
            vec![
                blob(
                    "contracts",
                    ArtifactRole::ContractSnapshot,
                    "inforce/policies.csv",
                    inforce,
                ),
                blob(
                    "mort",
                    ArtifactRole::RateTable,
                    "rates/mortality_2017.csv",
                    mort_base,
                ),
                blob(
                    "val",
                    ArtifactRole::ValuationMethod,
                    "valuation/vm20_rules.toml",
                    val_base,
                ),
            ],
        ),
    )
    .unwrap();
    write_replay_bundle(
        dir.path(),
        make_bundle_input(
            "iso-cand",
            &cand_cfg,
            vec![
                blob(
                    "contracts",
                    ArtifactRole::ContractSnapshot,
                    "inforce/policies.csv",
                    inforce,
                ),
                blob(
                    "mort",
                    ArtifactRole::RateTable,
                    "rates/mortality_2017.csv",
                    mort_cand,
                ),
                blob(
                    "val",
                    ArtifactRole::ValuationMethod,
                    "valuation/vm20_rules.toml",
                    val_cand,
                ),
            ],
        ),
    )
    .unwrap();

    // Isolate ValuationRuleEdition only: mortality config & blob stay baseline.
    let iso_edition = prepare_isolated_driver_rerun_workspace(
        dir.path(),
        "iso-base",
        "iso-cand",
        ChangeDriverCategory::ValuationRuleEdition,
        None,
    )
    .unwrap();
    let cfg_edition: serde_json::Value =
        serde_json::from_slice(&fs::read(&iso_edition.workspace.config_path).unwrap()).unwrap();
    assert_eq!(
        cfg_edition["valuation_elections"]["vm20_2027_transition"],
        "retrospective_all"
    );
    assert_eq!(cfg_edition["mortality_multiplier"], 1.0);
    assert_eq!(
        fs::read(
            iso_edition
                .workspace
                .data_dir
                .join("valuation/vm20_rules.toml")
        )
        .unwrap(),
        val_cand
    );
    assert_eq!(
        fs::read(
            iso_edition
                .workspace
                .data_dir
                .join("rates/mortality_2017.csv")
        )
        .unwrap(),
        mort_base
    );

    // Isolate MortalityAssumption only: valuation election config & blob stay baseline.
    let iso_mort = prepare_isolated_driver_rerun_workspace(
        dir.path(),
        "iso-base",
        "iso-cand",
        ChangeDriverCategory::MortalityAssumption,
        None,
    )
    .unwrap();
    let cfg_mort: serde_json::Value =
        serde_json::from_slice(&fs::read(&iso_mort.workspace.config_path).unwrap()).unwrap();
    assert_eq!(
        cfg_mort["valuation_elections"]["vm20_2027_transition"],
        "prospective_only"
    );
    assert_eq!(cfg_mort["mortality_multiplier"], 1.25);
    assert_eq!(
        fs::read(iso_mort.workspace.data_dir.join("rates/mortality_2017.csv")).unwrap(),
        mort_cand
    );
    assert_eq!(
        fs::read(
            iso_mort
                .workspace
                .data_dir
                .join("valuation/vm20_rules.toml")
        )
        .unwrap(),
        val_base
    );

    // Missing bundle, unsupported driver, and unchanged driver fail loudly.
    let err_missing = prepare_isolated_driver_rerun_workspace(
        dir.path(),
        "missing-run",
        "iso-cand",
        ChangeDriverCategory::ValuationRuleEdition,
        None,
    )
    .unwrap_err();
    assert!(err_missing.contains("failed to materialize baseline replay workspace"));

    let err_unsupported = prepare_isolated_driver_rerun_workspace(
        dir.path(),
        "iso-base",
        "iso-cand",
        ChangeDriverCategory::EngineBuild,
        None,
    )
    .unwrap_err();
    assert!(err_unsupported.contains("not supported"));

    let err_noop = prepare_isolated_driver_rerun_workspace(
        dir.path(),
        "iso-base",
        "iso-cand",
        ChangeDriverCategory::LapseAssumption,
        None,
    )
    .unwrap_err();
    assert!(err_noop.contains("do not differ"));
}

#[test]
fn load_run_comparison_artifacts_rejects_traversal_and_run_id_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let err_trav = load_run_comparison_artifacts(dir.path(), "../escape").unwrap_err();
    assert!(err_trav.contains("invalid replay run_id"));

    let bad_manifest = sample_manifest("other-run", "2025");
    fs::create_dir_all(dir.path().join("runs")).unwrap();
    fs::write(
        dir.path().join("runs").join("expected-run.json"),
        serde_json::to_vec_pretty(&bad_manifest).unwrap(),
    )
    .unwrap();
    let err_mismatch = load_run_comparison_artifacts(dir.path(), "expected-run").unwrap_err();
    assert!(err_mismatch.contains("run_id mismatch"));
    assert!(err_mismatch.contains("expected-run"));
    assert!(err_mismatch.contains("other-run"));
}
