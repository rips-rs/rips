//! End-to-end integration tests for `AlmOrchestrator` stochastic reserve
//! dispatch (`#299` `ENG-7`, `ENG-8`, `CORE-3` part 3):
//!   1. Heterogeneous `(product_key, gender, smoker)` policies inside a single
//!      block pack per-cell mortality & lapse tables into ONE whole-block
//!      `ReserveBatch` without splitting starting assets `A_0`.
//!   2. Parallel blocks routed through a shared `HybridDispatcher` enforce
//!      `local_stochastic_limit` atomically across threads without splitting
//!      any block's `ReserveBatch`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::scenario::ScenarioConfig;
use chrono::NaiveDate;
use flexible_engine::{
    FlexibleAssumptions, InnerLoopConfig, InnerLoopFrequency, InnerLoopValuation, PolicyOverrides,
    PolicyState, StochasticInnerConfig, UniversalLifeProduct,
};
use insurance_core::alm::reserve_dispatch::{
    BatchResult, LocalDispatcher, ReserveBatch, ReserveDispatcher,
};
use insurance_core::alm::{
    AlmOrchestrator, AlmRunConfig, AssetModel, AssetPortfolio, BlockProduct, BlockState,
    ContractState, CreditedRateStrategy, EconomicScenario, MonthlyEconomicData, PolicyStateEntry,
    PriorMonthEarned, SimpleAssetModel,
};

fn build_mortality_scaled(scale: f64) -> MortalityAssumptionSet {
    let min_age = 20u32;
    let max_age = 120u32;
    let max_policy_year = 100u32;
    let mut rates = Vec::with_capacity(((max_age - min_age + 1) * max_policy_year) as usize);
    for issue_age in min_age..=max_age {
        for year in 1..=max_policy_year {
            let attained_age = issue_age + year - 1;
            let q = (scale * 0.001 * 1.05_f64.powi(attained_age as i32 - 20)).min(0.95);
            rates.push(q);
        }
    }
    let table = MortalityTable::new(rates, min_age, max_age, max_policy_year, 0);
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    MortalityAssumptionSet::new(precomputed)
}

struct RecordingDispatcher {
    inner: LocalDispatcher,
    recorded: Mutex<Vec<ReserveBatch>>,
}

impl ReserveDispatcher for RecordingDispatcher {
    fn name(&self) -> &str {
        "recording-local"
    }

    fn has_gpu(&self) -> bool {
        true
    }

    fn dispatch(&self, batches: Vec<ReserveBatch>) -> Vec<BatchResult> {
        self.recorded
            .lock()
            .unwrap()
            .extend(batches.iter().cloned());
        self.inner.dispatch(batches)
    }
}

#[test]
fn alm_orchestrator_dispatches_heterogeneous_block_as_single_batch_with_per_cell_tables() {
    let mort_male_ns = build_mortality_scaled(1.0);
    let mort_female_sm = build_mortality_scaled(3.0);

    let key_m_ns = "UL_M_NS";
    let key_f_sm = "UL_F_SM";
    let prod_m = UniversalLifeProduct::new(key_m_ns, 45, 300_000.0, 2_400.0);
    let prod_f = UniversalLifeProduct::new(key_f_sm, 45, 300_000.0, 2_400.0);

    let mut products = HashMap::new();
    products.insert(key_m_ns.to_string(), Arc::new(BlockProduct::from(prod_m)));
    products.insert(key_f_sm.to_string(), Arc::new(BlockProduct::from(prod_f)));

    let recorder = Arc::new(RecordingDispatcher {
        inner: LocalDispatcher::with_worker_id("test-local-0"),
        recorded: Mutex::new(Vec::new()),
    });
    let orchestrator = AlmOrchestrator::new(products).with_reserve_dispatcher(recorder.clone());

    let start_date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let make_entry = |id: &str, key: &str| PolicyStateEntry {
        policy_id: id.to_string(),
        state: PolicyState::with_details(15_000.0, 300_000.0, 45),
        product_key: key.to_string(),
        product_id: "UL_CORE".to_string(),
        overrides: PolicyOverrides {
            face_amount: 300_000.0,
            annual_premium: 2_400.0,
            premium_mode: None,
            minimum_monthly_premium: None,
        },
        issue_date: start_date,
        vul_returns: None,
        contract: ContractState::None,
    };

    let mut blocks = vec![BlockState {
        block_id: "hetero_ul_block".to_string(),
        asset_portfolio: AssetPortfolio::new(30_000.0),
        policies: vec![
            make_entry("POL_M_NS", key_m_ns),
            make_entry("POL_F_SM", key_f_sm),
        ],
        credited_rates: BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_histories: BTreeMap::new(),
        credited_rate_history: Vec::new(),
        month_results: Vec::new(),
        dividend_scales: BTreeMap::new(),
    }];

    let mut template = ScenarioConfig::goes_style_prescribed();
    template.projection_months = 120;
    let stochastic = StochasticInnerConfig {
        num_scenarios: 16,
        seed: 777,
        cte_level: 0.70,
        scenario_template: template,
    };

    let mut inner_configs = HashMap::new();
    inner_configs.insert(
        key_m_ns.to_string(),
        InnerLoopConfig {
            frequency: InnerLoopFrequency::Annual,
            valuations: vec![InnerLoopValuation {
                basis_name: "statutory".to_string(),
                assumptions: FlexibleAssumptions::new(&mort_male_ns, 0.04).with_max_months(120),
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: true,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }],
            stochastic: Some(stochastic.clone()),
        },
    );
    inner_configs.insert(
        key_f_sm.to_string(),
        InnerLoopConfig {
            frequency: InnerLoopFrequency::Annual,
            valuations: vec![InnerLoopValuation {
                basis_name: "statutory".to_string(),
                assumptions: FlexibleAssumptions::new(&mort_female_sm, 0.04).with_max_months(120),
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: true,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }],
            stochastic: Some(stochastic),
        },
    );

    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(
        key_m_ns.to_string(),
        FlexibleAssumptions::new(&mort_male_ns, 0.04),
    );
    assumptions_by_product.insert(
        key_f_sm.to_string(),
        FlexibleAssumptions::new(&mort_female_sm, 0.04),
    );

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("hetero_ul_block".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("hetero_ul_block".to_string(), Box::new(PriorMonthEarned));

    let econ = EconomicScenario {
        months: (0..2)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: None,
                factor_values: Some([0.02, 0.01, 0.005]),
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    };
    let config = AlmRunConfig {
        projection_months: 1,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: start_date,
    };

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_configs),
        None,
    );

    let captured = recorder.recorded.lock().unwrap();
    assert!(
        !captured.is_empty(),
        "stochastic firing at m=0 must dispatch"
    );
    // Month 0 firing must emit ONE whole-block batch carrying both assumption cells via shared TableSet.
    let m0 = &captured[0];
    assert_eq!(m0.policies.len(), 2);
    assert!(
        m0.table_set_id.is_some(),
        "dispatched batch must carry content-addressed table_set_id"
    );
    assert!(
        m0.assumption_cells.is_empty(),
        "dispatched batch should elide inline assumption_cells when resolved_tables is populated"
    );
    let ts = m0
        .resolved_tables
        .as_ref()
        .expect("dispatched batch carries resolved TableSet");
    assert_eq!(ts.assumption_cells.len(), 2);
    assert_eq!(ts.assumption_cells[0].cell_key, key_m_ns);
    assert_eq!(ts.assumption_cells[1].cell_key, key_f_sm);
    assert_eq!(m0.policies[0].cell_index, 0);
    assert_eq!(m0.policies[1].cell_index, 1);
    assert_ne!(
        ts.assumption_cells[0].mortality_table, ts.assumption_cells[1].mortality_table,
        "distinct demographic cells must carry distinct qx curves"
    );

    let stat_res = result.block_results["hetero_ul_block"][0]
        .total_reserves
        .get("statutory")
        .copied()
        .unwrap_or(0.0);
    assert!(
        stat_res > 0.0,
        "statutory reserve must be positive, got {stat_res}"
    );
}

struct ReversingDispatcher {
    inner: LocalDispatcher,
}

impl ReserveDispatcher for ReversingDispatcher {
    fn name(&self) -> &str {
        "reversing-local"
    }

    fn has_gpu(&self) -> bool {
        true
    }

    fn dispatch(&self, batches: Vec<ReserveBatch>) -> Vec<BatchResult> {
        let mut results = self.inner.dispatch(batches);
        results.reverse();
        results
    }
}

/// Regression test: multi-basis dispatch MUST match `BatchResult`s to bases by
/// `result.batch_id`, never by position (a `HybridDispatcher` returns local
/// results ahead of remote results, which reorders batches).
#[test]
fn multi_basis_dispatch_matches_results_by_batch_id_even_when_reordered() {
    let mort_low = build_mortality_scaled(1.0);
    let mort_high = build_mortality_scaled(5.0);
    let pk = "UL_MULTI_BASIS";
    let prod = UniversalLifeProduct::new(pk, 45, 300_000.0, 2_400.0);
    let mut products = HashMap::new();
    products.insert(pk.to_string(), Arc::new(BlockProduct::from(prod)));

    let start_date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let make_blocks = || {
        vec![BlockState {
            block_id: "multi_basis_block".to_string(),
            asset_portfolio: AssetPortfolio::new(0.0),
            policies: vec![PolicyStateEntry {
                policy_id: "POL_1".to_string(),
                state: PolicyState::with_details(15_000.0, 300_000.0, 45),
                product_key: pk.to_string(),
                product_id: pk.to_string(),
                overrides: PolicyOverrides {
                    face_amount: 300_000.0,
                    annual_premium: 2_400.0,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: start_date,
                vul_returns: None,
                contract: ContractState::None,
            }],
            credited_rates: BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        }]
    };

    let mut template = ScenarioConfig::goes_style_prescribed();
    template.projection_months = 120;
    let stochastic = StochasticInnerConfig {
        num_scenarios: 16,
        seed: 42,
        cte_level: 0.70,
        scenario_template: template,
    };

    // Two bases with distinct mortality tables (1x vs 5x) so swapping them is immediately obvious.
    let mut inner_configs = HashMap::new();
    inner_configs.insert(
        pk.to_string(),
        InnerLoopConfig {
            frequency: InnerLoopFrequency::Annual,
            valuations: vec![
                InnerLoopValuation {
                    basis_name: "low_mort".to_string(),
                    assumptions: FlexibleAssumptions::new(&mort_low, 0.04)
                        .with_discount_rate(0.04)
                        .with_max_months(120),
                    reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: true,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                },
                InnerLoopValuation {
                    basis_name: "high_mort".to_string(),
                    assumptions: FlexibleAssumptions::new(&mort_high, 0.04)
                        .with_discount_rate(0.04)
                        .with_max_months(120),
                    reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: true,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                },
            ],
            stochastic: Some(stochastic),
        },
    );

    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(pk.to_string(), FlexibleAssumptions::new(&mort_low, 0.04));
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("multi_basis_block".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("multi_basis_block".to_string(), Box::new(PriorMonthEarned));

    let econ = EconomicScenario {
        months: (0..2)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: None,
                factor_values: Some([0.02, 0.01, 0.005]),
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    };
    let config = AlmRunConfig {
        projection_months: 1,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: start_date,
    };

    let orch_normal = AlmOrchestrator::new(products.clone())
        .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("normal")));
    let orch_reversed =
        AlmOrchestrator::new(products).with_reserve_dispatcher(Arc::new(ReversingDispatcher {
            inner: LocalDispatcher::with_worker_id("reversed"),
        }));

    let res_normal = orch_normal.run(
        &mut make_blocks(),
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_configs),
        None,
    );
    let res_reversed = orch_reversed.run(
        &mut make_blocks(),
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_configs),
        None,
    );

    let n_low = res_normal.block_results["multi_basis_block"][0].total_reserves["low_mort"];
    let n_high = res_normal.block_results["multi_basis_block"][0].total_reserves["high_mort"];
    let r_low = res_reversed.block_results["multi_basis_block"][0].total_reserves["low_mort"];
    let r_high = res_reversed.block_results["multi_basis_block"][0].total_reserves["high_mort"];

    assert!(
        n_high > n_low + 1_000.0,
        "5x mortality reserve ({n_high}) must significantly exceed 1x mortality reserve ({n_low})"
    );
    assert_eq!(
        r_low.to_bits(),
        n_low.to_bits(),
        "reordered BatchResults must still assign low_mort reserve to low_mort"
    );
    assert_eq!(
        r_high.to_bits(),
        n_high.to_bits(),
        "reordered BatchResults must still assign high_mort reserve to high_mort"
    );
}

/// Regression test: a mixed block containing both a kernel-eligible UL policy
/// and an ineligible UL policy must fall the ENTIRE block back to `FullEngine`
/// (preserving the block-level CTE instead of summing two separate CTEs, and
/// keeping `ReserveMovement.model_tier == FullEngine`).
#[test]
fn mixed_eligible_and_ineligible_ul_block_falls_back_whole_block_to_full_engine() {
    use actuarial_math::gpvad::ReserveModelTier;

    let mort = build_mortality_scaled(1.0);
    let key_elig = "UL_ELIG";
    let key_inelig = "UL_INELIG";

    let prod_elig = UniversalLifeProduct::new(key_elig, 45, 300_000.0, 2_400.0);
    let mut prod_inelig = UniversalLifeProduct::new(key_inelig, 45, 300_000.0, 2_400.0);
    // Triggers `gpu_kernel_unsupported_reason` without altering plain UL CPU math.
    prod_inelig.vul_default_proxy = Some(flexible_engine::product::VulProxy {
        tenor_months: 120,
        spread: 0.02,
    });

    let mut products = HashMap::new();
    products.insert(
        key_elig.to_string(),
        Arc::new(BlockProduct::from(prod_elig)),
    );
    products.insert(
        key_inelig.to_string(),
        Arc::new(BlockProduct::from(prod_inelig)),
    );

    let start_date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let make_blocks = || {
        vec![BlockState {
            block_id: "mixed_block".to_string(),
            asset_portfolio: AssetPortfolio::new(30_000.0),
            policies: vec![
                PolicyStateEntry {
                    policy_id: "POL_ELIG".to_string(),
                    state: PolicyState::with_details(15_000.0, 300_000.0, 45),
                    product_key: key_elig.to_string(),
                    product_id: key_elig.to_string(),
                    overrides: PolicyOverrides {
                        face_amount: 300_000.0,
                        annual_premium: 2_400.0,
                        premium_mode: None,
                        minimum_monthly_premium: None,
                    },
                    issue_date: start_date,
                    vul_returns: None,
                    contract: ContractState::None,
                },
                PolicyStateEntry {
                    policy_id: "POL_INELIG".to_string(),
                    state: PolicyState::with_details(15_000.0, 300_000.0, 45),
                    product_key: key_inelig.to_string(),
                    product_id: key_inelig.to_string(),
                    overrides: PolicyOverrides {
                        face_amount: 300_000.0,
                        annual_premium: 2_400.0,
                        premium_mode: None,
                        minimum_monthly_premium: None,
                    },
                    issue_date: start_date,
                    vul_returns: None,
                    contract: ContractState::None,
                },
            ],
            credited_rates: BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        }]
    };

    let mut template = ScenarioConfig::goes_style_prescribed();
    template.projection_months = 120;
    let stochastic = StochasticInnerConfig {
        num_scenarios: 16,
        seed: 99,
        cte_level: 0.70,
        scenario_template: template,
    };

    let make_il = || InnerLoopConfig {
        frequency: InnerLoopFrequency::Annual,
        valuations: vec![InnerLoopValuation {
            basis_name: "statutory".to_string(),
            assumptions: FlexibleAssumptions::new(&mort, 0.04).with_max_months(120),
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: true,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        stochastic: Some(stochastic.clone()),
    };
    let mut inner_configs = HashMap::new();
    inner_configs.insert(key_elig.to_string(), make_il());
    inner_configs.insert(key_inelig.to_string(), make_il());

    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(key_elig.to_string(), FlexibleAssumptions::new(&mort, 0.04));
    assumptions_by_product.insert(
        key_inelig.to_string(),
        FlexibleAssumptions::new(&mort, 0.04),
    );

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("mixed_block".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("mixed_block".to_string(), Box::new(PriorMonthEarned));

    let econ = EconomicScenario {
        months: (0..2)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: None,
                factor_values: Some([0.02, 0.01, 0.005]),
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    };
    let config = AlmRunConfig {
        projection_months: 1,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: start_date,
    };

    let recorder = Arc::new(RecordingDispatcher {
        inner: LocalDispatcher::with_worker_id("mixed-test"),
        recorded: Mutex::new(Vec::new()),
    });
    let orch_disp =
        AlmOrchestrator::new(products.clone()).with_reserve_dispatcher(recorder.clone());
    let orch_cpu = AlmOrchestrator::new(products);

    let res_disp = orch_disp.run(
        &mut make_blocks(),
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_configs),
        None,
    );
    let res_cpu = orch_cpu.run(
        &mut make_blocks(),
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_configs),
        None,
    );

    assert!(
        recorder.recorded.lock().unwrap().is_empty(),
        "mixed block must NOT dispatch partial subset to GPU kernel"
    );
    let disp_stat = res_disp.block_results["mixed_block"][0].total_reserves["statutory"];
    let cpu_stat = res_cpu.block_results["mixed_block"][0].total_reserves["statutory"];
    assert_eq!(
        disp_stat.to_bits(),
        cpu_stat.to_bits(),
        "mixed block must match single block-level CPU CTE to the bit"
    );
    let prov = orch_disp
        .stochastic_reserve_provenance()
        .expect("provenance lock");
    assert!(
        prov.values()
            .all(|p| p.model_tier == ReserveModelTier::FullEngine),
        "mixed block fallback must never record SimplifiedKernel provenance: {prov:?}"
    );
    for m in &res_disp.block_results["mixed_block"] {
        for (basis, mv) in &m.reserve_movements {
            assert_eq!(
                mv.model_tier,
                ReserveModelTier::FullEngine,
                "mixed block fallback must never tag movement for basis '{basis}' as SimplifiedKernel"
            );
        }
    }
    assert!(
        res_disp
            .diagnostics
            .iter()
            .any(|d| d.message.contains("routing entire block to FullEngine")),
        "mixed block fallback must emit a diagnostic warning"
    );
}

/// Regression test: a fully dispatched UL block with stochastic duration
/// enabled MUST still compute a valid `liability_duration` (scenario sets must
/// not be skipped when `stochastic_duration` or `key_rate` is active).
#[test]
fn dispatched_ul_block_preserves_stochastic_liability_duration() {
    use flexible_engine::reserve_recipe::{
        ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec, ReserveRecipe, ValuationPremiumSpec,
    };
    use insurance_core::alm::{StochasticDurationConfig, YieldCurve};

    let mort = build_mortality_scaled(1.0);
    let pk = "UL_SDUR";
    let prod = UniversalLifeProduct::new(pk, 45, 300_000.0, 0.0);
    let mut products = HashMap::new();
    products.insert(pk.to_string(), Arc::new(BlockProduct::from(prod)));

    let start_date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let make_blocks = || {
        vec![BlockState {
            block_id: "sdur_ul_block".to_string(),
            asset_portfolio: AssetPortfolio::new(150_000.0),
            policies: vec![PolicyStateEntry {
                policy_id: "POL_SDUR".to_string(),
                state: PolicyState::with_details(120_000.0, 300_000.0, 45),
                product_key: pk.to_string(),
                product_id: pk.to_string(),
                overrides: PolicyOverrides {
                    face_amount: 300_000.0,
                    annual_premium: 0.0,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: start_date,
                vul_returns: None,
                contract: ContractState::None,
            }],
            credited_rates: BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        }]
    };

    let mut template = ScenarioConfig::goes_style_prescribed();
    template.projection_months = 24;
    let stochastic = StochasticInnerConfig {
        num_scenarios: 8,
        seed: 123,
        cte_level: 0.70,
        scenario_template: template,
    };

    let recipe = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: false,
            naer_config: None,
        },
        ..Default::default()
    };

    let mut inner_configs = HashMap::new();
    inner_configs.insert(
        pk.to_string(),
        InnerLoopConfig {
            frequency: InnerLoopFrequency::Annual,
            valuations: vec![InnerLoopValuation {
                basis_name: "best_estimate".to_string(),
                assumptions: FlexibleAssumptions::new(&mort, 0.04)
                    .with_discount_rate(0.04)
                    .with_max_months(120),
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: Some(0.0),
                floor_at_zero: false,
                recipe: Some(recipe),
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }],
            stochastic: Some(stochastic),
        },
    );

    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(pk.to_string(), FlexibleAssumptions::new(&mort, 0.04));
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("sdur_ul_block".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("sdur_ul_block".to_string(), Box::new(PriorMonthEarned));

    let econ = EconomicScenario {
        months: (0..2)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: Some(YieldCurve::new(vec![(12, 0.04), (120, 0.04), (360, 0.04)])),
                factor_values: Some([0.02, 0.01, 0.005]),
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    };
    let config = AlmRunConfig {
        projection_months: 1,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: start_date,
    };

    let sdur_cfg = StochasticDurationConfig {
        tolerance_years: 0.5,
        min_scenarios: 2,
        max_scenarios: 8,
        from_month: 0,
        effective: None,
        key_rate: None,
    };
    let recorder = Arc::new(RecordingDispatcher {
        inner: LocalDispatcher::with_worker_id("sdur-test"),
        recorded: Mutex::new(Vec::new()),
    });
    let orch_disp = AlmOrchestrator::new(products.clone())
        .with_reserve_dispatcher(recorder.clone())
        .with_stochastic_duration(sdur_cfg.clone());
    let orch_cpu = AlmOrchestrator::new(products).with_stochastic_duration(sdur_cfg);

    let res_disp = orch_disp.run(
        &mut make_blocks(),
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_configs),
        None,
    );
    let res_cpu = orch_cpu.run(
        &mut make_blocks(),
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_configs),
        None,
    );

    assert!(
        !recorder.recorded.lock().unwrap().is_empty(),
        "UL block must actually be dispatched via ReserveDispatcher"
    );
    let dur_disp = res_disp.block_results["sdur_ul_block"][0]
        .ending_asset_portfolio
        .liability_duration;
    let dur_cpu = res_cpu.block_results["sdur_ul_block"][0]
        .ending_asset_portfolio
        .liability_duration;
    assert!(
        dur_disp.is_some_and(|d| d.is_finite() && d > 0.0),
        "dispatched UL block must preserve stochastic liability_duration, got {dur_disp:?}"
    );
    assert_eq!(
        dur_disp.map(f64::to_bits),
        dur_cpu.map(f64::to_bits),
        "dispatched UL block stochastic liability_duration must match CPU reference"
    );
    assert!(
        res_disp.diagnostics.iter().any(|d| d.category
            == insurance_core::diagnostics::DiagnosticCategory::StochasticDurationResolved),
        "dispatched UL block must emit StochasticDurationResolved diagnostic"
    );
}
