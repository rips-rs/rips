//! ALM Events Demo
//!
//! Demonstrates the event-driven observer pattern on the ALM orchestrator:
//! - Registers a `LoggingHandler` (verbose) for real-time output
//! - Registers a custom `SummaryHandler` that collects per-month aggregate market values
//! - Runs a 3-block × 20-policy × 60-month projection
//! - Prints a post-run summary from the custom handler
//!
//! Run with:
//!   cargo run -p rips-demo --release --bin alm_events_demo

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::NaiveDate;

use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{FlexibleAssumptions, PolicyOverrides, PolicyState, UniversalLifeProduct};

use insurance_core::alm::BlockProduct;
use insurance_core::alm::{
    AlmEvent, AlmEventHandler, AlmOrchestrator, AlmRunConfig, AssetPortfolio, BlockState,
    EconomicScenario, LoggingHandler, MonthlyEconomicData, PolicyStateEntry, PriorMonthEarned,
    SimpleAssetModel, YieldCurve,
};

const POLICIES_PER_BLOCK: usize = 20;
const PROJECTION_MONTHS: u32 = 60;
const SEED_CREDITED_RATE: f64 = 0.04;

fn build_demo_mortality() -> MortalityAssumptionSet {
    let min_age = 20u32;
    let max_age = 120u32;
    let max_policy_year = 100u32;
    let num_ages = max_age - min_age + 1;
    let mut rates = Vec::with_capacity((num_ages * max_policy_year) as usize);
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

/// Custom handler that collects per-month aggregate market values from BlockMonthCompleted events.
struct SummaryHandler {
    /// month → total market value across all blocks
    month_market_values: Mutex<HashMap<u32, f64>>,
}

impl SummaryHandler {
    fn new() -> Self {
        Self {
            month_market_values: Mutex::new(HashMap::new()),
        }
    }

    fn summary(&self) -> Vec<(u32, f64)> {
        let map = self.month_market_values.lock().unwrap();
        let mut entries: Vec<(u32, f64)> = map.iter().map(|(&m, &v)| (m, v)).collect();
        entries.sort_by_key(|(m, _)| *m);
        entries
    }
}

impl AlmEventHandler for SummaryHandler {
    fn wants(&self, kind: insurance_core::alm::events::AlmEventKind) -> bool {
        matches!(
            kind,
            insurance_core::alm::events::AlmEventKind::BlockMonthCompleted
        )
    }

    fn on_event(&self, event: &AlmEvent) {
        if let AlmEvent::BlockMonthCompleted { result, .. } = event {
            let mut map = self.month_market_values.lock().unwrap();
            *map.entry(result.month).or_insert(0.0) += result.ending_asset_portfolio.market_value;
        }
    }
}

fn main() {
    println!("===============================================================");
    println!("  RIPS -- ALM Events Demo");
    println!("===============================================================");
    println!();

    let mortality = build_demo_mortality();
    let product = Arc::new(UniversalLifeProduct::new("UL_DEMO", 35, 500_000.0, 5_000.0));
    let product_key = "UL_DEMO".to_string();

    let mut products = HashMap::new();
    products.insert(
        product_key.clone(),
        Arc::new(BlockProduct::from((*product).clone())),
    );

    let assumptions = FlexibleAssumptions::new(&mortality, SEED_CREDITED_RATE);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.clone(), assumptions);

    // Build 3 blocks
    let block_ids = ["block_0", "block_1", "block_2"];
    let mut blocks: Vec<BlockState> = block_ids
        .iter()
        .enumerate()
        .map(|(block_idx, &block_id)| {
            let policies: Vec<PolicyStateEntry> = (0..POLICIES_PER_BLOCK)
                .map(|i| {
                    let issue_age = 30 + (i % 30) as u32;
                    let face = 500_000.0 + (i as f64) * 10_000.0;
                    let premium = 5_000.0 + (i as f64) * 50.0;
                    PolicyStateEntry {
                        policy_id: format!("B{}P{}", block_idx, i),
                        state: PolicyState::with_details(premium / 12.0, face, issue_age),
                        product_key: product_key.clone(),
                        product_id: product_key.clone(),
                        overrides: PolicyOverrides {
                            face_amount: face,
                            annual_premium: premium,
                            premium_mode: None,
                            minimum_monthly_premium: None,
                        },
                        issue_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                        vul_returns: None,
                        contract: insurance_core::alm::ContractState::None,
                    }
                })
                .collect();

            let initial_av: f64 = policies.iter().map(|p| p.state.account_value).sum();
            BlockState {
                block_id: block_id.to_string(),
                asset_portfolio: AssetPortfolio::new(initial_av * 1.05),
                policies,
                credited_rates: std::collections::BTreeMap::new(),
                earned_rate_history: Vec::new(),
                credited_rate_history: Vec::new(),
                credited_rate_histories: std::collections::BTreeMap::new(),
                dividend_scales: Default::default(),
                month_results: Vec::new(),
            }
        })
        .collect();

    // Asset models & strategies
    let mut asset_models: HashMap<String, Box<dyn insurance_core::alm::AssetModel>> =
        HashMap::new();
    let mut cr_strategies: HashMap<String, Box<dyn insurance_core::alm::CreditedRateStrategy>> =
        HashMap::new();
    for &bid in &block_ids {
        asset_models.insert(bid.into(), Box::new(SimpleAssetModel));
        cr_strategies.insert(bid.into(), Box::new(PriorMonthEarned));
    }

    let econ = EconomicScenario {
        months: (0..PROJECTION_MONTHS)
            .map(|m| {
                let drift = (m as f64) * 0.00005;
                MonthlyEconomicData {
                    month: m,
                    risk_free_rate: 0.035 + drift,
                    credit_spread: 0.01,
                    yield_curve: Some(YieldCurve::treasury_20251231()),
                    factor_values: None,
                    derived: Vec::new(),
                    equity_return: None,
                }
            })
            .collect(),
    };

    let config = AlmRunConfig {
        projection_months: PROJECTION_MONTHS,
        seed_credited_rate: SEED_CREDITED_RATE,
        economic_scenario: econ,
        projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
    };

    // Register handlers
    let logging_handler = Arc::new(LoggingHandler::new()); // quiet mode
    let summary_handler = Arc::new(SummaryHandler::new());

    let mut orchestrator = AlmOrchestrator::new(products);
    orchestrator.set_event_handlers(vec![
        logging_handler.clone() as Arc<dyn AlmEventHandler>,
        summary_handler.clone() as Arc<dyn AlmEventHandler>,
    ]);

    println!(
        "Running ALM: {} blocks x {} policies x {} months",
        block_ids.len(),
        POLICIES_PER_BLOCK,
        PROJECTION_MONTHS,
    );
    println!();

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &cr_strategies,
        &assumptions_by_product,
        None,
        None,
    );

    println!();
    println!("--- Post-Run Summary (from SummaryHandler) ---");
    println!();

    let summary = summary_handler.summary();
    let show_months: Vec<usize> = {
        let n = summary.len();
        let mut v: Vec<usize> = (0..5.min(n)).collect();
        if n > 10 {
            v.push(n / 4);
            v.push(n / 2);
            v.push(3 * n / 4);
        }
        for i in n.saturating_sub(3)..n {
            if !v.contains(&i) {
                v.push(i);
            }
        }
        v.sort();
        v.dedup();
        v
    };

    println!("{:>5} {:>18}", "Month", "Total MV");
    for &i in &show_months {
        if i < summary.len() {
            let (month, mv) = summary[i];
            println!("{:>5} {:>18.2}", month, mv);
        }
    }

    println!();
    println!(
        "Logging handler received {} events",
        logging_handler.event_count()
    );
    println!("Elapsed: {:.3?}", result.elapsed);
}
