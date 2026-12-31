use chrono::NaiveDate;

use crate::product::{CashFlowCategory, CashFlowItem, PeriodCashFlows};
use crate::reinsurance::*;

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn make_gross_period(
    period: u32,
    premium: f64,
    death_claims: f64,
    surrender: f64,
) -> PeriodCashFlows {
    let mut p = PeriodCashFlows::new(period, date(2025, 1, 1));
    if premium.abs() > 1e-10 {
        p.items.push(CashFlowItem::new(
            CashFlowCategory::PremiumReceived,
            premium,
        ));
    }
    if death_claims.abs() > 1e-10 {
        p.items.push(CashFlowItem::new(
            CashFlowCategory::DeathClaim,
            death_claims,
        ));
    }
    if surrender.abs() > 1e-10 {
        p.items.push(CashFlowItem::new(
            CashFlowCategory::SurrenderBenefit,
            surrender,
        ));
    }
    p
}

// ========================================================================
// Coinsurance tests
// ========================================================================

#[test]
fn coinsurance_basic_30_percent() {
    let treaty = CoinsuranceTreaty {
        treaty_id: "COINS_001".into(),
        ceded_percentage: 0.30,
        commission_rate: None,
        effective_date: date(2024, 1, 1),
        expiry_date: None,
    };

    let gross = vec![make_gross_period(1, 1000.0, 200.0, 50.0)];
    let ceded = apply_coinsurance(&gross, &treaty);

    assert_eq!(ceded.len(), 1);
    let items = &ceded[0].items;

    // ceded_premium = 1000 * 0.30 = 300
    let ceded_prem = items
        .iter()
        .find(|i| matches!(&i.category, CashFlowCategory::Custom(s) if s == "ceded_premium"))
        .unwrap();
    assert!((ceded_prem.amount - 300.0).abs() < 1e-10);

    // ceded_death_claim = 200 * 0.30 = 60
    let ceded_dc = items
        .iter()
        .find(|i| matches!(&i.category, CashFlowCategory::Custom(s) if s == "ceded_death_claim"))
        .unwrap();
    assert!((ceded_dc.amount - 60.0).abs() < 1e-10);

    // ceded_surrender = 50 * 0.30 = 15
    let ceded_surr = items
        .iter()
        .find(|i| matches!(&i.category, CashFlowCategory::Custom(s) if s == "ceded_surrender"))
        .unwrap();
    assert!((ceded_surr.amount - 15.0).abs() < 1e-10);
}

#[test]
fn coinsurance_with_commission() {
    let treaty = CoinsuranceTreaty {
        treaty_id: "COINS_002".into(),
        ceded_percentage: 0.30,
        commission_rate: Some(0.10),
        effective_date: date(2024, 1, 1),
        expiry_date: None,
    };

    let gross = vec![make_gross_period(1, 1000.0, 200.0, 0.0)];
    let ceded = apply_coinsurance(&gross, &treaty);

    let items = &ceded[0].items;

    // ceding_commission = 300 (ceded premium) * 0.10 = 30
    let comm = items
        .iter()
        .find(|i| matches!(&i.category, CashFlowCategory::Custom(s) if s == "ceding_commission"))
        .unwrap();
    assert!((comm.amount - 30.0).abs() < 1e-10);

    // Commission is income
    assert_eq!(comm.direction, Some(CashFlowDirection::Income));
}

#[test]
fn coinsurance_zero_amounts_produce_no_items() {
    let treaty = CoinsuranceTreaty {
        treaty_id: "COINS_003".into(),
        ceded_percentage: 0.30,
        commission_rate: Some(0.10),
        effective_date: date(2024, 1, 1),
        expiry_date: None,
    };

    let gross = vec![make_gross_period(1, 0.0, 0.0, 0.0)];
    let ceded = apply_coinsurance(&gross, &treaty);

    // No items when all amounts are zero
    assert!(ceded[0].items.is_empty());
}

#[test]
fn coinsurance_reserve_change() {
    let treaty = CoinsuranceTreaty {
        treaty_id: "COINS_004".into(),
        ceded_percentage: 0.50,
        commission_rate: None,
        effective_date: date(2024, 1, 1),
        expiry_date: None,
    };

    let mut period = PeriodCashFlows::new(1, date(2025, 1, 1));
    period
        .items
        .push(CashFlowItem::new(CashFlowCategory::ReserveChange, 5000.0));

    let ceded = apply_coinsurance(&[period], &treaty);
    let rc = &ceded[0].items[0];
    assert!((rc.amount - 2500.0).abs() < 1e-10);
    // A reserve credit reduces the cedant's reserves: a credit to operations.
    assert_eq!(rc.direction, Some(CashFlowDirection::Income));
}

// ========================================================================
// YRT tests
// ========================================================================

fn make_yrt_treaty() -> YrtTreaty {
    // YRT rates by attained age 20-70 (simple 0.001 per year of age for testing)
    let rates: Vec<f64> = (0..51).map(|i| 0.001 + 0.0001 * i as f64).collect();
    YrtTreaty {
        treaty_id: "YRT_001".into(),
        retention: 100_000.0,
        yrt_rates: rates,
        min_age: 20,
        effective_date: date(2024, 1, 1),
        expiry_date: None,
    }
}

#[test]
fn yrt_basic() {
    let treaty = make_yrt_treaty();
    let gross = vec![make_gross_period(1, 5000.0, 4500.0, 0.0)];

    let context = TreatyContext {
        issue_age: 45,
        death_benefit_by_period: vec![500_000.0],
        reserve_or_av_by_period: vec![50_000.0],
        monthly: false,
    };

    let ceded = apply_yrt(&gross, &treaty, &context).unwrap();
    assert_eq!(ceded.len(), 1);

    // NAAR = 500,000 - 50,000 = 450,000
    // ceded_aar = 450,000 - 100,000 = 350,000
    // attained_age = 45 + 1 - 1 = 45, rate index = 45 - 20 = 25
    // yrt_rate = 0.001 + 0.0001 * 25 = 0.0035
    // yrt_premium = 350,000 * 0.0035 = 1,225
    let yrt_prem = ceded[0]
        .items
        .iter()
        .find(|i| matches!(&i.category, CashFlowCategory::Custom(s) if s == "yrt_premium"))
        .unwrap();
    assert!((yrt_prem.amount - 1225.0).abs() < 1e-6);
    assert_eq!(yrt_prem.direction, Some(CashFlowDirection::Outgo));

    // ceded_death_claims = 4500 * (350,000 / 450,000) = 4500 * 0.77778 = 3500
    let ceded_dc = ceded[0]
        .items
        .iter()
        .find(|i| matches!(&i.category, CashFlowCategory::Custom(s) if s == "ceded_death_claim"))
        .unwrap();
    assert!((ceded_dc.amount - 3500.0).abs() < 1e-6);
    assert_eq!(ceded_dc.direction, Some(CashFlowDirection::Income));
}

#[test]
fn yrt_retention_exceeds_naar() {
    let treaty = YrtTreaty {
        treaty_id: "YRT_HIGH_RET".into(),
        retention: 1_000_000.0, // retention > NAAR
        yrt_rates: vec![0.003],
        min_age: 40,
        effective_date: date(2024, 1, 1),
        expiry_date: None,
    };

    let gross = vec![make_gross_period(1, 5000.0, 1000.0, 0.0)];
    let context = TreatyContext {
        issue_age: 40,
        death_benefit_by_period: vec![500_000.0],
        reserve_or_av_by_period: vec![50_000.0],
        monthly: false,
    };

    let ceded = apply_yrt(&gross, &treaty, &context).unwrap();
    // NAAR = 450,000 < retention = 1,000,000 → no ceded items
    assert!(ceded[0].items.is_empty());
}

#[test]
fn yrt_zero_naar() {
    let treaty = make_yrt_treaty();
    let gross = vec![make_gross_period(1, 5000.0, 0.0, 0.0)];

    let context = TreatyContext {
        issue_age: 45,
        death_benefit_by_period: vec![100_000.0],
        reserve_or_av_by_period: vec![100_000.0], // AV == DB → NAAR = 0
        monthly: false,
    };

    let ceded = apply_yrt(&gross, &treaty, &context).unwrap();
    assert!(ceded[0].items.is_empty());
}

#[test]
fn yrt_missing_context_returns_error() {
    let treaty = make_yrt_treaty();
    let gross = vec![make_gross_period(1, 5000.0, 1000.0, 0.0)];
    let context = TreatyContext::default(); // empty

    let result = apply_yrt(&gross, &treaty, &context);
    assert!(result.is_err());
}

// ========================================================================
// Treaty dispatch and config tests
// ========================================================================

#[test]
fn treaty_dispatch_coinsurance() {
    let treaty = Treaty::Coinsurance(CoinsuranceTreaty {
        treaty_id: "T1".into(),
        ceded_percentage: 0.50,
        commission_rate: None,
        effective_date: date(2024, 1, 1),
        expiry_date: None,
    });

    let gross = vec![make_gross_period(1, 1000.0, 100.0, 0.0)];
    let context = TreatyContext::default();

    let ceded = apply_treaty(&gross, &treaty, &context).unwrap();
    let prem = ceded[0]
        .items
        .iter()
        .find(|i| matches!(&i.category, CashFlowCategory::Custom(s) if s == "ceded_premium"))
        .unwrap();
    assert!((prem.amount - 500.0).abs() < 1e-10);
}

#[test]
fn treaty_is_active() {
    let treaty = Treaty::Coinsurance(CoinsuranceTreaty {
        treaty_id: "T2".into(),
        ceded_percentage: 0.30,
        commission_rate: None,
        effective_date: date(2024, 1, 1),
        expiry_date: Some(date(2024, 12, 31)),
    });

    assert!(treaty.is_active_on(date(2024, 6, 15)));
    assert!(!treaty.is_active_on(date(2023, 12, 31)));
    assert!(!treaty.is_active_on(date(2025, 1, 1)));
}

#[test]
fn config_parse_and_lookup() {
    let toml = r#"
[[treaties]]
treaty_type = "coinsurance"
treaty_id = "COINS_001"
ceded_percentage = 0.30
effective_date = "2024-01-01"

[[treaties]]
treaty_type = "yrt"
treaty_id = "YRT_001"
retention = 100000.0
yrt_rates = [0.001, 0.002, 0.003]
min_age = 40
effective_date = "2024-01-01"

[[assignments]]
treaty_id = "COINS_001"
product_codes = ["ul_standard", "term_20"]

[[assignments]]
treaty_id = "YRT_001"
product_codes = ["wl_life"]
"#;

    let config = ReinsuranceConfig::parse(toml).unwrap();
    assert_eq!(config.treaties.len(), 2);
    assert_eq!(config.assignments.len(), 2);

    // Lookup by product code
    let t = config.find_treaty_for("ul_standard").unwrap();
    assert_eq!(t.id(), "COINS_001");

    let t = config.find_treaty_for("wl_life").unwrap();
    assert_eq!(t.id(), "YRT_001");

    // No treaty for unknown product
    assert!(config.find_treaty_for("unknown_product").is_none());
}

#[test]
fn coinsurance_accumulates_multiple_premium_items_and_ignores_custom_variants() {
    let treaty = CoinsuranceTreaty {
        treaty_id: "COINS_MULTI_PREM".into(),
        ceded_percentage: 0.40,
        commission_rate: Some(0.25),
        effective_date: date(2024, 1, 1),
        expiry_date: None,
    };

    let mut period = PeriodCashFlows::new(1, date(2025, 1, 1));
    period.items.push(CashFlowItem::new(
        CashFlowCategory::PremiumReceived,
        1_000.0,
    ));
    period
        .items
        .push(CashFlowItem::new(CashFlowCategory::PremiumReceived, 500.0));
    // Custom categories (even if named like ProjectionItem variants) must not double-count.
    period.items.push(CashFlowItem::new(
        CashFlowCategory::Custom("FirstYearPremium".into()),
        1_000.0,
    ));
    period.items.push(CashFlowItem::new(
        CashFlowCategory::Custom("RenewalPremium".into()),
        500.0,
    ));

    let ceded = apply_coinsurance(&[period], &treaty);
    let total_ceded_prem: f64 = ceded[0]
        .items
        .iter()
        .filter(|i| matches!(&i.category, CashFlowCategory::Custom(s) if s == "ceded_premium"))
        .map(|i| i.amount)
        .sum();
    // (1000 + 500) * 0.40 = 600
    assert!((total_ceded_prem - 600.0).abs() < 1e-10);

    let comm = ceded[0]
        .items
        .iter()
        .find(|i| matches!(&i.category, CashFlowCategory::Custom(s) if s == "ceding_commission"))
        .expect("ceding_commission must be emitted");
    // 600 * 0.25 = 150 (previously overwritten to 500 * 0.40 * 0.25 = 50)
    assert!((comm.amount - 150.0).abs() < 1e-10);
}

#[test]
fn coinsurance_and_yrt_respect_active_date_window_per_period() {
    let coins = CoinsuranceTreaty {
        treaty_id: "COINS_WINDOW".into(),
        ceded_percentage: 0.50,
        commission_rate: Some(0.10),
        effective_date: date(2025, 2, 1),
        expiry_date: Some(date(2025, 3, 31)),
    };

    let make_dated = |period_num: u32, d: NaiveDate| {
        let mut p = PeriodCashFlows::new(period_num, d);
        p.items.push(CashFlowItem::new(
            CashFlowCategory::PremiumReceived,
            1_000.0,
        ));
        p.items
            .push(CashFlowItem::new(CashFlowCategory::DeathClaim, 400.0));
        p
    };

    let gross = vec![
        make_dated(1, date(2025, 1, 15)), // before effective_date
        make_dated(2, date(2025, 2, 15)), // active
        make_dated(3, date(2025, 4, 15)), // after expiry_date
    ];

    let ceded_coins = apply_coinsurance(&gross, &coins);
    assert_eq!(ceded_coins.len(), 3);
    assert!(
        ceded_coins[0].items.is_empty(),
        "pre-effective period must cede zero"
    );
    assert!(
        !ceded_coins[1].items.is_empty(),
        "in-window period must cede cash flows"
    );
    assert!(
        ceded_coins[2].items.is_empty(),
        "post-expiry period must cede zero"
    );

    let yrt = YrtTreaty {
        treaty_id: "YRT_WINDOW".into(),
        retention: 100_000.0,
        yrt_rates: vec![0.012],
        min_age: 40,
        effective_date: date(2025, 2, 1),
        expiry_date: Some(date(2025, 3, 31)),
    };
    let ctx = TreatyContext {
        issue_age: 40,
        death_benefit_by_period: vec![500_000.0; 3],
        reserve_or_av_by_period: vec![100_000.0; 3],
        monthly: true,
    };
    let ceded_yrt = apply_yrt(&gross, &yrt, &ctx).unwrap();
    assert_eq!(ceded_yrt.len(), 3);
    assert!(
        ceded_yrt[0].items.is_empty(),
        "pre-effective YRT period must produce zero ceded/reimbursement items"
    );
    assert!(
        !ceded_yrt[1].items.is_empty(),
        "in-window YRT period must produce ceded items"
    );
    assert!(
        ceded_yrt[2].items.is_empty(),
        "post-expiry YRT period must produce zero ceded/reimbursement items"
    );
}

#[test]
fn yrt_monthly_divides_annual_rate_by_twelve() {
    let treaty = YrtTreaty {
        treaty_id: "YRT_MONTHLY".into(),
        retention: 100_000.0,
        yrt_rates: vec![0.012], // 1.2% annual -> 0.1% monthly
        min_age: 40,
        effective_date: date(2024, 1, 1),
        expiry_date: None,
    };

    let gross: Vec<PeriodCashFlows> = (1..=12)
        .map(|m| PeriodCashFlows::new(m, date(2025, m, 1)))
        .collect();
    let ctx = TreatyContext {
        issue_age: 40,
        death_benefit_by_period: vec![300_000.0; 12],
        reserve_or_av_by_period: vec![0.0; 12],
        monthly: true,
    };

    let ceded = apply_yrt(&gross, &treaty, &ctx).unwrap();
    assert_eq!(ceded.len(), 12);

    // NAAR = 300,000; ceded_aar = 200,000; monthly yrt_rate = 0.012 / 12 = 0.001
    // Monthly YRT premium = 200,000 * 0.001 = 200.0; 12 months sum to annual 2,400.0.
    let mut annual_sum = 0.0;
    for p in &ceded {
        let prem = p
            .items
            .iter()
            .find(|i| matches!(&i.category, CashFlowCategory::Custom(s) if s == "yrt_premium"))
            .expect("monthly yrt_premium must exist");
        assert!((prem.amount - 200.0).abs() < 1e-10);
        annual_sum += prem.amount;
    }
    assert!((annual_sum - 2_400.0).abs() < 1e-9);
}

#[test]
fn yrt_rejects_out_of_range_age_and_short_context_vectors() {
    let treaty = YrtTreaty {
        treaty_id: "YRT_BOUNDS".into(),
        retention: 100_000.0,
        yrt_rates: vec![0.002, 0.003], // ages 40..=41 only
        min_age: 40,
        effective_date: date(2024, 1, 1),
        expiry_date: None,
    };
    assert_eq!(treaty.rate_at_age(39), None);
    assert_eq!(treaty.rate_at_age(40), Some(0.002));
    assert_eq!(treaty.rate_at_age(42), None);

    // Out-of-range attained age (42) must error instead of returning 0.0 rate.
    let gross = vec![
        make_gross_period(1, 5000.0, 1000.0, 0.0),
        make_gross_period(2, 5000.0, 1000.0, 0.0),
        make_gross_period(3, 5000.0, 1000.0, 0.0),
    ];
    let ctx_age = TreatyContext {
        issue_age: 40,
        death_benefit_by_period: vec![500_000.0; 3],
        reserve_or_av_by_period: vec![50_000.0; 3],
        monthly: false,
    };
    assert!(matches!(
        apply_yrt(&gross, &treaty, &ctx_age),
        Err(crate::ActuarialError::MissingData(_))
    ));

    // Truncated death_benefit_by_period must error instead of substituting 0.0.
    let ctx_short = TreatyContext {
        issue_age: 40,
        death_benefit_by_period: vec![500_000.0],
        reserve_or_av_by_period: vec![50_000.0; 2],
        monthly: false,
    };
    assert!(matches!(
        apply_yrt(&gross[..2], &treaty, &ctx_short),
        Err(crate::ActuarialError::MissingData(_))
    ));
}

// ========================================================================
// #447 PR 1 tests: validate(), single-source apply_policy_month, hand-worked YRT,
// multi-policy retention, ALM premium categories, and RunManifest provenance
// ========================================================================

#[test]
fn reinsurance_config_validate_rejects_invalid_treaties_and_assignments() {
    // Valid baseline with both treaty types on distinct products.
    let valid = ReinsuranceConfig::parse(
        r#"
[[treaties]]
treaty_type = "coinsurance"
treaty_id = "C1"
ceded_percentage = 0.30
commission_rate = 0.10
effective_date = "2024-01-01"

[[treaties]]
treaty_type = "yrt"
treaty_id = "Y1"
retention = 100000.0
min_age = 30
effective_date = "2024-01-01"
yrt_rates = [0.001, 0.002]

[[assignments]]
treaty_id = "C1"
product_codes = ["ul_standard"]

[[assignments]]
treaty_id = "Y1"
product_codes = ["term_20", "wl_life"]
"#,
    )
    .unwrap();
    assert!(valid.validate().is_ok());
    assert_eq!(
        valid.assigned_product_codes(),
        vec!["term_20", "ul_standard", "wl_life"]
    );

    // Duplicate treaty_id.
    let mut dup_id = valid.clone();
    dup_id.treaties.push(dup_id.treaties[0].clone());
    assert!(dup_id.validate().is_err());

    // Dangling treaty_id in assignment.
    let mut dangling = valid.clone();
    dangling.assignments[0].treaty_id = "NO_SUCH".into();
    assert!(dangling.validate().is_err());

    // Duplicate product_code across two assignments.
    let mut dup_prod = valid.clone();
    dup_prod.assignments[1]
        .product_codes
        .push("ul_standard".into());
    assert!(dup_prod.validate().is_err());

    // Wildcard overlapping explicit assignment.
    let mut wild_overlap = valid.clone();
    wild_overlap.assignments[0].product_codes.clear();
    assert!(wild_overlap.validate().is_err());

    // Out-of-range ceded_percentage & commission_rate.
    let mut bad_pct = valid.clone();
    if let Treaty::Coinsurance(ref mut c) = bad_pct.treaties[0] {
        c.ceded_percentage = 1.2;
    }
    assert!(bad_pct.validate().is_err());

    let mut bad_comm = valid.clone();
    if let Treaty::Coinsurance(ref mut c) = bad_comm.treaties[0] {
        c.commission_rate = Some(-0.01);
    }
    assert!(bad_comm.validate().is_err());

    // Expiry precedes effective date.
    let mut bad_dates = valid.clone();
    if let Treaty::Coinsurance(ref mut c) = bad_dates.treaties[0] {
        c.expiry_date = Some(date(2023, 12, 31));
    }
    assert!(bad_dates.validate().is_err());

    // Negative retention, empty rates, negative rate.
    let mut bad_ret = valid.clone();
    if let Treaty::Yrt(ref mut y) = bad_ret.treaties[1] {
        y.retention = -1.0;
    }
    assert!(bad_ret.validate().is_err());

    let mut empty_rates = valid.clone();
    if let Treaty::Yrt(ref mut y) = empty_rates.treaties[1] {
        y.yrt_rates.clear();
    }
    assert!(empty_rates.validate().is_err());

    let mut neg_rate = valid.clone();
    if let Treaty::Yrt(ref mut y) = neg_rate.treaties[1] {
        y.yrt_rates[0] = -0.001;
    }
    assert!(neg_rate.validate().is_err());
}

/// Hand-computed single-policy YRT month (`spec/reinsurance-engine-wiring` REQ-103, REQ-602):
///   DB_unit = $500,000, BOM_AV_unit = $120,000 -> NAAR_unit = $380,000
///   Retention = $100,000 -> CededAAR_unit = $280,000
///   Attained age 45 -> annual_yrt_rate = 0.00600 -> monthly_rate = 0.0005
///   bom_inforce = 0.92
///   Expected yrt_premium = 280,000 * 0.0005 * 0.92 = $128.80
///   Gross death claim (already inforce-weighted): q_m * DB_unit * bom_inforce = 0.0004 * 500,000 * 0.92 = $184.00
///   Expected ceded_death_claim = 184.00 * (280,000 / 380,000) = $135.57894736842104
#[test]
fn hand_computed_single_policy_yrt_month_matches_to_1e_10() {
    let treaty = Treaty::Yrt(YrtTreaty {
        treaty_id: "YRT_WORKED".into(),
        retention: 100_000.0,
        yrt_rates: vec![0.00600], // age 45
        min_age: 45,
        effective_date: date(2024, 1, 1),
        expiry_date: None,
    });
    let input = PolicyMonthReinsuranceInput {
        projection_date: date(2025, 6, 1),
        attained_age: 45,
        bom_inforce: 0.92,
        death_benefit_unit: 500_000.0,
        reserve_or_av_unit: 120_000.0,
        first_year_premium: 0.0,
        renewal_premium: 400.0,
        death_claims: 184.0,
        surrender_benefits: 50.0,
        maturity_benefit: 0.0,
        monthly: true,
    };

    let ceded = apply_policy_month(&treaty, &input).unwrap();
    let expected_prem = 280_000.0 * (0.00600 / 12.0) * 0.92;
    let expected_claim = 184.0 * (280_000.0 / 380_000.0);
    assert!((ceded.yrt_premium - expected_prem).abs() < 1e-10);
    assert!((ceded.ceded_death_claim - expected_claim).abs() < 1e-10);
    assert_eq!(ceded.ceded_premium, 0.0);
    assert_eq!(ceded.ceding_commission, 0.0);
    assert_eq!(ceded.ceded_surrender, 0.0);
    assert_eq!(ceded.ceded_maturity_benefit, 0.0);
    assert!((ceded.net_ceded_cash_flow() - (expected_claim - expected_prem)).abs() < 1e-10);
}

/// Multi-policy YRT retention proof: ten $80k policies under $100k retention cede $0
/// (whereas a broken block-aggregate check would compare $800k > $100k and over-cede).
/// Adding one $250k policy cedes only the $150k excess on that policy.
#[test]
fn yrt_per_policy_retention_cedes_zero_for_small_policies_and_excess_only_for_large() {
    let treaty = Treaty::Yrt(YrtTreaty {
        treaty_id: "YRT_RET".into(),
        retention: 100_000.0,
        yrt_rates: vec![0.012], // age 40 -> 0.001/mo
        min_age: 40,
        effective_date: date(2024, 1, 1),
        expiry_date: None,
    });
    let small = PolicyMonthReinsuranceInput {
        projection_date: date(2025, 1, 1),
        attained_age: 40,
        bom_inforce: 1.0,
        death_benefit_unit: 80_000.0,
        reserve_or_av_unit: 0.0,
        first_year_premium: 0.0,
        renewal_premium: 0.0,
        death_claims: 80.0,
        surrender_benefits: 0.0,
        maturity_benefit: 0.0,
        monthly: true,
    };
    let mut agg_small = CededMonthFlows::default();
    for _ in 0..10 {
        agg_small.add_assign(apply_policy_month(&treaty, &small).unwrap());
    }
    assert!(
        agg_small.is_zero(),
        "ten $80k policies under $100k retention must cede $0"
    );

    let large = PolicyMonthReinsuranceInput {
        death_benefit_unit: 250_000.0,
        death_claims: 250.0,
        ..small
    };
    let mut agg_mixed = agg_small;
    agg_mixed.add_assign(apply_policy_month(&treaty, &large).unwrap());
    // Only the $250k policy exceeds $100k retention -> ceded_aar = $150k.
    assert!((agg_mixed.yrt_premium - 150_000.0 * 0.001).abs() < 1e-10);
    assert!((agg_mixed.ceded_death_claim - 250.0 * (150_000.0 / 250_000.0)).abs() < 1e-10);
}

/// Verify single-source unification: `apply_coinsurance` now recognizes ALM
/// `first_year_premium` and `renewal_premium` custom categories and matches
/// `apply_policy_month` bit-identically.
#[test]
fn apply_coinsurance_adapter_cedes_alm_split_premiums_and_matches_apply_policy_month() {
    let coins = CoinsuranceTreaty {
        treaty_id: "C_SPLIT".into(),
        ceded_percentage: 0.30,
        commission_rate: Some(0.15),
        effective_date: date(2024, 1, 1),
        expiry_date: None,
    };
    let mut period = PeriodCashFlows::new(1, date(2025, 1, 1));
    period.items.push(CashFlowItem::new(
        CashFlowCategory::Custom("first_year_premium".into()),
        600.0,
    ));
    period.items.push(CashFlowItem::new(
        CashFlowCategory::Custom("renewal_premium".into()),
        400.0,
    ));
    period
        .items
        .push(CashFlowItem::new(CashFlowCategory::DeathClaim, 200.0));
    period
        .items
        .push(CashFlowItem::new(CashFlowCategory::SurrenderBenefit, 50.0));
    period
        .items
        .push(CashFlowItem::new(CashFlowCategory::MaturityBenefit, 20.0));

    let via_adapter = apply_coinsurance(&[period], &coins);
    let via_core = apply_policy_month(
        &Treaty::Coinsurance(coins),
        &PolicyMonthReinsuranceInput {
            projection_date: date(2025, 1, 1),
            attained_age: 0,
            bom_inforce: 1.0,
            death_benefit_unit: 0.0,
            reserve_or_av_unit: 0.0,
            first_year_premium: 600.0,
            renewal_premium: 400.0,
            death_claims: 200.0,
            surrender_benefits: 50.0,
            maturity_benefit: 20.0,
            monthly: true,
        },
    )
    .unwrap();

    let find = |name: &str| {
        via_adapter[0]
            .items
            .iter()
            .find(|i| matches!(&i.category, CashFlowCategory::Custom(s) if s == name))
            .unwrap()
            .amount
    };
    assert_eq!(
        find("ceded_premium").to_bits(),
        via_core.ceded_premium.to_bits()
    );
    assert_eq!(
        find("ceding_commission").to_bits(),
        via_core.ceding_commission.to_bits()
    );
    assert_eq!(
        find("ceded_death_claim").to_bits(),
        via_core.ceded_death_claim.to_bits()
    );
    assert_eq!(
        find("ceded_surrender").to_bits(),
        via_core.ceded_surrender.to_bits()
    );
    assert_eq!(
        find("ceded_maturity_benefit").to_bits(),
        via_core.ceded_maturity_benefit.to_bits()
    );
    assert!((via_core.ceded_premium - 300.0).abs() < 1e-10);
    assert!((via_core.ceding_commission - 45.0).abs() < 1e-10);
}

#[test]
fn manifest_reinsurance_provenance_omitted_when_none_and_discloses_yrt_policy() {
    use crate::common::{ReinsuranceManifestProvenance, YrtReserveCreditPolicy};
    use std::collections::BTreeMap;

    let prov = ReinsuranceManifestProvenance {
        config_path: "reinsurance/example.toml".into(),
        config_hash: "abc123".into(),
        yrt_reserve_credit_policy: YrtReserveCreditPolicy::NoneV1,
        matched_treaties: BTreeMap::from([(
            "ul_standard".into(),
            "COINS_001 (coinsurance)".into(),
        )]),
        yrt_term_unscheduled_blocks: Vec::new(),
        blocks: BTreeMap::new(),
        multi_scenario_blocks: BTreeMap::new(),
    };
    let v = serde_json::to_value(&prov).unwrap();
    assert_eq!(v["yrt_reserve_credit_policy"].as_str(), Some("none_v1"));
    assert!(v.get("yrt_term_unscheduled_blocks").is_none());
    assert!(v.get("blocks").is_none());
    assert!(v.get("multi_scenario_blocks").is_none());
    let rt: ReinsuranceManifestProvenance = serde_json::from_value(v).unwrap();
    assert_eq!(rt, prov);
}

#[test]
fn rei03_hundred_identical_scenarios_preserve_expected_ending_credit_and_track_execution_count() {
    use crate::reinsurance::{BlockReinsuranceSummary, aggregate_multi_scenario_reinsurance};
    use std::collections::BTreeMap;

    let single_block = BlockReinsuranceSummary {
        total_ceded_premium: 14_250.75,
        total_yrt_premium: 1_120.50,
        total_ceding_commission: 2_137.612_5,
        total_ceded_death_claims: 5_000.0,
        total_ceded_surrenders: 800.0,
        total_ceded_maturity_benefits: 0.0,
        total_initial_consideration: 42_000.0,
        total_initial_commission: 4_200.0,
        total_net_ceded_cash_flow: -31_488.362_5,
        ending_reserve_credit: BTreeMap::from([
            ("gaap".into(), 48_910.25),
            ("statutory".into(), 51_325.80),
        ]),
        active_treaties: vec!["COINS_001".into(), "YRT_001".into()],
        active_months: 12,
    };
    let per_scenario_map = BTreeMap::from([("UL_BLK".to_string(), single_block.clone())]);
    let repeated: Vec<_> = (0..100).map(|_| &per_scenario_map).collect();

    let agg = aggregate_multi_scenario_reinsurance(100, repeated);
    let blk = &agg["UL_BLK"];

    assert_eq!(blk.scenario_weighting.scheme, "equal_weight");
    assert_eq!(blk.scenario_weighting.scenario_count, 100);
    assert!((blk.scenario_weighting.uniform_weight - 0.01).abs() < 1e-15);

    // Expected ending reserve credits and cash flows must equal 1x single-scenario (0-ULP),
    // never 100x summed scenario balances (#636 REI-03).
    assert_eq!(
        blk.expected.ending_reserve_credit["statutory"].to_bits(),
        single_block.ending_reserve_credit["statutory"].to_bits()
    );
    assert_eq!(
        blk.expected.ending_reserve_credit["gaap"].to_bits(),
        single_block.ending_reserve_credit["gaap"].to_bits()
    );
    assert_eq!(
        blk.expected.ceded_premium.to_bits(),
        single_block.total_ceded_premium.to_bits()
    );
    assert_eq!(
        blk.expected.net_ceded_cash_flow.to_bits(),
        single_block.total_net_ceded_cash_flow.to_bits()
    );

    let stat_dist = blk.distribution.ending_reserve_credit["statutory"];
    assert_eq!(
        stat_dist.mean.to_bits(),
        single_block.ending_reserve_credit["statutory"].to_bits()
    );
    assert_eq!(stat_dist.min.to_bits(), stat_dist.max.to_bits());
    assert_eq!(stat_dist.cte70.to_bits(), stat_dist.mean.to_bits());
    assert_eq!(stat_dist.cte95.to_bits(), stat_dist.mean.to_bits());

    // Execution totals record the 100-scenario sweep explicitly.
    assert_eq!(blk.execution_totals.scenarios_executed, 100);
    assert_eq!(blk.execution_totals.scenarios_with_block, 100);
    assert_eq!(blk.execution_totals.total_active_months, 1_200);
    assert_eq!(
        blk.execution_totals.active_treaties,
        vec!["COINS_001".to_string(), "YRT_001".to_string()]
    );
}

#[test]
fn rei03_multi_scenario_distribution_computes_exact_tail_stats_across_distinct_credits() {
    use crate::reinsurance::{BlockReinsuranceSummary, aggregate_multi_scenario_reinsurance};
    use std::collections::BTreeMap;

    let mk = |credit: f64, prem: f64, ncf: f64| {
        BTreeMap::from([(
            "BLK".to_string(),
            BlockReinsuranceSummary {
                total_ceded_premium: prem,
                total_net_ceded_cash_flow: ncf,
                ending_reserve_credit: BTreeMap::from([("statutory".into(), credit)]),
                active_treaties: vec!["COINS_001".into()],
                active_months: 6,
                ..Default::default()
            },
        )])
    };
    let maps = [
        mk(100.0, 10.0, -50.0),
        mk(200.0, 20.0, -40.0),
        mk(300.0, 30.0, -30.0),
        mk(400.0, 40.0, -20.0),
    ];
    let agg = aggregate_multi_scenario_reinsurance(4, maps.iter());
    let blk = &agg["BLK"];

    assert!((blk.expected.ending_reserve_credit["statutory"] - 250.0).abs() < 1e-12);
    assert!((blk.expected.ceded_premium - 25.0).abs() < 1e-12);
    let dist = blk.distribution.ending_reserve_credit["statutory"];
    assert!((dist.mean - 250.0).abs() < 1e-12);
    assert!((dist.min - 100.0).abs() < 1e-12);
    assert!((dist.max - 400.0).abs() < 1e-12);
    // Upper-tail CTE70 over 4 samples: tail = 0.30 * 4 = 1.2 -> (400 + 0.2 * 300) / 1.2 = 383.333...
    assert!((dist.cte70 - (460.0 / 1.2)).abs() < 1e-12);
    assert!((dist.cte95 - 400.0).abs() < 1e-12);
    assert_eq!(blk.execution_totals.scenarios_executed, 4);
    assert_eq!(blk.execution_totals.total_active_months, 24);
}

use crate::product::CashFlowDirection;
