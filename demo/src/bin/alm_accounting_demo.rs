//! ALM Accounting Integration Demo
//!
//! Demonstrates the full ALM → accounting pipeline:
//! 1. Run a small ALM projection (1 block × 10 policies × 24 months)
//! 2. Generate double-entry transactions from the results
//! 3. Validate all transactions against the chart of accounts
//! 4. Print summary and sample journal entries
//!
//! No database required — uses in-memory ChartOfAccounts.
//!
//! Run with:
//!   cargo run -p rips-demo --release --bin alm_accounting_demo

use std::collections::HashMap;
use std::sync::Arc;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use uuid::Uuid;

use actuarial_math::integration::transaction_generator::ExtensibleAccountMappings;
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::product::CashFlowCategory;
use flexible_engine::{FlexibleAssumptions, PolicyOverrides, PolicyState, UniversalLifeProduct};

use insurance_core::alm::BlockProduct;
use insurance_core::alm::{
    AlmAccountingConfig, AlmOrchestrator, AlmParallelConfig, AlmRunConfig, AssetPortfolio,
    BlockState, EconomicScenario, MonthlyEconomicData, PolicyStateEntry, PriorMonthEarned,
    SimpleAssetModel, prepare_transactions_with_chart,
};
use insurance_core::chart_of_accounts::ChartOfAccounts;
use insurance_core::{Account, AccountType};

const PROJECTION_MONTHS: u32 = 24;
const POLICIES_PER_BLOCK: usize = 10;
const FACE_AMOUNT: f64 = 250_000.0;
const ANNUAL_PREMIUM: f64 = 3_000.0;
const SEED_CREDITED_RATE: f64 = 0.04;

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

fn build_chart_of_accounts() -> (ChartOfAccounts, HashMap<&'static str, Uuid>) {
    let now = chrono::Utc::now();
    let mut ids = HashMap::new();

    let accounts: Vec<Account> = [
        ("A1010", "Cash", AccountType::Asset),
        ("R4010", "Premium Revenue", AccountType::Revenue),
        ("X5010", "Death Claims", AccountType::Expense),
        ("X5020", "Surrender Benefits", AccountType::Expense),
        ("X5030", "Expenses", AccountType::Expense),
    ]
    .iter()
    .map(|(code, desc, acct_type)| {
        let id = Uuid::new_v4();
        ids.insert(*code, id);
        Account {
            id,
            account_code: code.to_string(),
            description: desc.to_string(),
            account_type: *acct_type,
            is_active: true,
            created_at: now,
            updated_at: now,
        }
    })
    .collect();

    (ChartOfAccounts::from_accounts(accounts), ids)
}

fn main() {
    println!("===============================================================");
    println!("  RIPS -- ALM Accounting Integration Demo");
    println!("===============================================================");
    println!();

    // ── Build chart of accounts ─────────────────────────────────
    let (chart, account_ids) = build_chart_of_accounts();
    println!("Chart of accounts: {} accounts", 5);
    for (code, id) in &account_ids {
        println!("  {} → {}", code, id);
    }
    println!();

    // ── Build account mappings ──────────────────────────────────
    let mappings = ExtensibleAccountMappings::new(account_ids["A1010"])
        .with_mapping(CashFlowCategory::PremiumReceived, account_ids["R4010"])
        .with_mapping(CashFlowCategory::DeathClaim, account_ids["X5010"])
        .with_mapping(CashFlowCategory::SurrenderBenefit, account_ids["X5020"])
        .with_mapping(
            CashFlowCategory::Custom("expense_charge".to_string()),
            account_ids["X5030"],
        );

    // ── Build ALM projection ────────────────────────────────────
    let mortality = build_mortality();
    let product_key = "UL_DEMO".to_string();
    let product = Arc::new(UniversalLifeProduct::new(
        &product_key,
        35,
        FACE_AMOUNT,
        ANNUAL_PREMIUM,
    ));

    let mut products = HashMap::new();
    products.insert(
        product_key.clone(),
        Arc::new(BlockProduct::from((*product).clone())),
    );

    let assumptions = FlexibleAssumptions::new(&mortality, SEED_CREDITED_RATE);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.clone(), assumptions);

    let start_date = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();

    let policies: Vec<PolicyStateEntry> = (0..POLICIES_PER_BLOCK)
        .map(|i| {
            let issue_age = 30 + (i % 20) as u32;
            let face = FACE_AMOUNT + (i as f64) * 10_000.0;
            let premium = ANNUAL_PREMIUM + (i as f64) * 50.0;
            PolicyStateEntry {
                policy_id: format!("P{}", i),
                state: PolicyState::with_details(premium / 12.0, face, issue_age),
                product_key: product_key.clone(),
                product_id: product_key.clone(),
                overrides: PolicyOverrides {
                    face_amount: face,
                    annual_premium: premium,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: start_date,
                vul_returns: None,
                contract: insurance_core::alm::ContractState::None,
            }
        })
        .collect();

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
        seed_credited_rate: SEED_CREDITED_RATE,
        economic_scenario: econ,
        projection_start_date: start_date,
    };

    let mut asset_models: HashMap<String, Box<dyn insurance_core::alm::AssetModel>> =
        HashMap::new();
    asset_models.insert("block_0".into(), Box::new(SimpleAssetModel));

    let mut cr_strategies: HashMap<String, Box<dyn insurance_core::alm::CreditedRateStrategy>> =
        HashMap::new();
    cr_strategies.insert("block_0".into(), Box::new(PriorMonthEarned));

    // ── Run ALM projection ──────────────────────────────────────
    println!(
        "Running ALM: 1 block × {} policies × {} months",
        POLICIES_PER_BLOCK, PROJECTION_MONTHS
    );
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
    let alm_result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &cr_strategies,
        &assumptions_by_product,
        None,
        None,
    );
    println!("ALM projection completed in {:.3?}", alm_result.elapsed);
    println!();

    // ── Generate + validate transactions ────────────────────────
    println!("--- Generating Accounting Transactions ---");
    println!();

    let block_uuid = Uuid::new_v4();
    let mut block_uuid_map = HashMap::new();
    block_uuid_map.insert("block_0".to_string(), block_uuid);

    let accounting_config = AlmAccountingConfig {
        projection_run_id: Uuid::new_v4(),
        projection_start_date: start_date,
        account_mappings: mappings,
        block_uuid_map,
    };

    let prepared = prepare_transactions_with_chart(&alm_result, &accounting_config, &chart)
        .expect("Transaction generation/validation failed");

    println!("Transactions generated: {}", prepared.requests.len());
    println!("Blocks with transactions: {}", prepared.block_count);
    println!("Months with transactions: {}", prepared.month_count);
    println!("Total debits:  {}", prepared.total_debits);
    println!("Total credits: {}", prepared.total_credits);
    println!(
        "Balanced: {}",
        if prepared.total_debits == prepared.total_credits {
            "YES"
        } else {
            "NO"
        }
    );
    println!();

    // ── Print sample journal entries ────────────────────────────
    println!("--- Sample Journal Entries (first 3 transactions) ---");
    println!();

    for (i, txn) in prepared.requests.iter().take(3).enumerate() {
        println!(
            "Transaction {} — date: {} source: {} block: {}",
            i + 1,
            txn.projection_date,
            txn.source,
            txn.block_id,
        );
        if let Some(desc) = &txn.description {
            println!("  Description: {}", desc);
        }

        let mut txn_debits = Decimal::ZERO;
        let mut txn_credits = Decimal::ZERO;
        for entry in &txn.entries {
            let dr_cr = if entry.debit > Decimal::ZERO {
                format!("DR {}", entry.debit)
            } else {
                format!("CR {}", entry.credit)
            };
            println!("    {:<8} {}", entry.account_code, dr_cr);
            txn_debits += entry.debit;
            txn_credits += entry.credit;
        }
        println!(
            "    Totals: DR {} / CR {} {}",
            txn_debits,
            txn_credits,
            if txn_debits == txn_credits {
                "✓"
            } else {
                "✗ UNBALANCED"
            }
        );
        println!();
    }

    // ── Verify all transactions balance ─────────────────────────
    println!("--- Verification ---");
    let mut all_balanced = true;
    for (i, txn) in prepared.requests.iter().enumerate() {
        let total_debit: Decimal = txn.entries.iter().map(|e| e.debit).sum();
        let total_credit: Decimal = txn.entries.iter().map(|e| e.credit).sum();
        if total_debit != total_credit {
            println!(
                "FAIL: Transaction {} unbalanced (DR {} / CR {})",
                i, total_debit, total_credit
            );
            all_balanced = false;
        }
    }
    if all_balanced {
        println!(
            "PASS: All {} transactions are balanced (debits == credits)",
            prepared.requests.len()
        );
    }

    println!();
    println!("Done.");
}
