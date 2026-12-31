//! Reinsurance treaty demo — coinsurance and YRT applied to projection cash flows.
//!
//! Demonstrates:
//! 1. Building gross cash flows from a simple term life projection
//! 2. Applying a 30% coinsurance treaty with 10% ceding commission
//! 3. Applying a YRT treaty with $100K retention
//! 4. Printing gross, ceded, and net cash flow summaries
//! 5. Generating balanced double-entry transactions for ceded flows
//!
//! Usage: cargo run -p rips-demo --bin reinsurance_demo

use chrono::NaiveDate;
use uuid::Uuid;

use actuarial_math::integration::transaction_generator::{
    ExtensibleAccountMappings, generate_transactions_from_cash_flows,
};
use actuarial_math::product::{CashFlowCategory, CashFlowItem, PeriodCashFlows};
use actuarial_math::reinsurance::{
    CoinsuranceTreaty, TreatyContext, YrtTreaty, apply_coinsurance, apply_yrt,
};

fn main() {
    println!("=== RIPS Reinsurance Demo ===\n");

    // ── Build sample gross cash flows (10-year term life, annual) ────────
    let start = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
    let face_amount = 500_000.0;
    let annual_premium = 5_000.0;

    let gross_flows: Vec<PeriodCashFlows> = (1..=10)
        .map(|year| {
            let date = start
                .checked_add_months(chrono::Months::new((year - 1) * 12))
                .unwrap();
            let mut period = PeriodCashFlows::new(year, date);

            // Premium
            let inforce = (0.98_f64).powi(year as i32 - 1); // simple lapse decrement
            period.items.push(CashFlowItem::new(
                CashFlowCategory::PremiumReceived,
                annual_premium * inforce,
            ));

            // Death claims
            let mortality_rate = 0.001 + 0.0002 * (year as f64); // increasing with age
            let death_claims = face_amount * mortality_rate * inforce;
            period.items.push(CashFlowItem::new(
                CashFlowCategory::DeathClaim,
                death_claims,
            ));

            // Reserve change
            let reserve_change = annual_premium * inforce * 0.3; // simplified
            period.items.push(CashFlowItem::new(
                CashFlowCategory::ReserveChange,
                reserve_change,
            ));

            period
        })
        .collect();

    println!("Gross Cash Flows (10-year term, face={:.0}):", face_amount);
    println!(
        "{:>4}  {:>12}  {:>12}  {:>12}",
        "Year", "Premium", "Death Claims", "Reserve Chg"
    );
    println!("{:-<52}", "");
    for p in &gross_flows {
        let prem = p.amount_for(&CashFlowCategory::PremiumReceived);
        let dc = p.amount_for(&CashFlowCategory::DeathClaim);
        let rc = p.amount_for(&CashFlowCategory::ReserveChange);
        println!(
            "{:4}  {:>12.2}  {:>12.2}  {:>12.2}",
            p.period_number, prem, dc, rc
        );
    }

    // ── Coinsurance: 30% ceded, 10% commission ──────────────────────────
    println!("\n\n=== Coinsurance Treaty: 30% Ceded, 10% Commission ===\n");

    let coins_treaty = CoinsuranceTreaty {
        treaty_id: "COINS_DEMO".into(),
        ceded_percentage: 0.30,
        commission_rate: Some(0.10),
        effective_date: start,
        expiry_date: None,
    };

    let ceded_coins = apply_coinsurance(&gross_flows, &coins_treaty);

    println!(
        "{:>4}  {:>12}  {:>12}  {:>12}  {:>12}",
        "Year", "Ceded Prem", "Ceded Claims", "Ceded Rsv", "Commission"
    );
    println!("{:-<64}", "");
    for p in &ceded_coins {
        let cp = amount_for_custom(p, "ceded_premium");
        let cd = amount_for_custom(p, "ceded_death_claim");
        let cr = amount_for_custom(p, "ceded_reserve_change");
        let comm = amount_for_custom(p, "ceding_commission");
        println!(
            "{:4}  {:>12.2}  {:>12.2}  {:>12.2}  {:>12.2}",
            p.period_number, cp, cd, cr, comm
        );
    }

    // ── YRT: $100K retention ────────────────────────────────────────────
    println!("\n\n=== YRT Treaty: $100K Retention ===\n");

    // YRT rates by attained age 35-55
    let yrt_rates: Vec<f64> = (0..21).map(|i| 0.0015 + 0.0002 * i as f64).collect();

    let yrt_treaty = YrtTreaty {
        treaty_id: "YRT_DEMO".into(),
        retention: 100_000.0,
        yrt_rates,
        min_age: 35,
        effective_date: start,
        expiry_date: None,
    };

    // Build context: constant DB, no reserves (term life simplification)
    let context = TreatyContext {
        issue_age: 35,
        death_benefit_by_period: vec![face_amount; 10],
        reserve_or_av_by_period: vec![0.0; 10], // term life, no AV
        monthly: false,
    };

    let ceded_yrt = apply_yrt(&gross_flows, &yrt_treaty, &context).unwrap();

    println!(
        "{:>4}  {:>10}  {:>10}  {:>12}  {:>12}",
        "Year", "NAAR", "Ceded AAR", "YRT Premium", "Ceded Claims"
    );
    println!("{:-<60}", "");
    for (i, p) in ceded_yrt.iter().enumerate() {
        let naar = face_amount - 0.0; // no reserves
        let ceded_aar = (naar - 100_000.0).max(0.0);
        let yrt_prem = amount_for_custom(p, "yrt_premium");
        let ceded_dc = amount_for_custom(p, "ceded_death_claim");
        println!(
            "{:4}  {:>10.0}  {:>10.0}  {:>12.2}  {:>12.2}",
            i + 1,
            naar,
            ceded_aar,
            yrt_prem,
            ceded_dc
        );
    }

    // ── Generate transactions for ceded coinsurance flows ───────────────
    println!("\n\n=== Sample Ceded Transactions (Coinsurance, Year 1) ===\n");

    let ri_mappings = build_reinsurance_mappings();
    let ceded_txns = generate_transactions_from_cash_flows(
        Uuid::new_v4(),
        Some(Uuid::new_v4()),
        &ceded_coins,
        &ri_mappings,
        "Rust:reinsurance:COINS_DEMO",
        None,
    )
    .expect("finite ceded cash flows generate transactions");

    if let Some(txn) = ceded_txns.first() {
        println!("Transaction: {}", txn.description);
        println!("  Source: {}", txn.source);
        println!("  Balanced: {}", txn.is_balanced());
        println!("  Entries:");
        for entry in &txn.entries {
            let dr = if entry.debit > rust_decimal::Decimal::ZERO {
                format!("DR {:>10}", entry.debit)
            } else {
                String::new()
            };
            let cr = if entry.credit > rust_decimal::Decimal::ZERO {
                format!("CR {:>10}", entry.credit)
            } else {
                String::new()
            };
            println!("    {} {}  {}", entry.account_id, dr, cr);
        }
    }

    // Summary
    let total_ceded_txns = ceded_txns.len();
    let all_balanced = ceded_txns.iter().all(|t| t.is_balanced());
    println!("\nTotal ceded transactions: {}", total_ceded_txns);
    println!("All balanced: {}", all_balanced);

    println!("\n=== Demo Complete ===");
}

/// Helper to extract a custom category amount from a period.
fn amount_for_custom(period: &PeriodCashFlows, name: &str) -> f64 {
    period
        .items
        .iter()
        .filter(|i| matches!(&i.category, CashFlowCategory::Custom(s) if s == name))
        .map(|i| i.amount)
        .sum()
}

/// Build reinsurance account mappings (using placeholder UUIDs for demo).
fn build_reinsurance_mappings() -> ExtensibleAccountMappings {
    use std::collections::HashMap;

    let cash = Uuid::new_v4();
    let ri_premium_ceded = Uuid::new_v4();
    let ri_recoverables = Uuid::new_v4();
    let ri_commission = Uuid::new_v4();
    let ri_reserve_credit = Uuid::new_v4();
    let reserve_expense = Uuid::new_v4();
    let yrt_premium_acct = Uuid::new_v4();

    let mut category_accounts = HashMap::new();
    category_accounts.insert(
        CashFlowCategory::Custom("ceded_premium".into()),
        ri_premium_ceded,
    );
    category_accounts.insert(
        CashFlowCategory::Custom("ceded_death_claim".into()),
        ri_recoverables,
    );
    category_accounts.insert(
        CashFlowCategory::Custom("ceded_surrender".into()),
        ri_recoverables,
    );
    category_accounts.insert(
        CashFlowCategory::Custom("ceded_reserve_change".into()),
        ri_reserve_credit,
    );
    category_accounts.insert(
        CashFlowCategory::Custom("ceding_commission".into()),
        ri_commission,
    );
    category_accounts.insert(
        CashFlowCategory::Custom("yrt_premium".into()),
        yrt_premium_acct,
    );

    // The ceded reserve credit is a reserve movement and settles against the
    // summary-of-operations line, not cash; everything else takes the default.
    let mut mappings = ExtensibleAccountMappings::new(cash);
    for (category, account) in category_accounts {
        mappings = if category.is_reserve_movement() {
            mappings.with_mapping_against(category, account, reserve_expense)
        } else {
            mappings.with_mapping(category, account)
        };
    }
    mappings
}
