//! Integration tests for `#640` disk reserve movement bridge assembler,
//! `#648` BridgeDriverContribution ingestion/deduplication, cumulative `#646`
//! stepwise counterfactual workspace builder, and `<bridge_id>_movement.json` export.

use std::collections::{BTreeMap, HashMap};
use std::fs;

use actuarial_math::common::valuation::{BusinessScope, ResolvedValuationRule};
use actuarial_math::common::{
    ArtifactRole, BridgeAllocationMethod, BuildInfo, CURRENT_CONTROL_CATALOG_VERSION,
    ChangeDriverCategory, ComparisonScopeMetadata, ControlCatalog, CounterfactualStepSpec,
    ExecutionSettingsRecord, ExperienceOrigin, InteractionConvention, MovementDriverCategory,
    NestedScenarioDependencies, NumericalPolicy, OutputSummaryDigest, ReproducibilityClass,
    RetentionTier, RunManifest, sha256_hex, write_manifest, write_monthly_results,
};
use actuarial_math::gpvad::ReserveModelTier;
use chrono::NaiveDate;
use insurance_core::alm::types::{
    AssetPortfolio, BlockCashFlows, MonthlyBlockResult, ParWlBlockTotals, ReserveMovement,
};
use insurance_core::{
    DiskComparisonRequest, DiskMovementRequest, ReplayBlobInput, ReplayBlobSource,
    ReplayBundleInput, compare_runs_on_disk, compute_stepwise_marginal_legs,
    explain_movement_on_disk, load_movement_artifact, load_run_comparison_artifacts,
    prepare_cumulative_stepwise_workspace, write_comparison_artifact, write_movement_artifact,
    write_replay_bundle,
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

fn monthly_row_with_mv(
    month: u32,
    stat_res: f64,
    mv: Option<ReserveMovement>,
) -> MonthlyBlockResult {
    let mut total_reserves = HashMap::new();
    total_reserves.insert("statutory".to_string(), stat_res);
    let mut reserve_movements = HashMap::new();
    if let Some(m) = mv {
        reserve_movements.insert("statutory".to_string(), m);
    }
    MonthlyBlockResult {
        month,
        credited_rate: 0.04,
        earned_rate: 0.05,
        cash_flows: BlockCashFlows::default(),
        ending_asset_portfolio: empty_portfolio(stat_res),
        total_account_value: stat_res,
        total_reserves,
        reserve_movements,
        total_policy_loans: 0.0,
        total_face_amount: 100_000.0,
        total_surrender_value: stat_res,
        total_guaranteed_cash_value: 0.0,
        total_side_fund: 0.0,
        total_side_fund_owed: 0.0,
        par_wl: ParWlBlockTotals::default(),
        by_product: BTreeMap::new(),
        policy_count: 5,
        total_eom_inforce: 5.0,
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
    m.total_policies = 5;
    m.successful_policies = 5;
    m.blocks_processed = 1;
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
                policy_count: 5,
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
            control_evidence_digest: sha256_hex(b"mov-ev"),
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
            total_transactions: 2,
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
fn same_run_direct_rollforward_and_opposite_block_residual_visibility() {
    let dir = tempfile::tempdir().unwrap();
    let policy = NumericalPolicy::default_policy();

    write_manifest(&sample_manifest("roll-clean", "2025"), dir.path()).unwrap();
    let mv1 = ReserveMovement {
        release: -4.0,
        accrual: 3.0,
        true_up: 8.0,
        fired: 5,
        carried: 0,
        carried_flat: 0,
        model_tier: ReserveModelTier::FullEngine,
    };
    let clean_monthly = BTreeMap::from([(
        "BLK_CLEAN".to_string(),
        vec![
            monthly_row_with_mv(0, 100.0, None),
            monthly_row_with_mv(1, 107.0, Some(mv1.clone())),
        ],
    )]);
    write_monthly_results("roll-clean", &clean_monthly, dir.path()).unwrap();

    let clean_rep = explain_movement_on_disk(DiskMovementRequest {
        output_dir: dir.path(),
        bridge_id: "bridge-roll-clean".into(),
        opening_run_id: "roll-clean",
        closing_run_id: "roll-clean",
        comparison_ids: &[],
        allocation_method: BridgeAllocationMethod::DirectRollForward,
        interaction_convention: InteractionConvention::SequentialStepwise,
        comparison_population: "full_portfolio".into(),
        counterfactual_steps: Vec::new(),
        unmeasured_drivers: Vec::new(),
        extra_legs: Vec::new(),
        include_direct_monthly_rollforward: true,
        policy: &policy,
        residual_metric_id: "statutory_reserve".into(),
        residual_tolerance_override: None,
    })
    .unwrap();
    assert!(clean_rep.all_passed(), "detail={}", clean_rep.detail);
    assert!((clean_rep.net_unexplained_residual - 0.0).abs() < 1e-12);

    // Opposite residuals across two blocks: +5 on BLK_A, -5 on BLK_B -> net 0, gross 10 -> MOV-03 fail.
    write_manifest(&sample_manifest("roll-opp", "2025"), dir.path()).unwrap();
    let mv_pos = ReserveMovement {
        release: 10.0,
        accrual: 0.0,
        true_up: 0.0,
        fired: 5,
        carried: 0,
        carried_flat: 0,
        model_tier: ReserveModelTier::FullEngine,
    };
    let opp_monthly = BTreeMap::from([
        (
            "BLK_A".to_string(),
            vec![
                monthly_row_with_mv(0, 100.0, None),
                monthly_row_with_mv(1, 115.0, Some(mv_pos.clone())),
            ],
        ),
        (
            "BLK_B".to_string(),
            vec![
                monthly_row_with_mv(0, 100.0, None),
                monthly_row_with_mv(1, 105.0, Some(mv_pos)),
            ],
        ),
    ]);
    write_monthly_results("roll-opp", &opp_monthly, dir.path()).unwrap();

    let opp_rep = explain_movement_on_disk(DiskMovementRequest {
        output_dir: dir.path(),
        bridge_id: "bridge-roll-opp".into(),
        opening_run_id: "roll-opp",
        closing_run_id: "roll-opp",
        comparison_ids: &[],
        allocation_method: BridgeAllocationMethod::DirectRollForward,
        interaction_convention: InteractionConvention::SequentialStepwise,
        comparison_population: "full_portfolio".into(),
        counterfactual_steps: Vec::new(),
        unmeasured_drivers: Vec::new(),
        extra_legs: Vec::new(),
        include_direct_monthly_rollforward: true,
        policy: &policy,
        residual_metric_id: "statutory_reserve".into(),
        residual_tolerance_override: Some(1.0),
    })
    .unwrap();
    assert!(!opp_rep.mov03_passed);
    assert!((opp_rep.net_unexplained_residual - 0.0).abs() < 1e-12);
    assert!((opp_rep.gross_abs_unexplained_residual - 10.0).abs() < 1e-12);
    assert_eq!(opp_rep.breaching_scope_count, 2);
}

#[test]
fn ingests_648_comparison_artifact_deduplicates_and_persists_movement_json() {
    let dir = tempfile::tempdir().unwrap();
    let policy = NumericalPolicy::default_policy();

    write_manifest(&sample_manifest("open-cmp", "2025"), dir.path()).unwrap();
    write_manifest(&sample_manifest("close-cmp", "2027"), dir.path()).unwrap();
    write_monthly_results(
        "open-cmp",
        &BTreeMap::from([(
            "UL_MAIN".to_string(),
            vec![monthly_row_with_mv(0, 200.0, None)],
        )]),
        dir.path(),
    )
    .unwrap();
    write_monthly_results(
        "close-cmp",
        &BTreeMap::from([(
            "UL_MAIN".to_string(),
            vec![monthly_row_with_mv(0, 235.0, None)],
        )]),
        dir.path(),
    )
    .unwrap();

    let cmp = compare_runs_on_disk(DiskComparisonRequest {
        output_dir: dir.path(),
        compare_id: "cmp-ed-step".into(),
        baseline_run_id: "open-cmp",
        candidate_run_id: "close-cmp",
        baseline_scope: ComparisonScopeMetadata::default(),
        candidate_scope: ComparisonScopeMetadata::default(),
        alignments: &[],
        policy: &policy,
        claimed_single_driver: Some(ChangeDriverCategory::ValuationRuleEdition),
        isolated_rerun_id: None,
    })
    .unwrap();
    write_comparison_artifact(dir.path(), "cmp-ed-step", &cmp).unwrap();

    // Pass duplicate comparison_id twice to prove `#648` contribution_key deduplication.
    let rep = explain_movement_on_disk(DiskMovementRequest {
        output_dir: dir.path(),
        bridge_id: "bridge-cmp-ed".into(),
        opening_run_id: "open-cmp",
        closing_run_id: "close-cmp",
        comparison_ids: &["cmp-ed-step".into(), "cmp-ed-step".into()],
        allocation_method: BridgeAllocationMethod::ControlledReruns,
        interaction_convention: InteractionConvention::SequentialStepwise,
        comparison_population: "matched_inforce".into(),
        counterfactual_steps: vec![CounterfactualStepSpec {
            step_index: 1,
            driver: MovementDriverCategory::MethodologyChange,
            origin: ExperienceOrigin::Modeled,
            counterfactual_inputs: "edition_2027".into(),
            comparison_population: "matched_inforce".into(),
            step_run_id: Some("close-cmp".into()),
        }],
        unmeasured_drivers: vec![(
            MovementDriverCategory::PortfolioTransfer,
            "transfer extract unavailable".into(),
        )],
        extra_legs: Vec::new(),
        include_direct_monthly_rollforward: false,
        policy: &policy,
        residual_metric_id: "statutory_reserve".into(),
        residual_tolerance_override: None,
    })
    .unwrap();
    assert!(rep.all_passed(), "detail={}", rep.detail);
    assert!(rep.deduplicated_contribution_count >= 1);
    assert_eq!(rep.unmeasured_driver_count, 1);
    assert_eq!(rep.opening_run_id, "open-cmp");
    assert_eq!(rep.closing_run_id, "close-cmp");

    let saved = write_movement_artifact(dir.path(), "bridge-cmp-ed", &rep).unwrap();
    assert!(saved.exists());
    let reloaded = load_movement_artifact(dir.path(), "bridge-cmp-ed").unwrap();
    assert_eq!(reloaded, rep);

    let bad = write_movement_artifact(dir.path(), "../escape", &rep).unwrap_err();
    assert!(bad.contains("invalid replay run_id"));
}

#[test]
fn cumulative_stepwise_workspace_applies_ordered_driver_prefixes_and_telescopes_deltas() {
    let dir = tempfile::tempdir().unwrap();
    let policy = NumericalPolicy::default_policy();

    let open_cfg = serde_json::json!({
        "projection_date": "2026-01-01",
        "projection_months": 12,
        "contract_source": "csv",
        "contract_file": "inforce/policies.csv",
        "mortality_multiplier": 1.0,
        "valuation_elections": { "vm20_2027_transition": "prospective_only" }
    })
    .to_string();
    let close_cfg = serde_json::json!({
        "projection_date": "2026-01-01",
        "projection_months": 12,
        "contract_source": "csv",
        "contract_file": "inforce/policies.csv",
        "mortality_multiplier": 1.4,
        "valuation_elections": { "vm20_2027_transition": "retrospective_all" }
    })
    .to_string();
    let inforce = b"policy_id,product\nP1,ul_standard\n";
    let mort_open = b"age,qx\n40,0.001\n";
    let mort_close = b"age,qx\n40,0.002\n";
    let val_open = b"edition = \"2025\"\n";
    let val_close = b"edition = \"2027\"\n";

    write_replay_bundle(
        dir.path(),
        make_bundle_input(
            "step-open",
            &open_cfg,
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
                    "rates/mortality.csv",
                    mort_open,
                ),
                blob(
                    "val",
                    ArtifactRole::ValuationMethod,
                    "valuation/vm20.toml",
                    val_open,
                ),
            ],
        ),
    )
    .unwrap();
    write_replay_bundle(
        dir.path(),
        make_bundle_input(
            "step-close",
            &close_cfg,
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
                    "rates/mortality.csv",
                    mort_close,
                ),
                blob(
                    "val",
                    ArtifactRole::ValuationMethod,
                    "valuation/vm20.toml",
                    val_close,
                ),
            ],
        ),
    )
    .unwrap();

    // Prefix step 1: [MortalityAssumption] only.
    let ws1 = prepare_cumulative_stepwise_workspace(
        dir.path(),
        "step-open",
        "step-close",
        &[ChangeDriverCategory::MortalityAssumption],
        None,
    )
    .unwrap();
    let cfg1: serde_json::Value =
        serde_json::from_slice(&fs::read(&ws1.workspace.config_path).unwrap()).unwrap();
    assert_eq!(cfg1["mortality_multiplier"], 1.4);
    assert_eq!(
        cfg1["valuation_elections"]["vm20_2027_transition"],
        "prospective_only"
    );
    assert_eq!(
        fs::read(ws1.workspace.data_dir.join("rates/mortality.csv")).unwrap(),
        mort_close
    );
    assert_eq!(
        fs::read(ws1.workspace.data_dir.join("valuation/vm20.toml")).unwrap(),
        val_open
    );

    // Prefix step 2: [MortalityAssumption, ValuationRuleEdition] both active.
    let ws2 = prepare_cumulative_stepwise_workspace(
        dir.path(),
        "step-open",
        "step-close",
        &[
            ChangeDriverCategory::MortalityAssumption,
            ChangeDriverCategory::ValuationRuleEdition,
        ],
        None,
    )
    .unwrap();
    let cfg2: serde_json::Value =
        serde_json::from_slice(&fs::read(&ws2.workspace.config_path).unwrap()).unwrap();
    assert_eq!(cfg2["mortality_multiplier"], 1.4);
    assert_eq!(
        cfg2["valuation_elections"]["vm20_2027_transition"],
        "retrospective_all"
    );
    assert_eq!(
        fs::read(ws2.workspace.data_dir.join("valuation/vm20.toml")).unwrap(),
        val_close
    );

    // Reject empty & duplicate prefixes.
    assert!(
        prepare_cumulative_stepwise_workspace(dir.path(), "step-open", "step-close", &[], None)
            .unwrap_err()
            .contains("at least one driver")
    );
    assert!(
        prepare_cumulative_stepwise_workspace(
            dir.path(),
            "step-open",
            "step-close",
            &[
                ChangeDriverCategory::MortalityAssumption,
                ChangeDriverCategory::MortalityAssumption,
            ],
            None,
        )
        .unwrap_err()
        .contains("duplicate driver")
    );

    // Verify marginal step deltas telescope cleanly across persisted step outputs.
    for (id, val) in [("s0", 100.0), ("s1", 112.0), ("s2", 130.0)] {
        write_manifest(&sample_manifest(id, "2025"), dir.path()).unwrap();
        write_monthly_results(
            id,
            &BTreeMap::from([(
                "UL_MAIN".to_string(),
                vec![monthly_row_with_mv(12, val, None)],
            )]),
            dir.path(),
        )
        .unwrap();
    }
    let a0 = load_run_comparison_artifacts(dir.path(), "s0").unwrap();
    let a1 = load_run_comparison_artifacts(dir.path(), "s1").unwrap();
    let a2 = load_run_comparison_artifacts(dir.path(), "s2").unwrap();
    let mut legs = compute_stepwise_marginal_legs(
        &a0,
        &a1,
        1,
        MovementDriverCategory::AssumptionRevision,
        ExperienceOrigin::Observed,
        "step 1 mortality",
    );
    legs.extend(compute_stepwise_marginal_legs(
        &a1,
        &a2,
        2,
        MovementDriverCategory::MethodologyChange,
        ExperienceOrigin::Modeled,
        "step 2 methodology marginal",
    ));
    let bridge = explain_movement_on_disk(DiskMovementRequest {
        output_dir: dir.path(),
        bridge_id: "bridge-telescope".into(),
        opening_run_id: "s0",
        closing_run_id: "s2",
        comparison_ids: &[],
        allocation_method: BridgeAllocationMethod::ControlledReruns,
        interaction_convention: InteractionConvention::SequentialStepwise,
        comparison_population: "matched_inforce".into(),
        counterfactual_steps: vec![
            CounterfactualStepSpec {
                step_index: 1,
                driver: MovementDriverCategory::AssumptionRevision,
                origin: ExperienceOrigin::Observed,
                counterfactual_inputs: "mortality".into(),
                comparison_population: "matched_inforce".into(),
                step_run_id: Some("s1".into()),
            },
            CounterfactualStepSpec {
                step_index: 2,
                driver: MovementDriverCategory::MethodologyChange,
                origin: ExperienceOrigin::Modeled,
                counterfactual_inputs: "edition".into(),
                comparison_population: "matched_inforce".into(),
                step_run_id: Some("s2".into()),
            },
        ],
        unmeasured_drivers: Vec::new(),
        extra_legs: legs,
        include_direct_monthly_rollforward: false,
        policy: &policy,
        residual_metric_id: "statutory_reserve".into(),
        residual_tolerance_override: None,
    })
    .unwrap();
    assert!(bridge.all_passed(), "detail={}", bridge.detail);
    assert!((bridge.net_unexplained_residual - 0.0).abs() < 1e-12);
}
