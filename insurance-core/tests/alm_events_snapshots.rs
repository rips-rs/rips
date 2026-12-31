//! Integration tests for ALM per-handler event interest (`AlmEventKind` /
//! `AlmEventHandler::wants`) and linear `O(M)` monthly snapshot storage of
//! `sale_events` and `dynamic_events` across retained `MonthlyBlockResult`s.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use chrono::NaiveDate;
use flexible_engine::{FlexibleAssumptions, PolicyOverrides, PolicyState, UniversalLifeProduct};
use insurance_core::alm::events::AlmEventKind;
use insurance_core::alm::{
    AllocationBucket, AllocationRule, AlmEvent, AlmEventHandler, AlmOrchestrator,
    AlmParallelConfig, AlmRunConfig, AssetClassSpec, AssetModel, AssetPortfolio, BlockProduct,
    BlockState, BondHolding, BondPortfolioAssetModel, CashFlowStructure, CashTargetMethod,
    ContractState, CreditedRateStrategy, DynamicStrategyConfig, EconomicScenario,
    LiquidationConfig, LiquidityTier, MonthlyEconomicData, PolicyStateEntry, PriorMonthEarned,
    ReinvestmentStrategy, TenorSpread, Trigger, TriggerMetric, TriggerOp, YieldCurve,
};

fn build_mortality() -> MortalityAssumptionSet {
    let min_age = 20u32;
    let max_age = 120u32;
    let max_policy_year = 100u32;
    let num_ages = max_age - min_age + 1;
    let mut rates = Vec::with_capacity((num_ages * max_policy_year) as usize);
    for issue_age in min_age..=max_age {
        for year in 1..=max_policy_year {
            let attained_age = issue_age + year - 1;
            let q = (0.002 * 1.05_f64.powi(attained_age as i32 - 20)).min(1.0);
            rates.push(q);
        }
    }
    let table = MortalityTable::new(rates, min_age, max_age, max_policy_year, 0);
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    MortalityAssumptionSet::new(precomputed)
}

struct BlockMonthOnlyHandler {
    block_month_count: AtomicUsize,
    unexpected_count: AtomicUsize,
}

impl BlockMonthOnlyHandler {
    fn new() -> Self {
        Self {
            block_month_count: AtomicUsize::new(0),
            unexpected_count: AtomicUsize::new(0),
        }
    }
}

impl AlmEventHandler for BlockMonthOnlyHandler {
    fn wants(&self, kind: AlmEventKind) -> bool {
        matches!(kind, AlmEventKind::BlockMonthCompleted)
    }

    fn on_event(&self, event: &AlmEvent) {
        match event {
            AlmEvent::BlockMonthCompleted { .. } => {
                self.block_month_count.fetch_add(1, Ordering::SeqCst);
            }
            _ => {
                self.unexpected_count.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
}

#[test]
fn narrowed_handler_and_linear_sale_and_dynamic_snapshots_preserve_audit_invariants() {
    let mortality = build_mortality();
    let product_key = "UL_CORE6";
    let product = UniversalLifeProduct::new(product_key, 45, 500_000.0, 6_000.0);
    let mut products = HashMap::new();
    products.insert(
        product_key.to_string(),
        Arc::new(BlockProduct::from(product)),
    );

    let mut orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
    let handler = Arc::new(BlockMonthOnlyHandler::new());
    orchestrator.add_event_handler(handler.clone());

    let start_date = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();

    // Block 0: premium-less policies bleeding death claims against a sellable bond
    // so forced sales fire on EVERY month (exercising cumulative `sale_events`).
    let mut sale_block = BlockState {
        block_id: "blk_sales".to_string(),
        asset_portfolio: AssetPortfolio::with_bonds(
            0.0,
            vec![BondHolding {
                holding_id: "SELLABLE_LOT".to_string(),
                par_value: 200_000.0,
                coupon_rate: 0.0,
                remaining_months: 60,
                purchase_yield: 0.0,
                rating: "2".to_string(),
                asset_class: "liquid_corp".to_string(),
                purchase_spread: 0.0,
                purchase_month: 0,
                default_charge: 0.0,
                expense_charge: 0.0,
                reset_interval_months: None,
                pik_fraction: 0.0,
                pik_rate_trigger: None,
            }],
        ),
        policies: vec![PolicyStateEntry {
            policy_id: "S1".to_string(),
            state: PolicyState::with_details(10_000.0, 500_000.0, 45),
            product_key: product_key.to_string(),
            product_id: product_key.to_string(),
            overrides: PolicyOverrides {
                face_amount: 500_000.0,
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
        credited_rate_history: Vec::new(),
        credited_rate_histories: BTreeMap::new(),
        dividend_scales: Default::default(),
        month_results: Vec::new(),
    };
    sale_block.asset_portfolio.book_value = 200_000.0;

    // Block 1: premium-paying block with oscillating short rate so `dynamic_events`
    // records rule-selection changes across multiple months.
    let dyn_block = BlockState {
        block_id: "blk_dynamic".to_string(),
        asset_portfolio: AssetPortfolio::new(50_000.0),
        policies: vec![PolicyStateEntry {
            policy_id: "D1".to_string(),
            state: PolicyState::with_details(10_000.0, 500_000.0, 45),
            product_key: product_key.to_string(),
            product_id: product_key.to_string(),
            overrides: PolicyOverrides {
                face_amount: 500_000.0,
                annual_premium: 24_000.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            issue_date: start_date,
            vul_returns: None,
            contract: ContractState::None,
        }],
        credited_rates: BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: BTreeMap::new(),
        dividend_scales: Default::default(),
        month_results: Vec::new(),
    };

    let mut blocks = vec![sale_block, dyn_block];

    let mut classes = BTreeMap::new();
    classes.insert(
        "liquid_corp".to_string(),
        AssetClassSpec {
            rating: "2".to_string(),
            entry_spreads: vec![TenorSpread {
                tenor_months: 60,
                spread: 0.015,
            }],
            p_default: 0.0,
            recovery: 0.0,
            investment_expense: 0.0,
            equity_like: false,
            liquidity_tier: LiquidityTier::Liquid,
            spread_beta: 0.0,
            spread_floor: None,
            spread_cap: None,
            structure: CashFlowStructure::Bullet,
            pik: None,
        },
    );

    let sale_model: Box<dyn AssetModel> = Box::new(
        BondPortfolioAssetModel::new()
            .with_liquidation(LiquidationConfig::default())
            .with_asset_classes(classes),
    );

    let ladder = |tenor: u32| {
        vec![AllocationBucket {
            tenor_months: tenor,
            weight: 1.0,
            label: None,
            class: None,
        }]
    };
    let dynamic_model: Box<dyn AssetModel> = Box::new(
        BondPortfolioAssetModel::new()
            .with_strategy(ReinvestmentStrategy {
                cash_target: CashTargetMethod::Fixed(0.0),
                allocation: ladder(60),
                purchase_rating: "1".to_string(),
                purchase_asset_class: "Corporate".to_string(),
                minimum_cash: 0.0,
            })
            .with_dynamic(DynamicStrategyConfig {
                rules: vec![AllocationRule {
                    name: "high_rates".to_string(),
                    when: Trigger {
                        metric: TriggerMetric::RateLevel,
                        op: TriggerOp::Gt,
                        threshold: 0.05,
                    },
                    allocation: ladder(24),
                }],
                duration_targeting: None,
                krd_immunization: None,
            }),
    );

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("blk_sales".to_string(), sale_model);
    asset_models.insert("blk_dynamic".to_string(), dynamic_model);

    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("blk_sales".to_string(), Box::new(PriorMonthEarned));
    strategies.insert("blk_dynamic".to_string(), Box::new(PriorMonthEarned));

    let curve_nodes = vec![(12u32, 0.03), (60u32, 0.035), (120u32, 0.04)];
    let projection_months = 12u32;
    let econ = EconomicScenario {
        months: (0..=projection_months)
            .map(|m| MonthlyEconomicData {
                month: m,
                // Alternate rate across 5% threshold so dynamic_events records multiple flips.
                risk_free_rate: if m % 2 == 0 { 0.04 } else { 0.06 },
                credit_spread: 0.01,
                yield_curve: Some(YieldCurve::new(curve_nodes.clone())),
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    };
    let config = AlmRunConfig {
        projection_months,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: start_date,
    };
    let assumptions = HashMap::from([(
        product_key.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04),
    )]);

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions,
        None,
        None,
    );

    // 1. Narrowed handler received ONLY BlockMonthCompleted (2 blocks × 13 months = 26).
    assert_eq!(handler.unexpected_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        handler.block_month_count.load(Ordering::SeqCst),
        2 * (projection_months as usize + 1)
    );

    // 2. `block.month_results` is strictly preserved (never drained via mem::take).
    assert_eq!(
        blocks[0].month_results.len(),
        projection_months as usize + 1
    );
    assert_eq!(
        blocks[1].month_results.len(),
        projection_months as usize + 1
    );
    assert_eq!(
        result.block_results["blk_sales"].len(),
        projection_months as usize + 1
    );

    // 3. Cumulative run-end `sale_events` and `dynamic_events` audit logs are intact
    //    on `block.asset_portfolio`, while per-month `ending_asset_portfolio` snapshots
    //    carry only their own month's events (linear O(M), not quadratic O(M^2)).
    let total_sales = blocks[0].asset_portfolio.sale_events.len();
    assert_eq!(
        total_sales, projection_months as usize,
        "forced sale should fire in each of the 12 marched months"
    );
    let snapshot_sale_sum: usize = blocks[0]
        .month_results
        .iter()
        .map(|r| {
            for ev in &r.ending_asset_portfolio.sale_events {
                assert_eq!(ev.month, r.month);
            }
            r.ending_asset_portfolio.sale_events.len()
        })
        .sum();
    assert_eq!(
        snapshot_sale_sum, total_sales,
        "sum of monthly snapshot sale_events must equal total_sales (linear O(M), not O(M^2))"
    );

    let total_dyn = blocks[1].asset_portfolio.dynamic_events.len();
    assert!(
        total_dyn >= 6,
        "expected multiple dynamic allocation switches, got {total_dyn}"
    );
    let snapshot_dyn_sum: usize = blocks[1]
        .month_results
        .iter()
        .map(|r| {
            for &(m, _, _) in &r.ending_asset_portfolio.dynamic_events {
                assert_eq!(m, r.month);
            }
            r.ending_asset_portfolio.dynamic_events.len()
        })
        .sum();
    assert_eq!(
        snapshot_dyn_sum, total_dyn,
        "sum of monthly snapshot dynamic_events must equal total_dyn (linear O(M), not O(M^2))"
    );
}
