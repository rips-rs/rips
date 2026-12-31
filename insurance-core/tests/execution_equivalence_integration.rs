//! Integration tests for `#643` (`EQV`) execution-path equivalence and scenario identity.

use std::collections::{BTreeMap, HashMap, HashSet};

use actuarial_math::common::{
    BalanceKind, ControlCatalog, ControlCheckInput, ControlOutcome, EQUIVALENCE_EVIDENCE_KEY,
    EquivalenceComparisonMode, EquivalenceObservation, EquivalenceObservationKey, EvidenceBag,
    ExecutionPathKind, ExecutionRouteRecord, NumericalPolicy, PolicyMonthContractValueObservation,
    PublicationStatus, ResultQuality, compare_execution_paths, derive_publication_status,
    evaluate_execution_equivalence,
};
use actuarial_math::gpu::gpu_probe;
use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};
use flexible_engine::FlexibleAssumptions;
use insurance_core::alm::asset_model::SimpleAssetModel;
use insurance_core::alm::credited_rate::PriorMonthEarned;
use insurance_core::alm::scenario_runner::ScenarioRunner;
use insurance_core::alm::types::{
    AlmRunResult, AssetPortfolio, BlockCashFlows, MonthlyBlockResult,
};
use insurance_core::alm::{AlmOrchestrator, AlmParallelConfig, AssetModel, CreditedRateStrategy};
use insurance_core::equivalence_runner::{
    DEFAULT_EQUIVALENCE_BASIS, DEFAULT_EQUIVALENCE_BLOCK_ID, build_default_policy_portfolio,
    build_equivalence_lapse, build_equivalence_mortality, run_default_equivalence_suite,
    run_out_of_order_scenario_routes, run_policy_and_batch_routes,
};

fn test_policy() -> NumericalPolicy {
    NumericalPolicy::default_policy()
}

fn minimal_alm_result(av: f64) -> AlmRunResult {
    let m0 = MonthlyBlockResult {
        month: 0,
        credited_rate: 0.04,
        earned_rate: 0.04,
        cash_flows: BlockCashFlows::default(),
        ending_asset_portfolio: AssetPortfolio::new(av),
        total_account_value: av,
        total_reserves: Default::default(),
        reserve_movements: Default::default(),
        total_policy_loans: 0.0,
        total_face_amount: 100_000.0,
        total_surrender_value: av,
        total_guaranteed_cash_value: 0.0,
        total_side_fund: 0.0,
        total_side_fund_owed: 0.0,
        par_wl: Default::default(),
        by_product: Default::default(),
        policy_count: 1,
        total_eom_inforce: 1.0,
        realized_gains: 0.0,
        va_greeks: None,
        ul_greeks: None,
        hedge_attribution: None,
        reinsurance: None,
    };
    AlmRunResult {
        block_results: std::collections::HashMap::from([(
            DEFAULT_EQUIVALENCE_BLOCK_ID.into(),
            vec![m0],
        )]),
        elapsed: std::time::Duration::from_millis(1),
        reconcile_elapsed: std::time::Duration::ZERO,
        reserve_elapsed: std::time::Duration::ZERO,
        reserve_timing_split: Default::default(),
        block_month_elapsed: std::time::Duration::ZERO,
        liability_step_elapsed: std::time::Duration::ZERO,
        assurance_capture_elapsed: std::time::Duration::ZERO,
        reconciliation_elapsed: std::time::Duration::ZERO,
        diagnostics: Vec::new(),
        diagnostic_summary: Default::default(),
        monthly_diagnostic_counts: Default::default(),
        audit_expected_reserve_units: Vec::new(),
        audit_produced_reserve_observations: Vec::new(),
        executed_krd_method: None,
        krd_optimization: Default::default(),
        hedge_summary: Default::default(),
        reinsurance_summary: Default::default(),
        population_observations: Vec::new(),
        population_verification: None,
        contract_value_observations: Vec::new(),
        contract_value_verification: None,
        reinsurance_observations: Vec::new(),
        reinsurance_verification: None,
        reserve_coverage_verification: None,
        asset_verification: None,
        gpu_routing: None,
        gpu_routing_unavailable: false,
        assurance_timing: Default::default(),
    }
}

#[test]
fn out_of_order_scenarios_21_3_8_retain_distinct_hedge_curves_and_reject_dropped_or_duplicated_ids()
{
    let policy = test_policy();
    let scenario_routes =
        run_out_of_order_scenario_routes().expect("out-of-order scenario routes succeed");

    let cmp = compare_execution_paths(
        &scenario_routes.baseline.route.route_id,
        &scenario_routes.baseline.observations,
        &scenario_routes.out_of_order.route,
        &scenario_routes.out_of_order.observations,
        EquivalenceComparisonMode::BitIdenticalF64,
        &policy,
    )
    .expect("compare_execution_paths succeeds");
    assert!(
        cmp.passed,
        "out-of-order [21,3,8] failed: {:?}",
        cmp.failure_reasons
    );
    assert_eq!(cmp.coverage.matched_count, cmp.coverage.baseline_count);
    assert_eq!(cmp.coverage.candidate_count, cmp.coverage.baseline_count);
    assert!(cmp.coverage.duplicate_keys_baseline.is_empty());
    assert!(cmp.coverage.duplicate_keys_candidate.is_empty());
    assert_eq!(cmp.first_divergence, None);

    // Distinct per-scenario PV curves (2% -> 5% -> 9%) must be preserved without merging/cross-talk.
    let unhedged_by_id: BTreeMap<u32, f64> = scenario_routes
        .out_of_order
        .observations
        .iter()
        .filter(|o| o.key.metric_id == "unhedged_guarantee_cost_pv")
        .map(|o| (o.key.scenario_index, o.value))
        .collect();
    assert_eq!(unhedged_by_id.len(), 3);
    let pv_3 = unhedged_by_id[&3];
    let pv_8 = unhedged_by_id[&8];
    let pv_21 = unhedged_by_id[&21];
    assert!(
        pv_3 > pv_8 && pv_8 > pv_21,
        "expected pv_3({pv_3}) > pv_8({pv_8}) > pv_21({pv_21})"
    );

    // Defect 1: dropped scenario 8 fails pre-numerically in both compare_execution_paths and ScenarioRunner.
    let dropped_obs: Vec<_> = scenario_routes
        .out_of_order
        .observations
        .iter()
        .filter(|o| o.key.scenario_index != 8)
        .cloned()
        .collect();
    let dropped_cmp = compare_execution_paths(
        &scenario_routes.baseline.route.route_id,
        &scenario_routes.baseline.observations,
        &scenario_routes.out_of_order.route,
        &dropped_obs,
        EquivalenceComparisonMode::BitIdenticalF64,
        &policy,
    )
    .expect("dropped scenario produces structured failure");
    assert!(!dropped_cmp.passed);
    assert!(dropped_cmp.coverage.candidate_count < dropped_cmp.coverage.baseline_count);
    assert_eq!(dropped_cmp.matched_evaluated, 0);

    // Defect 2: duplicate scenario 21 fails pre-numerically.
    let mut dup_obs = scenario_routes.out_of_order.observations.clone();
    if let Some(first_21) = dup_obs.iter().find(|o| o.key.scenario_index == 21).cloned() {
        dup_obs.push(first_21);
    }
    let dup_cmp = compare_execution_paths(
        &scenario_routes.baseline.route.route_id,
        &scenario_routes.baseline.observations,
        &scenario_routes.out_of_order.route,
        &dup_obs,
        EquivalenceComparisonMode::BitIdenticalF64,
        &policy,
    )
    .expect("duplicate scenario produces structured failure");
    assert!(!dup_cmp.passed);
    assert!(!dup_cmp.coverage.duplicate_keys_candidate.is_empty());
    assert_eq!(dup_cmp.matched_evaluated, 0);

    // Defect 3: swapped curve classification between scenario 3 and 21 fails before numeric diff.
    let mut swapped_cls_obs = scenario_routes.out_of_order.observations.clone();
    for obs in &mut swapped_cls_obs {
        if obs.key.scenario_index == 3 {
            obs.classification = Some("curve_rf_900bps".to_string());
        } else if obs.key.scenario_index == 21 {
            obs.classification = Some("curve_rf_200bps".to_string());
        }
    }
    let swapped_cmp = compare_execution_paths(
        &scenario_routes.baseline.route.route_id,
        &scenario_routes.baseline.observations,
        &scenario_routes.out_of_order.route,
        &swapped_cls_obs,
        EquivalenceComparisonMode::BitIdenticalF64,
        &policy,
    )
    .expect("classification mismatch produces structured failure");
    assert!(!swapped_cmp.passed);

    // Direct ScenarioRunner reducer guard on dropped (missing 8) and duplicate (21).
    let scenarios: Vec<GeneratedScenario> = [3u32, 8, 21]
        .into_iter()
        .map(|id| GeneratedScenario {
            scenario_index: id,
            months: vec![GeneratedMonth {
                month: 0,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: vec![(3, 0.04)],
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.0; 3],
                derived: Vec::new(),
            }],
        })
        .collect();
    assert!(
        ScenarioRunner::reduce_completed_outcomes(
            &scenarios,
            Some(DEFAULT_EQUIVALENCE_BASIS),
            [
                (21, minimal_alm_result(100.0)),
                (3, minimal_alm_result(100.0))
            ],
        )
        .is_err()
    );
    assert!(
        ScenarioRunner::reduce_completed_outcomes(
            &scenarios,
            Some(DEFAULT_EQUIVALENCE_BASIS),
            [
                (21, minimal_alm_result(100.0)),
                (21, minimal_alm_result(100.0)),
                (3, minimal_alm_result(100.0)),
            ],
        )
        .is_err()
    );
}

#[test]
fn shuffled_policies_varied_batches_and_single_vs_grouped_preserve_bit_identity_and_pinpoint_first_divergence()
 {
    let policy = test_policy();
    let batch_routes = run_policy_and_batch_routes().expect("policy batch routes succeed");
    assert_eq!(batch_routes.candidates.len(), 4);

    for (candidate, mode) in &batch_routes.candidates {
        let cmp = compare_execution_paths(
            &batch_routes.baseline.route.route_id,
            &batch_routes.baseline.observations,
            &candidate.route,
            &candidate.observations,
            *mode,
            &policy,
        )
        .expect("route comparison succeeds");
        assert!(
            cmp.passed,
            "route `{}` diverged from sequential baseline: {:?}",
            candidate.route.route_id, cmp.failure_reasons
        );
        assert_eq!(cmp.coverage.matched_count, cmp.coverage.baseline_count);
        assert_eq!(cmp.coverage.candidate_count, cmp.coverage.baseline_count);
        assert_eq!(cmp.first_divergence, None);
    }

    // Inject +0.01 divergence on policy `"UL_17"` in month `3` for `eom_account_value`
    // and assert `first_divergence` pinpoints the exact key.
    let (shuffled_candidate, _) = &batch_routes.candidates[0];
    let mut perturbed_obs = shuffled_candidate.observations.clone();
    let target = perturbed_obs
        .iter_mut()
        .find(|o| {
            o.key.contract_id == "UL_17"
                && o.key.month == 3
                && o.key.metric_id == "eom_account_value"
        })
        .expect("UL_17 month 3 eom_account_value exists");
    target.value += 0.01;

    let cmp = compare_execution_paths(
        &batch_routes.baseline.route.route_id,
        &batch_routes.baseline.observations,
        &shuffled_candidate.route,
        &perturbed_obs,
        EquivalenceComparisonMode::BitIdenticalF64,
        &policy,
    )
    .expect("perturbed comparison returns structured record");
    assert!(!cmp.passed);
    let div = cmp
        .first_divergence
        .as_ref()
        .expect("first_divergence populated");
    assert_eq!(div.key.contract_id, "UL_17");
    assert_eq!(div.key.month, 3);
    assert_eq!(div.key.metric_id, "eom_account_value");
    let c_val = div.candidate_value.expect("candidate_value present");
    let b_val = div.baseline_value.expect("baseline_value present");
    assert!(((c_val - b_val) - 0.01).abs() < 1e-9);
}

#[test]
fn default_suite_publishes_unavailable_hardware_gaps_and_refuses_cpu_fallback_for_gpu() {
    let policy = test_policy();
    let report =
        run_default_equivalence_suite(&policy).expect("default equivalence suite succeeds");
    assert!(
        report.all_passed(),
        "suite failures: {:?}",
        report.coverage_gaps
    );

    let probed_gpu = gpu_probe().is_some();
    for cmp in &report.comparisons {
        assert!(cmp.passed);
    }
    assert!(!report.routes.is_empty());
    for route in &report.routes {
        assert_eq!(route.accelerator_available, probed_gpu);
    }

    let gap_paths: HashSet<ExecutionPathKind> =
        report.coverage_gaps.iter().map(|g| g.path).collect();
    assert!(gap_paths.contains(&ExecutionPathKind::GpuWgpuF32));
    assert!(gap_paths.contains(&ExecutionPathKind::RemoteWorker));
    for gap in &report.coverage_gaps {
        assert_eq!(gap.status, "not_evaluated_unavailable");
    }

    // A CPU fallback pretending to execute a requested GpuWgpuF32 route must be refused.
    let routes = run_policy_and_batch_routes().expect("policy routes succeed");
    let mut forged_gpu_fallback = routes.candidates[0].0.route.clone();
    forged_gpu_fallback.route_id = "forged_gpu_fallback".to_string();
    forged_gpu_fallback.requested_path = ExecutionPathKind::GpuWgpuF32;
    forged_gpu_fallback.actual_path = ExecutionPathKind::CpuSequential;
    forged_gpu_fallback.fallback_occurred = true;
    forged_gpu_fallback.fallback_reason = Some("silently fell back to CPU".to_string());
    assert!(forged_gpu_fallback.is_disallowed_fallback());

    let fallback_report = evaluate_execution_equivalence(
        &routes.baseline.route,
        &routes.baseline.observations,
        &[(
            &forged_gpu_fallback,
            &routes.candidates[0].0.observations,
            EquivalenceComparisonMode::BitIdenticalF64,
        )],
        &[ExecutionPathKind::GpuWgpuF32],
        &policy,
    )
    .expect("evaluation captures disallowed fallback");
    assert!(!fallback_report.all_passed());
}

#[test]
fn missing_equivalence_evidence_forces_not_evaluated_and_blocked_under_catalog() {
    let catalog = ControlCatalog::current();
    assert_eq!(catalog.catalog_version, "2026.12.19");
    assert_eq!(catalog.controls.len(), 61);

    let mut evidence = EvidenceBag::new();
    let mut inputs = BTreeMap::new();
    for def in &catalog.controls {
        for req in &def.required_evidence {
            if req != EQUIVALENCE_EVIDENCE_KEY {
                evidence.insert(req.clone());
            }
        }
        inputs.insert(
            def.control_id.clone(),
            ControlCheckInput::Evaluate(ControlOutcome::Passed),
        );
    }

    let missing_report = catalog.evaluate(&inputs, &evidence);
    let eqv_eval = missing_report
        .evaluations
        .iter()
        .find(|e| e.control_id == "EQV-01")
        .expect("EQV-01 present");
    assert!(matches!(
        eqv_eval.outcome,
        ControlOutcome::NotEvaluated { .. }
    ));
    assert!(
        eqv_eval
            .missing_evidence
            .contains(&EQUIVALENCE_EVIDENCE_KEY.to_string())
    );
    assert_eq!(
        derive_publication_status(ResultQuality::Completed, &missing_report, None),
        PublicationStatus::Blocked
    );

    evidence.insert(EQUIVALENCE_EVIDENCE_KEY);
    let complete_report = catalog.evaluate(&inputs, &evidence);
    let eqv_passed = complete_report
        .evaluations
        .iter()
        .find(|e| e.control_id == "EQV-01")
        .expect("EQV-01 present");
    assert_eq!(eqv_passed.outcome, ControlOutcome::Passed);
    assert_eq!(
        derive_publication_status(ResultQuality::Completed, &complete_report, None),
        PublicationStatus::Eligible
    );
}

#[test]
fn sequential_and_parallel_alm_contract_value_reconciliation_are_bit_identical() {
    let policy = test_policy();
    let mortality = build_equivalence_mortality();
    let lapse = build_equivalence_lapse().expect("lapse builds");
    let base_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_lapse(&lapse);
    let (products, block, run_config) = build_default_policy_portfolio();
    let assumptions: HashMap<String, FlexibleAssumptions<'_>> = products
        .keys()
        .map(|k| (k.clone(), base_assumptions.clone()))
        .collect();
    let asset_models: HashMap<String, Box<dyn AssetModel>> =
        HashMap::from([(block.block_id.clone(), Box::new(SimpleAssetModel) as _)]);
    let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
        HashMap::from([(block.block_id.clone(), Box::new(PriorMonthEarned) as _)]);

    let seq_res =
        AlmOrchestrator::with_parallel_config(products.clone(), AlmParallelConfig::sequential())
            .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit)
            .run(
                &mut [block.clone()],
                &run_config,
                &asset_models,
                &strategies,
                &assumptions,
                None,
                None,
            );
    let par_res = AlmOrchestrator::with_parallel_config(
        products,
        AlmParallelConfig {
            block_parallel_threshold: 1,
            policy_parallel_threshold: 1,
        },
    )
    .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit)
    .run(
        &mut [block],
        &run_config,
        &asset_models,
        &strategies,
        &assumptions,
        None,
        None,
    );

    let seq_cv = seq_res
        .contract_value_verification
        .as_ref()
        .expect("seq contract_value_verification");
    let par_cv = par_res
        .contract_value_verification
        .as_ref()
        .expect("par contract_value_verification");
    assert!(seq_cv.all_passed(), "seq failures: {:?}", seq_cv.exceptions);
    assert!(par_cv.all_passed(), "par failures: {:?}", par_cv.exceptions);
    assert!(seq_cv.policy_month_count > 0);
    assert_eq!(seq_cv.policy_month_count, par_cv.policy_month_count);
    assert_eq!(seq_cv, par_cv);

    let to_eqv = |obs: &[PolicyMonthContractValueObservation]| -> Vec<EquivalenceObservation> {
        obs.iter()
            .map(|o| {
                let closing_av = o
                    .accounts
                    .iter()
                    .find(|a| a.balance_kind == BalanceKind::AccountValue)
                    .map_or(0.0, |a| a.closing);
                EquivalenceObservation {
                    key: EquivalenceObservationKey {
                        contract_id: o.policy_id.clone(),
                        block_id: o.block_id.clone(),
                        basis: DEFAULT_EQUIVALENCE_BASIS.to_string(),
                        scenario_index: o.scenario_id as u32,
                        month: o.month,
                        metric_id: "contract_value_closing_av".to_string(),
                    },
                    classification: None,
                    value: closing_av,
                }
            })
            .collect()
    };
    let seq_eqv = to_eqv(&seq_res.contract_value_observations);
    let par_eqv = to_eqv(&par_res.contract_value_observations);
    let par_route = ExecutionRouteRecord {
        route_id: "cpu_par_cv".to_string(),
        requested_path: ExecutionPathKind::CpuRayonParallel,
        actual_path: ExecutionPathKind::CpuRayonParallel,
        accelerator_available: gpu_probe().is_some(),
        remote_worker_available: false,
        fallback_occurred: false,
        fallback_reason: None,
        kernel_id: None,
        model_tier: Some("cpu_f64_alm_v1".to_string()),
        precision: "f64".to_string(),
        batch_size: None,
        worker_count: Some(1),
        thread_count: None,
        shuffled_order: false,
    };
    let cmp = compare_execution_paths(
        "cpu_seq_cv",
        &seq_eqv,
        &par_route,
        &par_eqv,
        EquivalenceComparisonMode::BitIdenticalF64,
        &policy,
    )
    .expect("EQV comparison succeeds");
    assert!(cmp.passed, "CV EQV failed: {:?}", cmp.failure_reasons);
    assert_eq!(cmp.first_divergence, None);
}
