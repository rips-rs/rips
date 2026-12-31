//! ALM Diagnostics Demo
//!
//! Demonstrates the diagnostic collector capturing errors that were previously
//! silently dropped by the ALM orchestrator:
//! - Missing product keys in the reserve computation
//! - Policy step failures
//!
//! Run with:
//!   cargo run -p rips-demo --bin alm_diagnostics_demo

use std::collections::HashMap;
use std::sync::Arc;

use chrono::NaiveDate;

use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{
    FlexibleAssumptions, InnerLoopConfig, InnerLoopFrequency, InnerLoopValuation, PolicyOverrides,
    PolicyState, UniversalLifeProduct,
};

use insurance_core::alm::BlockProduct;
use insurance_core::alm::{
    AlmOrchestrator, AlmParallelConfig, AlmRunConfig, AssetPortfolio, BlockState, EconomicScenario,
    MonthlyEconomicData, PolicyStateEntry, PriorMonthEarned, SimpleAssetModel,
};
use insurance_core::diagnostics::DiagnosticCollector;

const PROJECTION_MONTHS: u32 = 12;

fn build_mortality() -> MortalityAssumptionSet {
    let min_age = 20u32;
    let max_age = 120u32;
    let max_policy_year = 100u32;

    let mut rates = Vec::with_capacity(((max_age - min_age + 1) * max_policy_year) as usize);
    for issue_age in min_age..=max_age {
        for year in 1..=max_policy_year {
            let attained_age = issue_age + year - 1;
            let q = (0.001 * 1.05_f64.powi(attained_age as i32 - 20)).min(1.0);
            rates.push(q);
        }
    }

    let table = MortalityTable::new(rates, min_age, max_age, max_policy_year, 0);
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    MortalityAssumptionSet::new(precomputed)
}

fn main() {
    println!("===============================================================");
    println!("  RIPS -- ALM Diagnostics Demo");
    println!("===============================================================");
    println!();

    let mortality = build_mortality();
    let configured_key = "UL_CONFIGURED"; // has inner-loop reserve config
    let unconfigured_key = "UL_UNCONFIGURED"; // product exists but no reserve config

    let product_a = Arc::new(UniversalLifeProduct::new(
        configured_key,
        35,
        250_000.0,
        3_000.0,
    ));
    let product_b = Arc::new(UniversalLifeProduct::new(
        unconfigured_key,
        35,
        250_000.0,
        3_000.0,
    ));

    // Product registry: both products exist (so stepping works)
    let mut products = HashMap::new();
    products.insert(
        configured_key.to_string(),
        Arc::new(BlockProduct::from((*product_a).clone())),
    );
    products.insert(
        unconfigured_key.to_string(),
        Arc::new(BlockProduct::from((*product_b).clone())),
    );

    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    // Build a block with a mix of good and bad policies
    let start_date = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
    let face = 250_000.0;
    let premium = 3_000.0;

    let mut policies: Vec<PolicyStateEntry> = Vec::new();

    // 3 policies with reserve config
    for i in 0..3 {
        policies.push(PolicyStateEntry {
            policy_id: format!("CONF_{i}"),
            state: PolicyState::with_details(premium / 12.0, face, 35),
            product_key: configured_key.to_string(),
            product_id: configured_key.to_string(),
            overrides: PolicyOverrides {
                face_amount: face,
                annual_premium: premium,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            issue_date: start_date,
            vul_returns: None,
            contract: insurance_core::alm::ContractState::None,
        });
    }

    // 2 policies whose product has NO inner-loop reserve config
    for i in 0..2 {
        policies.push(PolicyStateEntry {
            policy_id: format!("UNCONF_{i}"),
            state: PolicyState::with_details(premium / 12.0, face, 35),
            product_key: unconfigured_key.to_string(),
            product_id: unconfigured_key.to_string(),
            overrides: PolicyOverrides {
                face_amount: face,
                annual_premium: premium,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            issue_date: start_date,
            vul_returns: None,
            contract: insurance_core::alm::ContractState::None,
        });
    }

    let initial_av: f64 = policies.iter().map(|p| p.state.account_value).sum();

    let mut blocks = vec![BlockState {
        block_id: "block_0".to_string(),
        asset_portfolio: AssetPortfolio::new(initial_av * 1.05),
        policies,
        credited_rates: std::collections::BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: std::collections::BTreeMap::new(),
        dividend_scales: Default::default(),
        month_results: Vec::new(),
    }];

    // Asset models and strategies
    let mut asset_models: HashMap<String, Box<dyn insurance_core::alm::AssetModel>> =
        HashMap::new();
    asset_models.insert("block_0".into(), Box::new(SimpleAssetModel));

    let mut strategies: HashMap<String, Box<dyn insurance_core::alm::CreditedRateStrategy>> =
        HashMap::new();
    strategies.insert("block_0".into(), Box::new(PriorMonthEarned));

    // Assumptions for both product keys
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(configured_key.to_string(), assumptions.clone());
    assumptions_by_product.insert(unconfigured_key.to_string(), assumptions);

    let econ = EconomicScenario {
        months: (0..PROJECTION_MONTHS)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: None,
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    };

    let config = AlmRunConfig {
        projection_months: PROJECTION_MONTHS,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: start_date,
    };

    // Inner-loop reserves: only configured for configured_key.
    // unconfigured_key policies will trigger MissingInnerLoopConfig diagnostics.
    let reserve_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(60);
    let inner_config = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "statutory".to_string(),
            assumptions: reserve_assumptions,
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: true,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::Annual,
        stochastic: None,
    };
    let mut inner_loop_configs = HashMap::new();
    inner_loop_configs.insert(configured_key.to_string(), inner_config);
    // unconfigured_key intentionally NOT added

    // Run with diagnostic collector
    println!(
        "Running ALM: 1 block, 5 policies (3 configured, 2 without reserve config), {} months",
        PROJECTION_MONTHS
    );
    println!("Inner-loop reserves: Annual frequency (configured key only)");
    println!();

    let collector = DiagnosticCollector::new();
    let result = orchestrator.run_with_diagnostics(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_loop_configs),
        None,
        &collector,
    );

    println!("Completed in {:.3?}", result.elapsed);
    println!();

    // Print diagnostic summary
    println!("--- Diagnostic Summary ---");
    println!("{}", result.diagnostic_summary);
    println!();

    // Print individual diagnostics
    if result.diagnostics.is_empty() {
        println!("No diagnostics captured.");
    } else {
        println!(
            "--- Individual Diagnostics ({}) ---",
            result.diagnostics.len()
        );
        for (i, d) in result.diagnostics.iter().enumerate() {
            println!("  {}: {}", i + 1, d);
        }
    }
    println!();

    // Show that the projection still completed for good policies
    let block_results = &result.block_results["block_0"];
    println!("--- Projection Results ---");
    println!("  Months projected: {}", block_results.len());
    if let Some(last) = block_results.last() {
        println!("  Final month policies in force: {}", last.policy_count);
        println!(
            "  Final total account value: {:.2}",
            last.total_account_value
        );
    }

    // Show reserves were computed for good policies but not for bad ones
    let month_0 = &block_results[0];
    if month_0.total_reserves.is_empty() {
        println!("  Month 0 reserves: (none)");
    } else {
        for (basis, reserve) in &month_0.total_reserves {
            println!("  Month 0 reserve ({basis}): {reserve:.2}");
        }
    }

    println!();
    println!("Previously, the missing inner-loop config was silently skipped.");
    println!("Now it is captured in the diagnostic collector for investigation.");
}
