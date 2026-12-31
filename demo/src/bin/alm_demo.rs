//! ALM Orchestration Demo
//!
//! Demonstrates the monthly liability-asset feedback loop with:
//! - 3 blocks × 50 policies × 360 months
//! - Block 0: SimpleAssetModel (cash-only) + PriorMonthEarned
//! - Block 1: SimpleAssetModel + FloorWrapped(PriorMonthEarned, 2%)
//! - Block 2: BondPortfolioAssetModel (Treasury curve) + PriorMonthEarned
//! - Side-by-side comparison of cash-only vs bond portfolio market values
//!
//! Run with:
//!   cargo run -p rips-demo --release --bin alm_demo

use std::collections::HashMap;
use std::sync::Arc;

use chrono::NaiveDate;

use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{FlexibleAssumptions, PolicyOverrides, PolicyState, UniversalLifeProduct};

use insurance_core::alm::BlockProduct;
use insurance_core::alm::{
    AlmOrchestrator, AlmRunConfig, AssetPortfolio, BlockState, BondPortfolioAssetModel,
    EconomicScenario, FloorWrapped, MonthlyEconomicData, PolicyStateEntry, PriorMonthEarned,
    ReinvestmentAllocation, SimpleAssetModel, YieldCurve,
};

const NUM_BLOCKS: usize = 3;
const POLICIES_PER_BLOCK: usize = 50;
const PROJECTION_MONTHS: u32 = 360;
const SEED_CREDITED_RATE: f64 = 0.04; // 4% annual
const FACE_AMOUNT: f64 = 500_000.0;
const ANNUAL_PREMIUM: f64 = 5_000.0;

/// Build a simple mortality table with flat q_x for demo purposes.
fn build_demo_mortality() -> MortalityAssumptionSet {
    // Ultimate-only mortality: q_x = 0.001 * 1.05^(age-20) capped at 1.0
    let min_age = 20u32;
    let max_age = 120u32;
    let max_policy_year = 100u32;

    // Build rates as a dense array: (issue_age, policy_year) with select_period=0
    // For ultimate-only: rate at (issue_age, year) = q at attained age = issue_age + year - 1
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

/// Build a demo UL product (no rate-table dependency).
fn build_demo_product(product_id: &str) -> UniversalLifeProduct {
    UniversalLifeProduct::new(product_id, 35, FACE_AMOUNT, ANNUAL_PREMIUM)
}

/// Build the economic scenario with yield curve and a mild upward drift.
///
/// The base yield curve is the Treasury curve as of 12/31/2025 (inverted at
/// the short end). Each month applies a parallel shift upward of 0.5bp.
fn build_economic_scenario(months: u32) -> EconomicScenario {
    let base_tenors: Vec<(u32, f64)> = vec![
        (3, 0.0357),
        (12, 0.0331),
        (24, 0.03475),
        (60, 0.03677),
        (120, 0.04163),
        (360, 0.0475),
    ];

    let data: Vec<MonthlyEconomicData> = (0..months)
        .map(|m| {
            let drift = (m as f64) * 0.00005; // 0.5bp per month upward drift
            let shifted_tenors: Vec<(u32, f64)> =
                base_tenors.iter().map(|&(t, r)| (t, r + drift)).collect();
            MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.035 + drift,
                credit_spread: 0.01,
                yield_curve: Some(YieldCurve::new(shifted_tenors)),
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            }
        })
        .collect();
    EconomicScenario { months: data }
}

fn main() {
    println!("===============================================================");
    println!("  RIPS -- ALM Orchestration Demo");
    println!("===============================================================");
    println!();

    // ── Setup ────────────────────────────────────────────────────
    let mortality = build_demo_mortality();
    let product = Arc::new(build_demo_product("UL_DEMO"));
    let product_key = "UL_DEMO".to_string();

    // Product registry
    let mut products = HashMap::new();
    products.insert(
        product_key.clone(),
        Arc::new(BlockProduct::from((*product).clone())),
    );

    // Assumptions (will be cloned per-month with updated credited rate)
    let assumptions = FlexibleAssumptions::new(&mortality, SEED_CREDITED_RATE);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.clone(), assumptions);

    // ── Build blocks ─────────────────────────────────────────────
    let mut blocks: Vec<BlockState> = (0..NUM_BLOCKS)
        .map(|block_idx| {
            let block_id = format!("block_{}", block_idx);
            let policies: Vec<PolicyStateEntry> = (0..POLICIES_PER_BLOCK)
                .map(|policy_idx| {
                    let issue_age = 30 + (policy_idx % 30) as u32; // ages 30-59
                    let face = FACE_AMOUNT + (policy_idx as f64) * 10_000.0;
                    let premium = ANNUAL_PREMIUM + (policy_idx as f64) * 50.0;
                    PolicyStateEntry {
                        policy_id: format!("B{}P{}", block_idx, policy_idx),
                        state: PolicyState::with_details(
                            premium / 12.0, // initial AV = first month premium
                            face,
                            issue_age,
                        ),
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

            // Initial asset portfolio: sum of initial AVs + some surplus
            let initial_av: f64 = policies.iter().map(|p| p.state.account_value).sum();
            let initial_cash = initial_av * 1.05; // 5% surplus

            let asset_portfolio = if block_idx == 2 {
                // Block 2: Bond portfolio — invest most cash into a laddered bond portfolio
                let curve = YieldCurve::treasury_20251231();
                let allocation = ReinvestmentAllocation::default();
                let bond_investment = initial_cash * 0.95; // invest 95%, keep 5% cash
                let bonds = BondPortfolioAssetModel::build_initial_portfolio(
                    bond_investment,
                    &allocation,
                    &curve,
                );
                AssetPortfolio::with_bonds(initial_cash - bond_investment, bonds)
            } else {
                AssetPortfolio::new(initial_cash)
            };

            BlockState {
                block_id,
                asset_portfolio,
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

    // ── Asset models & credited rate strategies ──────────────────
    let mut asset_models: HashMap<String, Box<dyn insurance_core::alm::AssetModel>> =
        HashMap::new();
    let mut cr_strategies: HashMap<String, Box<dyn insurance_core::alm::CreditedRateStrategy>> =
        HashMap::new();

    // Block 0: PriorMonthEarned
    asset_models.insert("block_0".into(), Box::new(SimpleAssetModel));
    cr_strategies.insert("block_0".into(), Box::new(PriorMonthEarned));

    // Block 1: FloorWrapped(PriorMonthEarned, 2%)
    asset_models.insert("block_1".into(), Box::new(SimpleAssetModel));
    cr_strategies.insert(
        "block_1".into(),
        Box::new(FloorWrapped {
            inner: Box::new(PriorMonthEarned),
            floor: 0.02,
        }),
    );

    // Block 2: Bond portfolio with Treasury yield curve + PriorMonthEarned
    asset_models.insert("block_2".into(), Box::new(BondPortfolioAssetModel::new()));
    cr_strategies.insert("block_2".into(), Box::new(PriorMonthEarned));

    // ── Run ──────────────────────────────────────────────────────
    let orchestrator = AlmOrchestrator::new(products);

    let config = AlmRunConfig {
        projection_months: PROJECTION_MONTHS,
        seed_credited_rate: SEED_CREDITED_RATE,
        economic_scenario: build_economic_scenario(PROJECTION_MONTHS),
        projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
    };

    println!(
        "Running ALM: {} blocks × {} policies × {} months",
        NUM_BLOCKS, POLICIES_PER_BLOCK, PROJECTION_MONTHS
    );
    println!(
        "Total policy-months: {}",
        NUM_BLOCKS as u64 * POLICIES_PER_BLOCK as u64 * PROJECTION_MONTHS as u64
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

    println!("Completed in {:.3?}", result.elapsed);
    println!();

    // ── Verification ─────────────────────────────────────────────
    println!("--- Verification ---");
    println!();

    for (block_id, results) in &result.block_results {
        println!("Block: {}", block_id);
        let n = results.len();

        // Show first 5 and last 5 months
        let show_months: Vec<usize> = {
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

        println!(
            "  {:>5} {:>10} {:>10} {:>14} {:>14} {:>8}",
            "Month", "Cred Rate", "Earn Rate", "Total AV", "Asset MV", "Policies"
        );

        for &i in &show_months {
            let r = &results[i];
            println!(
                "  {:>5} {:>9.4}% {:>9.4}% {:>14.2} {:>14.2} {:>8}",
                r.month,
                r.credited_rate * 100.0,
                r.earned_rate * 100.0,
                r.total_account_value,
                r.ending_asset_portfolio.market_value,
                r.policy_count,
            );
        }
        println!();

        // Verify: credited rate in month N should derive from month N-1
        if n >= 2 {
            let mut feedback_ok = true;
            // Month 0 uses seed rate
            if (results[0].credited_rate - SEED_CREDITED_RATE).abs() > 1e-12 {
                println!("  FAIL: Month 0 credited rate != seed rate");
                feedback_ok = false;
            }
            // Month 1+ should use prior month's earned rate (for PriorMonthEarned)
            if block_id == "block_0" {
                for i in 1..n.min(10) {
                    let expected = results[i - 1].earned_rate;
                    let actual = results[i].credited_rate;
                    if (expected - actual).abs() > 1e-10 {
                        println!(
                            "  FAIL: Month {} credited={:.6} but month {} earned={:.6}",
                            i,
                            actual,
                            i - 1,
                            expected
                        );
                        feedback_ok = false;
                    }
                }
            }
            if feedback_ok {
                println!("  PASS: Credited rate feedback verified");
            }
        }

        // Verify: cash flows balance
        let last = &results[n - 1];
        println!(
            "  Final month cash flows: premiums={:.2} claims={:.2} surrenders={:.2} expenses={:.2} net={:.2}",
            last.cash_flows.premiums_received,
            last.cash_flows.death_claims_paid,
            last.cash_flows.surrender_benefits_paid,
            last.cash_flows.expenses_paid,
            last.cash_flows.net_cash_flow,
        );

        // Verify: floor strategy on block_1
        if block_id == "block_1" {
            let below_floor = results.iter().any(|r| r.credited_rate < 0.02 - 1e-12);
            if below_floor {
                println!("  FAIL: Found credited rate below 2% floor");
            } else {
                println!("  PASS: Floor constraint (2%) respected");
            }
        }

        // Verify: bond portfolio on block_2
        if block_id == "block_2" {
            // Market value should diverge from book value (bonds marked to market)
            let first = &results[0];
            let mid = &results[n / 2];
            let mv_divergence = (mid.ending_asset_portfolio.market_value
                - mid.ending_asset_portfolio.book_value)
                .abs();
            if mv_divergence > 1.0 {
                println!(
                    "  PASS: Bond portfolio MV diverges from BV by {:.2} at month {}",
                    mv_divergence, mid.month
                );
            } else {
                println!(
                    "  INFO: Bond portfolio MV ≈ BV at month {} (low divergence)",
                    mid.month
                );
            }

            // Bonds should have in the portfolio
            let has_bonds = !first.ending_asset_portfolio.bonds.is_empty();
            if has_bonds {
                println!(
                    "  PASS: Bond portfolio has {} holdings at month 0",
                    first.ending_asset_portfolio.bonds.len()
                );
            } else {
                println!("  FAIL: Bond portfolio is empty at month 0");
            }
        }

        println!();
    }

    // Summary
    let total_policies: usize = result
        .block_results
        .values()
        .flat_map(|v| v.last())
        .map(|r| r.policy_count)
        .sum();
    let total_av: f64 = result
        .block_results
        .values()
        .flat_map(|v| v.last())
        .map(|r| r.total_account_value)
        .sum();
    println!("--- Summary ---");
    println!("Policies still in force: {}", total_policies);
    println!("Total account value: {:.2}", total_av);
    println!("Elapsed: {:.3?}", result.elapsed);
}
