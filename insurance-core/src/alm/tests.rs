use super::*;
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::dispatch::AtIssueSolve;
use flexible_engine::duration_stats::KeyRateConfig;
use flexible_engine::{
    DeathBenefitOption, InnerLoopFrequency, InnerLoopValuation, PolicyOverrides, PolicyState,
};

// ── reinvest-dynamic-strategy R6: block liability-duration aggregation ──

#[test]
fn liability_duration_accumulator_pv_weights_best_estimate() {
    let mut acc = LiabilityDurationAccumulator::default();
    // PV-weighted: 100·8 + 300·4 = 2000 over weight 400 ⇒ 5.0 years.
    acc.observe(BEST_ESTIMATE_BASIS, Some(8.0), 100.0);
    acc.observe(BEST_ESTIMATE_BASIS, Some(4.0), 300.0);
    assert!((acc.resolve().unwrap() - 5.0).abs() < 1e-12);
}

#[test]
fn liability_duration_accumulator_ignores_other_bases_and_bad_weights() {
    let mut acc = LiabilityDurationAccumulator::default();
    acc.observe("statutory", Some(9.0), 1000.0); // wrong basis → ignored
    acc.observe(BEST_ESTIMATE_BASIS, None, 1000.0); // no duration → ignored
    acc.observe(BEST_ESTIMATE_BASIS, Some(7.0), 0.0); // zero PV → ignored
    acc.observe(BEST_ESTIMATE_BASIS, Some(7.0), -50.0); // negative PV → ignored
    assert!(acc.resolve().is_none(), "no valid contribution ⇒ None");
}

#[test]
fn liability_duration_accumulator_merge_matches_serial() {
    // Parallel reduction (merge) must equal the single-threaded fold.
    let mut a = LiabilityDurationAccumulator::default();
    a.observe(BEST_ESTIMATE_BASIS, Some(8.0), 100.0);
    let mut b = LiabilityDurationAccumulator::default();
    b.observe(BEST_ESTIMATE_BASIS, Some(4.0), 300.0);
    a.merge(b);
    assert!((a.resolve().unwrap() - 5.0).abs() < 1e-12);
}

#[test]
fn resolve_derive_discount_bootstraps_with_spread() {
    use flexible_engine::discount_spec::DiscountDeriveParams;
    let econ = |yc: Option<YieldCurve>| MonthlyEconomicData {
        month: 0,
        risk_free_rate: 0.03,
        credit_spread: 0.0,
        yield_curve: yc,
        factor_values: None,
        derived: Vec::new(),
        equity_return: None,
    };
    let yc = YieldCurve::new(vec![(12, 0.03), (60, 0.035), (120, 0.04)]);
    let params = DiscountDeriveParams {
        rating: "A".into(),
        asset_class: "Corporate".into(),
        spread_bps: 100.0,
        coupon_frequency: 2,
    };

    let df_120 = match resolve_derive_discount_from_econ(&params, &econ(Some(yc.clone())), None, 0)
        .unwrap()
    {
        DiscountSource::Curve(c) => {
            assert_eq!(c.discount_factor(0), 1.0);
            assert!(c.discount_factor(12) > c.discount_factor(120)); // decreasing
            c.discount_factor(120)
        }
        DiscountSource::Flat(_) | DiscountSource::ForwardSeries { .. } => {
            panic!("expected a curve")
        }
    };

    // A positive spread lowers discount factors vs zero spread.
    let no_spread = DiscountDeriveParams {
        spread_bps: 0.0,
        ..params.clone()
    };
    let df_120_no_spread =
        match resolve_derive_discount_from_econ(&no_spread, &econ(Some(yc)), None, 0).unwrap() {
            DiscountSource::Curve(c) => c.discount_factor(120),
            DiscountSource::Flat(_) | DiscountSource::ForwardSeries { .. } => {
                panic!("expected a curve")
            }
        };
    assert!(
        df_120 < df_120_no_spread,
        "spread should lower discount factors"
    );

    // No yield curve in the scenario => error (never a silent flat fallback).
    assert!(resolve_derive_discount_from_econ(&params, &econ(None), None, 0).is_err());
}

#[test]
fn resolve_derive_discount_uses_per_tenor_table_when_rating_present() {
    use crate::alm::credit_spread::{CreditSpreadTable, GradingMethod};
    use flexible_engine::discount_spec::DiscountDeriveParams;

    let econ = MonthlyEconomicData {
        month: 0,
        risk_free_rate: 0.03,
        credit_spread: 0.0,
        yield_curve: Some(YieldCurve::new(vec![(12, 0.03), (120, 0.04)])),
        factor_values: None,
        derived: Vec::new(),
        equity_return: None,
    };

    // Table: NAIC 2 / Corporate at a much wider spread (300bps) than the
    // flat fallback (10bps) so the two paths are clearly distinguishable.
    let csv = {
        use std::io::Write;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(f, "Rating,Asset_Class,Tenor_Months,Spread").unwrap();
        writeln!(f, "2,Corporate,12,0.0300").unwrap();
        writeln!(f, "2,Corporate,120,0.0300").unwrap();
        f
    };
    let current = CreditSpreadTable::from_csv(csv.path()).unwrap();
    let graded = GradedCreditSpreads::new(
        current.clone(),
        current,
        GradingMethod::Linear { grading_months: 0 },
    );

    // Rating present in the table -> per-tenor (300bps) spread applied.
    let present = DiscountDeriveParams {
        rating: "2".into(),
        asset_class: "Corporate".into(),
        spread_bps: 10.0, // flat fallback, much smaller
        coupon_frequency: 2,
    };
    let df_table =
        match resolve_derive_discount_from_econ(&present, &econ, Some(&graded), 0).unwrap() {
            DiscountSource::Curve(c) => c.discount_factor(120),
            DiscountSource::Flat(_) | DiscountSource::ForwardSeries { .. } => {
                panic!("expected a curve")
            }
        };

    // Rating absent (NAIC 4 not in the table) -> flat 10bps fallback, NOT
    // the table's default_spread.
    let absent = DiscountDeriveParams {
        rating: "4".into(),
        ..present.clone()
    };
    let df_flat = match resolve_derive_discount_from_econ(&absent, &econ, Some(&graded), 0).unwrap()
    {
        DiscountSource::Curve(c) => c.discount_factor(120),
        DiscountSource::Flat(_) | DiscountSource::ForwardSeries { .. } => {
            panic!("expected a curve")
        }
    };

    // The 300bps table spread discounts more steeply than the 10bps flat.
    assert!(
        df_table < df_flat,
        "per-tenor table spread (300bps) should discount more than flat 10bps: \
         table={df_table}, flat={df_flat}"
    );
}

const TEST_START_DATE: fn() -> NaiveDate = || NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();

pub(super) fn test_mortality() -> MortalityAssumptionSet {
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

pub(super) fn test_product(key: &str) -> UniversalLifeProduct {
    UniversalLifeProduct::new(key, 35, 250_000.0, 3_000.0)
}

pub(super) fn test_block(block_id: &str, product_key: &str, num_policies: usize) -> BlockState {
    let policies: Vec<PolicyStateEntry> = (0..num_policies)
        .map(|i| {
            let face = 250_000.0;
            let premium = 3_000.0;
            PolicyStateEntry {
                policy_id: format!("P{}", i),
                state: PolicyState::with_details(premium / 12.0, face, 35),
                product_key: product_key.to_string(),
                product_id: product_key.to_string(),
                overrides: PolicyOverrides {
                    face_amount: face,
                    annual_premium: premium,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: TEST_START_DATE(),
                vul_returns: None,
                contract: ContractState::None,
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
}

/// spec/variable-annuity FR-3 / FR-6 (acceptance 5): a VA block steps on
/// the deferred chassis. Month 1 collects the consideration, takes the
/// elective withdrawal, grows the fund and charges the contract; the
/// block's items carry every flow, the account value is the reported
/// liability under its own name, and the product takes no credited rate.
#[test]
fn variable_annuity_block_marches_on_the_deferred_chassis() {
    use actuarial_math::annuity::{SeparateAccountOption, VaProductTemplate};
    use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
    use actuarial_math::product::ProjectionItem;
    use flexible_engine::{AssetClass, VulReturnAssumption};

    let mortality = test_mortality();
    let lapse = LapseTable::new_simple(
        vec![0.05; 50],
        LapseMetadata::new(
            "Test_Lapse".into(),
            "Unit Test".into(),
            "1.0".into(),
            LapseBasis::HealthyLife,
        ),
        1,
        50,
    )
    .unwrap();
    let product_key = "VA_T";
    let template = VaProductTemplate {
        rebalancing: Default::default(),
        glwb: None,
        product_code: product_key.to_string(),
        me_rate: 0.0120,
        admin_rate: 0.0015,
        surrender_charge: vec![0.07, 0.06, 0.05],
        free_withdrawal_pct: 0.10,
        gmdb: None,
        gmab: None,
        gmmb: None,
        gmib: None,
        options: vec![
            SeparateAccountOption {
                class: AssetClass::Equity,
                expense_annual: 0.0065,
                gross_return_annual: 0.08,
            },
            SeparateAccountOption {
                class: AssetClass::FixedIncome,
                expense_annual: 0.0035,
                gross_return_annual: 0.045,
            },
        ],
        default_allocation: HashMap::from([
            (AssetClass::Equity, 0.6),
            (AssetClass::FixedIncome, 0.4),
        ]),
    };
    let va = DeferredAnnuityBlockProduct::new(
        product_key.to_string(),
        60,
        actuarial_math::annuity::DeferredAnnuityTemplate::Variable(Box::new(template.clone())),
        HashMap::new(),
    );
    let mut products = HashMap::new();
    products.insert(
        product_key.to_string(),
        Arc::new(BlockProduct::DeferredAnnuity(va)),
    );
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let entries: Vec<PolicyStateEntry> = [100_000.0, 50_000.0]
        .iter()
        .enumerate()
        .map(|(i, &consideration)| {
            let state = PolicyState::with_details(0.0, 0.0, 60);
            PolicyStateEntry {
                policy_id: format!("V{i}"),
                state,
                product_key: product_key.to_string(),
                product_id: product_key.to_string(),
                overrides: PolicyOverrides {
                    face_amount: 0.0,
                    annual_premium: consideration,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: TEST_START_DATE(),
                vul_returns: Some(VulReturnAssumption::Deterministic {
                    allocations: template.default_allocation.clone(),
                    returns: template.gross_returns_by_class(),
                }),
                contract: ContractState::DeferredAnnuity {
                    state: Default::default(),
                },
            }
        })
        .collect();
    let mut blocks = vec![BlockState {
        block_id: "block_0".to_string(),
        asset_portfolio: AssetPortfolio::new(0.0),
        policies: entries,
        credited_rates: std::collections::BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: std::collections::BTreeMap::new(),
        dividend_scales: Default::default(),
        month_results: Vec::new(),
    }];
    let econ = EconomicScenario {
        months: (0..4)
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
        projection_months: 3,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_lapse(&lapse)
        .with_withdrawal_utilization(1.0);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.to_string(), assumptions);

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
    );
    let months = &result.block_results["block_0"];
    assert_eq!(months.len(), 4, "inception plus three marched months");
    let m1 = &months[1];
    let items = &m1.cash_flows.items;
    assert!((m1.cash_flows.premiums_received - 150_000.0).abs() < 1e-9);
    // Utilization 1 on a 10 % allowance: 15,000 withdrawn, no charge.
    assert!((items[&ProjectionItem::WithdrawalAmount] - 15_000.0).abs() < 1e-9);
    assert!(!items.contains_key(&ProjectionItem::WithdrawalSurrenderCharge));
    assert!(
        items[&ProjectionItem::InterestCredited] > 0.0,
        "fund growth credited"
    );
    assert!(
        items[&ProjectionItem::ExpenseCharges] > 0.0,
        "contract charges"
    );
    assert!(items[&ProjectionItem::DeathClaims] > 0.0);
    assert!(items[&ProjectionItem::SurrenderBenefits] > 0.0);
    assert!(
        !items.contains_key(&ProjectionItem::CoiCharge),
        "no COI on an annuity"
    );
    // The liability is the account value under its own name, and the
    // credited-rate phase never saw the product.
    let av: f64 = blocks[0]
        .policies
        .iter()
        .map(|p| p.state.account_value * p.state.inforce)
        .sum();
    let m3 = &months[3];
    assert!(
        (m3.total_reserves[block_product::ACCOUNT_VALUE_BASIS] - av).abs() < 1e-6,
        "{} vs {av}",
        m3.total_reserves[block_product::ACCOUNT_VALUE_BASIS]
    );
    assert!(!m3.total_reserves.contains_key("statutory"));
    assert!(
        blocks[0].credited_rates.is_empty(),
        "a VA takes no credited rate"
    );
    assert!(
        (m1.total_account_value
            - blocks[0]
                .month_results
                .get(1)
                .map_or(m1.total_account_value, |r| r.total_account_value))
        .abs()
            < 1e-9
    );
    // The carry survives the step.
    let ContractState::DeferredAnnuity { state: carry } = &blocks[0].policies[0].contract else {
        panic!("a VA policy keeps its VA state");
    };
    assert!((carry.free_wd_base - 100_000.0).abs() < 1e-9);
    assert_eq!(carry.free_wd_remaining, 0.0);
}

/// `spec/fixed-annuity` T-304: a two-policy fixed-annuity block marched
/// across the guarantee period's end. Policy months 59 and 60 credit the
/// rate locked at issue, 61 the block's rate from the product's
/// strategy, and the account value is the reported liability.
#[test]
fn fixed_annuity_block_renews_at_the_block_rate_after_the_guarantee() {
    use actuarial_math::annuity::{DeferredAnnuityTemplate, FixedAnnuityTemplate};
    use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
    use actuarial_math::policy_month::deferred_annuity::{CreditState, DeferredAnnuityState};
    use actuarial_math::product::ProjectionItem;

    let mortality = test_mortality();
    let lapse = LapseTable::new_simple(
        vec![0.05; 50],
        LapseMetadata::new(
            "Test_Lapse".into(),
            "Unit Test".into(),
            "1.0".into(),
            LapseBasis::HealthyLife,
        ),
        1,
        50,
    )
    .unwrap();
    let product_key = "FA_T";
    let fa = DeferredAnnuityBlockProduct::new(
        product_key.to_string(),
        60,
        DeferredAnnuityTemplate::Fixed(FixedAnnuityTemplate {
            product_code: product_key.to_string(),
            declared_rate: 0.0445,
            gmir: 0.0025,
            guarantee_years: 5,
            nonforfeiture_rate: 0.028,
            surrender_charge: vec![0.09, 0.08, 0.07, 0.06, 0.05],
            free_withdrawal_pct: 0.10,
        }),
        HashMap::new(),
    );
    let mut products = HashMap::new();
    products.insert(
        product_key.to_string(),
        Arc::new(BlockProduct::DeferredAnnuity(fa)),
    );
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let entries: Vec<PolicyStateEntry> = [100_000.0, 50_000.0]
        .iter()
        .enumerate()
        .map(|(i, &av)| {
            let mut state = PolicyState::with_details(av, 0.0, 60);
            state.policy_month = 59;
            state.attained_age_months = 60 * 12 + 58;
            PolicyStateEntry {
                policy_id: format!("F{i}"),
                state,
                product_key: product_key.to_string(),
                product_id: product_key.to_string(),
                overrides: PolicyOverrides {
                    face_amount: 0.0,
                    annual_premium: av,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: TEST_START_DATE(),
                vul_returns: None,
                contract: ContractState::DeferredAnnuity {
                    state: DeferredAnnuityState {
                        account_value: av,
                        free_wd_base: av,
                        free_wd_remaining: 0.1 * av,
                        credit: CreditState::declared(0.0445, 60, 0.028),
                        mgsv: 0.8 * av,
                        ..Default::default()
                    },
                },
            }
        })
        .collect();
    let mut blocks = vec![BlockState {
        block_id: "block_0".to_string(),
        asset_portfolio: AssetPortfolio::new(0.0),
        policies: entries,
        credited_rates: std::collections::BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: std::collections::BTreeMap::new(),
        dividend_scales: Default::default(),
        month_results: Vec::new(),
    }];
    let econ = EconomicScenario {
        months: (0..4)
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
        projection_months: 3,
        seed_credited_rate: 0.03,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert(
        "block_0".to_string(),
        Box::new(DeclaredSchedule {
            rates: vec![0.03; 4],
        }),
    );
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_lapse(&lapse);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.to_string(), assumptions);

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
    );
    let months = &result.block_results["block_0"];
    assert_eq!(months.len(), 4, "inception plus three marched months");
    let monthly = |annual: f64| (1.0_f64 + annual).powf(1.0 / 12.0) - 1.0;
    // No withdrawals, so a month's interest is its opening AV in force at
    // the month's rate.
    let rate = |k: usize| {
        months[k].cash_flows.items[&ProjectionItem::InterestCredited]
            / months[k - 1].total_account_value
    };
    assert!(
        (rate(2) - monthly(0.0445)).abs() < 1e-12,
        "month 60 is locked"
    );
    assert!((rate(3) - monthly(0.03)).abs() < 1e-12, "month 61 renews");
    assert_eq!(blocks[0].credited_rates.get(product_key), Some(&0.03));
    let av: f64 = blocks[0]
        .policies
        .iter()
        .map(|p| p.state.account_value * p.state.inforce)
        .sum();
    assert!((months[3].total_reserves[block_product::ACCOUNT_VALUE_BASIS] - av).abs() < 1e-6);
    assert!((months[3].total_account_value - av).abs() < 1e-6);
}

#[test]
fn phase_timers_record_liability_capture_and_reconciliation() {
    let mortality = test_mortality();
    let product_key = "UL_PHASE";
    let mut products = HashMap::new();
    products.insert(
        product_key.to_string(),
        Arc::new(BlockProduct::from(test_product(product_key))),
    );
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
            .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit);
    let mut blocks = vec![test_block("block_0", product_key, 2)];
    let config = AlmRunConfig {
        projection_months: 2,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..3)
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
        },
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(
        product_key.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04),
    );
    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
    );
    assert!(
        result.liability_step_elapsed > std::time::Duration::ZERO,
        "liability step must be timed"
    );
    assert!(
        result.assurance_capture_elapsed > std::time::Duration::ZERO,
        "assurance capture must be timed"
    );
    assert!(
        result.reconciliation_elapsed > std::time::Duration::ZERO,
        "end-of-run reconciliation must be timed"
    );
    assert!(!result.population_observations.is_empty());
}

#[test]
fn alm_run_reconcile_elapsed_is_disjoint_from_march() {
    let mortality = test_mortality();
    let product_key = "UL_DISJOINT";
    let mut products = HashMap::new();
    products.insert(
        product_key.to_string(),
        Arc::new(BlockProduct::from(test_product(product_key))),
    );
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
            .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit);
    let mut blocks = vec![test_block("block_0", product_key, 3)];
    let config = AlmRunConfig {
        projection_months: 3,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..4)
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
        },
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(
        product_key.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04),
    );

    let outer = std::time::Instant::now();
    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
    );
    let outer_elapsed = outer.elapsed();

    assert!(
        result.reconcile_elapsed > std::time::Duration::ZERO,
        "reconcile_elapsed must be positive on a completed run"
    );
    assert!(
        result.reconcile_elapsed >= result.reconciliation_elapsed,
        "reconcile_elapsed ({:?}) must contain reconciliation_elapsed ({:?})",
        result.reconcile_elapsed,
        result.reconciliation_elapsed,
    );
    assert!(
        outer_elapsed >= result.elapsed + result.reconcile_elapsed,
        "outer wall ({:?}) must be >= elapsed ({:?}) + reconcile_elapsed ({:?})",
        outer_elapsed,
        result.elapsed,
        result.reconcile_elapsed,
    );
}

#[test]
fn alm_run_validation_failure_reports_zero_reconcile_elapsed() {
    use crate::alm::BondPortfolioAssetModel;
    use crate::alm::reinvestment::DynamicStrategyConfig;
    use actuarial_math::reinsurance::{
        CoinsuranceTreaty, ReinsuranceConfig, Treaty, TreatyAssignment,
    };

    let mortality = test_mortality();
    let product_key = "UL_INVALID";
    let mut products = HashMap::new();
    products.insert(
        product_key.to_string(),
        Arc::new(BlockProduct::from(test_product(product_key))),
    );
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products.clone(), AlmParallelConfig::sequential());
    let mut blocks = vec![test_block("block_0", product_key, 1)];
    let config = AlmRunConfig {
        projection_months: 3,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..4)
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
        },
        projection_start_date: TEST_START_DATE(),
    };
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(
        product_key.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04),
    );
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));

    // Early return 1: validate_alm_run failure (missing asset model for block_0).
    let empty_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    let r1 = orchestrator.run(
        &mut blocks,
        &config,
        &empty_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
    );
    assert!(r1.block_results.is_empty());
    assert_eq!(r1.reconcile_elapsed, std::time::Duration::ZERO);
    assert!(
        r1.diagnostics
            .iter()
            .any(|d| d.category == crate::diagnostics::DiagnosticCategory::ValidationFailed)
    );

    // Early return 2: validate_reinsurance failure (reinsurance + krd_immunization conflict).
    let reins_cfg = ReinsuranceConfig {
        treaties: vec![Treaty::Coinsurance(CoinsuranceTreaty {
            treaty_id: "COINS_01".into(),
            ceded_percentage: 0.25,
            commission_rate: None,
            effective_date: TEST_START_DATE(),
            expiry_date: None,
        })],
        assignments: vec![TreatyAssignment {
            treaty_id: "COINS_01".into(),
            product_codes: vec![product_key.into()],
        }],
    };
    let orch_reins =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
            .with_reinsurance(reins_cfg)
            .unwrap();
    let mut bond_model = BondPortfolioAssetModel::new();
    bond_model.dynamic = Some(
        toml::from_str::<DynamicStrategyConfig>(
            "[krd_immunization]\ncandidates = [{ tenor_months = 24 }, { tenor_months = 120 }]",
        )
        .unwrap(),
    );
    let mut krd_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    krd_models.insert("block_0".to_string(), Box::new(bond_model));
    let r2 = orch_reins.run(
        &mut blocks,
        &config,
        &krd_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
    );
    assert!(r2.block_results.is_empty());
    assert_eq!(r2.reconcile_elapsed, std::time::Duration::ZERO);
    assert!(
        r2.diagnostics
            .iter()
            .any(|d| d.category == crate::diagnostics::DiagnosticCategory::ValidationFailed)
    );
}

#[test]
fn vul_policy_credits_at_weighted_net_separate_account_return() {
    // VA-4/VA-5: a policy whose entry carries `vul_returns` credits at the
    // allocation-weighted net asset-class return. 60% Equity (net 6.75%) /
    // 40% FixedIncome (net 3.25%) ⇒ weighted monthly ≈ 0.43408% — distinctly
    // above the 4% seed (0.32737%/mo).
    use flexible_engine::{AssetClass, VulReturnAssumption};

    let mortality = test_mortality();
    let product_key = "VUL_T";
    let product = Arc::new(BlockProduct::from(test_product(product_key)));
    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product);
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let alloc = HashMap::from([(AssetClass::Equity, 0.6), (AssetClass::FixedIncome, 0.4)]);
    let net = HashMap::from([
        (AssetClass::Equity, 0.0675),
        (AssetClass::FixedIncome, 0.0325),
    ]);
    let mut state = PolicyState::with_details(100_000.0, 250_000.0, 35);
    state.cumulative_premiums = 0.0;
    state.tax_basis = 0.0;
    let entry = PolicyStateEntry {
        policy_id: "P0".to_string(),
        state,
        product_key: product_key.to_string(),
        product_id: product_key.to_string(),
        overrides: PolicyOverrides {
            face_amount: 250_000.0,
            annual_premium: 0.0,
            premium_mode: None,
            minimum_monthly_premium: None,
        },
        issue_date: TEST_START_DATE(),
        vul_returns: Some(VulReturnAssumption::Deterministic {
            allocations: alloc,
            returns: net,
        }),
        contract: ContractState::None,
    };
    let initial_av = entry.state.account_value;
    let mut blocks = vec![BlockState {
        block_id: "block_0".to_string(),
        asset_portfolio: AssetPortfolio::new(initial_av * 1.05),
        policies: vec![entry],
        credited_rates: std::collections::BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: std::collections::BTreeMap::new(),
        dividend_scales: Default::default(),
        month_results: Vec::new(),
    }];

    let econ = EconomicScenario {
        months: (0..3)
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
        projection_months: 2,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.to_string(), assumptions);

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
    );

    // Month 0 = inception (AV = 100k), month 1 = first marched month.
    let av0 = result.block_results["block_0"][0].total_account_value;
    let av1 = result.block_results["block_0"][1].total_account_value;
    let implied = av1 / av0 - 1.0;
    let weighted = 0.6 * ((1.0_f64 + 0.0675).powf(1.0 / 12.0) - 1.0)
        + 0.4 * ((1.0_f64 + 0.0325).powf(1.0 / 12.0) - 1.0);
    let seed_monthly = (1.0_f64 + 0.04).powf(1.0 / 12.0) - 1.0;
    // AV growth = credited interest − a small COI on the bare test product,
    // so it sits just below the credited rate and clearly above the 4% seed.
    // (The exact credited rate 0.004342 is pinned end-to-end by the VUL
    // golden: interest / earning_base = the weighted net return.)
    assert!(
        implied > seed_monthly,
        "VUL must credit above the 4% seed: {implied}"
    );
    assert!(
        implied <= weighted + 1e-9,
        "AV growth can't exceed the credited rate"
    );
    assert!(
        weighted - implied < 1e-3,
        "AV growth ≈ the weighted net return (small COI drag): {implied} vs {weighted}"
    );
}

#[test]
fn vul_inner_loop_stochastic_reserve_uses_equity_scenarios() {
    // VR-1/VR-3: the stochastic inner-loop reserve credits a VUL policy at
    // each generated scenario's asset-class return (not the risk-free rate).
    // A VUL entry's CTE reserve therefore differs from the same policy run
    // through the interest-only (risk-free) path.
    use actuarial_math::scenario::ScenarioConfig;
    use actuarial_math::scenario::equity_classes::{
        AssetClassReturnModel, AssetClassSpec, MultiAssetClassConfig,
    };
    use flexible_engine::{
        AssetClass, InnerLoopValuation, StochasticInnerConfig, VulReturnAssumption,
    };

    let mortality = test_mortality();
    let product_key = "VUL_IL";
    let product = test_product(product_key);
    let mut products = HashMap::new();
    products.insert(
        product_key.to_string(),
        Arc::new(BlockProduct::from(product.clone())),
    );
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    // Multi-class inner template: a single Equity GBM class so the generator
    // emits asset_class_returns each month.
    let mut template = ScenarioConfig::goes_style_prescribed();
    template.equity = None;
    template.projection_months = 24;
    template.asset_classes = Some(MultiAssetClassConfig {
        classes: vec![AssetClassSpec {
            class: AssetClass::Equity,
            model: AssetClassReturnModel::Gbm {
                mu: 0.09,
                sigma: 0.17,
            },
            correlation_with_factors: [-0.2, 0.0, 0.0],
            initial_value: 1.0,
        }],
        class_correlations: vec![vec![1.0]],
    });
    let stochastic = StochasticInnerConfig {
        num_scenarios: 40,
        seed: 12345,
        cte_level: 0.70,
        scenario_template: template,
    };

    let make_valuation = || InnerLoopValuation {
        basis_name: "statutory".to_string(),
        assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let make_entry = |vul: Option<VulReturnAssumption>| {
        let mut state = PolicyState::with_details(100_000.0, 250_000.0, 35);
        state.cumulative_premiums = 0.0;
        state.tax_basis = 0.0;
        PolicyStateEntry {
            policy_id: "P0".to_string(),
            state,
            product_key: product_key.to_string(),
            product_id: product_key.to_string(),
            overrides: PolicyOverrides {
                face_amount: 250_000.0,
                annual_premium: 0.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            issue_date: TEST_START_DATE(),
            vul_returns: vul,
            contract: ContractState::None,
        }
    };

    // VUL entry: 100% Equity (the returns are overridden per scenario).
    let vul_entry = make_entry(Some(VulReturnAssumption::Deterministic {
        allocations: HashMap::from([(AssetClass::Equity, 1.0)]),
        returns: HashMap::from([(AssetClass::Equity, 0.04)]),
    }));
    let interest_entry = make_entry(None);

    let factor_values = [0.02, 0.01, 0.005];
    let scenarios = generate_inner_scenarios(&stochastic, factor_values, 0).expect("scenario set");
    let r_vul = orchestrator.policy_standalone_cte(
        &vul_entry,
        &product,
        &make_valuation(),
        &stochastic,
        0.0,
        12,
        &scenarios,
    );
    let r_interest = orchestrator.policy_standalone_cte(
        &interest_entry,
        &product,
        &make_valuation(),
        &stochastic,
        0.0,
        12,
        &scenarios,
    );

    let r_vul = r_vul.expect("VUL stochastic reserve");
    let r_interest = r_interest.expect("interest stochastic reserve");
    assert!(r_vul.is_finite() && r_interest.is_finite());
    // The VUL CTE reserve credits at the equity scenarios (mu 9%, vol 17%),
    // not the ~4% risk-free path — so it must differ materially.
    assert!(
        (r_vul - r_interest).abs() > 1.0,
        "VUL stochastic reserve {r_vul} must differ from the interest path {r_interest}"
    );
}

/// An IUL product for the stochastic inner-loop tests: one 12-month
/// SP500 strategy with an open cap, the holding at 0 %, `index_map`
/// binding SP500 to the scenario's equity class when `mapped`.
fn iul_test_product(key: &str, mapped: bool) -> UniversalLifeProduct {
    use flexible_engine::fund_bucket::{
        ChargeDeductionStrategy, EligibleValueMethod, IndexSegmentConfig,
    };
    let mut product = test_product(key);
    product.indexed_crediting = Some(flexible_engine::product::IndexedCrediting {
        holding_rate_annual: 0.0,
        buy_in_delay_months: 1,
        charge_strategy: ChargeDeductionStrategy::ProRata,
        strategies: vec![(
            IndexSegmentConfig {
                term_months: 12,
                cap: 1.0e9,
                par_rate: 1.0,
                floor: 0.0,
                index_id: "SP500".to_string(),
                buy_in_delay_months: 1,
                eligible_value_method: EligibleValueMethod::default(),
            },
            1.0,
        )],
        index_map: if mapped {
            HashMap::from([("SP500".to_string(), "equity".to_string())])
        } else {
            HashMap::new()
        },
    });
    product
}

/// spec/iul-indexed-crediting FR-6 source 2 / FR-7: the per-scenario
/// inner-loop assumptions carry the scenario's equity path as the
/// product's SP500 series on the current basis, and nothing on the
/// guaranteed basis.
#[test]
fn iul_inner_loop_scenario_binds_the_equity_path_on_the_current_basis() {
    use actuarial_math::ProjectionBasis;
    use actuarial_math::scenario::generator::{GeneratedMonth, GeneratedScenario};
    use flexible_engine::{AssetClass, InnerLoopValuation};

    let mortality = test_mortality();
    let product = iul_test_product("IUL_IL", true);
    let scenario = GeneratedScenario {
        scenario_index: 0,
        months: (0..6)
            .map(|m| GeneratedMonth {
                month: m,
                risk_free_rate: 0.03,
                credit_spread: 0.0,
                yield_curve: Vec::new(),
                equity_return: None,
                asset_class_returns: Some(vec![(AssetClass::Equity, 0.01 * (m + 1) as f64)]),
                factor_values: [0.0; 3],
                derived: Vec::new(),
            })
            .collect(),
    };
    let entry = PolicyStateEntry {
        policy_id: "P0".to_string(),
        state: PolicyState::from_ul_product(&product, 1_000.0),
        product_key: "IUL_IL".to_string(),
        product_id: "IUL_IL".to_string(),
        overrides: PolicyOverrides {
            face_amount: 250_000.0,
            annual_premium: 0.0,
            premium_mode: None,
            minimum_monthly_premium: None,
        },
        issue_date: TEST_START_DATE(),
        vul_returns: None,
        contract: ContractState::None,
    };
    let valuation = |basis| InnerLoopValuation {
        basis_name: "b".to_string(),
        assumptions: FlexibleAssumptions::new(&mortality, 0.04)
            .with_max_months(24)
            .with_projection_basis(basis),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let current = scenario_assumptions_for(
        &entry,
        &product,
        &valuation(ProjectionBasis::Current),
        &scenario,
    );
    let series = &current
        .index_assumptions
        .expect("bound on the current basis")
        .monthly_by_index["SP500"];
    assert_eq!(series.as_slice(), &[0.01, 0.02, 0.03, 0.04, 0.05, 0.06]);

    let guaranteed = scenario_assumptions_for(
        &entry,
        &product,
        &valuation(ProjectionBasis::Guaranteed),
        &scenario,
    );
    assert!(guaranteed.index_assumptions.is_none(), "FR-7: floors only");
}

/// The stochastic CTE reserve of an IUL policy whose strategy index is
/// mapped to the scenario's equity class differs from the same policy
/// with no mapping (segments credit their floor on every scenario).
#[test]
fn iul_inner_loop_stochastic_reserve_uses_the_equity_scenarios() {
    use actuarial_math::scenario::ScenarioConfig;
    use actuarial_math::scenario::equity_classes::{
        AssetClassReturnModel, AssetClassSpec, MultiAssetClassConfig,
    };
    use flexible_engine::fund_bucket::BucketedAccountValue;
    use flexible_engine::{AssetClass, InnerLoopValuation, StochasticInnerConfig};

    let mortality = test_mortality();
    let mut template = ScenarioConfig::goes_style_prescribed();
    template.equity = None;
    template.projection_months = 24;
    template.asset_classes = Some(MultiAssetClassConfig {
        classes: vec![AssetClassSpec {
            class: AssetClass::Equity,
            model: AssetClassReturnModel::Gbm {
                mu: 0.09,
                sigma: 0.17,
            },
            correlation_with_factors: [-0.2, 0.0, 0.0],
            initial_value: 1.0,
        }],
        class_correlations: vec![vec![1.0]],
    });
    let stochastic = StochasticInnerConfig {
        num_scenarios: 40,
        seed: 12345,
        cte_level: 0.70,
        scenario_template: template,
    };
    let scenarios =
        generate_inner_scenarios(&stochastic, [0.02, 0.01, 0.005], 0).expect("scenario set");

    let reserve = |mapped: bool| {
        let key = "IUL_ST";
        let product = iul_test_product(key, mapped);
        let ic = product.indexed_crediting.as_ref().unwrap();
        // 100,000 in the holding, queued for the first sweep.
        let mut buckets = BucketedAccountValue::for_product(
            ic.holding_rate_annual,
            ic.charge_strategy.clone(),
            &ic.strategies,
            100_000.0,
        );
        buckets.record_pending_buy_in(0, 100_000.0);
        let entry = PolicyStateEntry {
            policy_id: "P0".to_string(),
            state: PolicyState::with_buckets(100_000.0, 250_000.0, 35, buckets),
            product_key: key.to_string(),
            product_id: key.to_string(),
            overrides: PolicyOverrides {
                face_amount: 250_000.0,
                annual_premium: 0.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            issue_date: TEST_START_DATE(),
            vul_returns: None,
            contract: ContractState::None,
        };
        let mut products = HashMap::new();
        products.insert(
            key.to_string(),
            Arc::new(BlockProduct::from(product.clone())),
        );
        let orchestrator =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
        let valuation = InnerLoopValuation {
            basis_name: "best_estimate".to_string(),
            assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24),
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        };
        orchestrator
            .policy_standalone_cte(
                &entry,
                &product,
                &valuation,
                &stochastic,
                0.0,
                12,
                &scenarios,
            )
            .expect("IUL stochastic reserve")
    };

    let r_mapped = reserve(true);
    let r_floor = reserve(false);
    assert!(r_mapped.is_finite() && r_floor.is_finite());
    assert!(
        (r_mapped - r_floor).abs() > 1.0,
        "mapped {r_mapped} must differ from the floor-only path {r_floor}"
    );
}

/// O1: the pre-blended VUL path credits what the per-class path it
/// replaced credits — strict bridge, proxy fallback, per-class M&E
/// netting, allocation weighting — month by month, on a two-class
/// allocation with unequal weights and unequal M&E. Tolerance, not
/// equality: the old weighting summed in `HashMap` order, which varies
/// per process.
#[test]
fn vul_blended_inner_returns_match_per_class_path() {
    use actuarial_math::scenario::ScenarioConfig;
    use actuarial_math::scenario::equity_classes::{
        AssetClassReturnModel, AssetClassSpec, MultiAssetClassConfig,
        vul_return_assumption_from_scenario_strict,
    };
    use flexible_engine::product::{VulProxy, VulSeparateAccountOption};
    use flexible_engine::{
        AssetClass, InnerLoopValuation, StochasticInnerConfig, VulReturnAssumption,
    };

    let mortality = test_mortality();
    let mut product = test_product("VUL_BLEND");
    product.separate_account_options = vec![
        VulSeparateAccountOption::new(AssetClass::Equity, 0.012, 0.08, None),
        VulSeparateAccountOption::new(AssetClass::FixedIncome, 0.004, 0.04, None),
    ];
    product.vul_default_proxy = Some(VulProxy {
        tenor_months: 120,
        spread: 0.03,
    });

    let gbm = |class, mu, sigma| AssetClassSpec {
        class,
        model: AssetClassReturnModel::Gbm { mu, sigma },
        correlation_with_factors: [-0.2, 0.0, 0.0],
        initial_value: 1.0,
    };
    let mut template = ScenarioConfig::goes_style_prescribed();
    template.equity = None;
    template.projection_months = 24;
    template.asset_classes = Some(MultiAssetClassConfig {
        classes: vec![
            gbm(AssetClass::Equity, 0.09, 0.17),
            gbm(AssetClass::FixedIncome, 0.04, 0.05),
        ],
        class_correlations: vec![vec![1.0, 0.3], vec![0.3, 1.0]],
    });
    let stochastic = StochasticInnerConfig {
        num_scenarios: 8,
        seed: 4242,
        cte_level: 0.70,
        scenario_template: template,
    };
    let mut scenarios =
        generate_inner_scenarios(&stochastic, [0.02, 0.01, 0.005], 0).expect("scenario set");
    // A month missing an allocated class: the strict bridge errs, so both
    // paths must fall back to the proxy rather than zero-fill.
    if let Some(r) = scenarios[1].months[3].asset_class_returns.as_mut() {
        r.retain(|(c, _)| *c != AssetClass::FixedIncome);
    }

    let valuation = InnerLoopValuation {
        basis_name: "statutory".to_string(),
        assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let entry_with = |allocations: HashMap<AssetClass, f64>| PolicyStateEntry {
        policy_id: "P0".to_string(),
        state: PolicyState::with_details(100_000.0, 250_000.0, 35),
        product_key: "VUL_BLEND".to_string(),
        product_id: "VUL_BLEND".to_string(),
        overrides: PolicyOverrides {
            face_amount: 250_000.0,
            annual_premium: 0.0,
            premium_mode: None,
            minimum_monthly_premium: None,
        },
        issue_date: TEST_START_DATE(),
        vul_returns: Some(VulReturnAssumption::Deterministic {
            returns: HashMap::new(),
            allocations,
        }),
        contract: ContractState::None,
    };
    // The path this change replaced, verbatim.
    let per_class_path = |entry: &PolicyStateEntry, scenario| {
        let alloc = entry.vul_returns.as_ref().unwrap().allocations().clone();
        vul_return_assumption_from_scenario_strict(scenario, alloc.clone())
            .ok()
            .or_else(|| {
                build_proxy_vul_returns(
                    &alloc,
                    &product,
                    actuarial_math::scenario::ScenarioView::Base(scenario),
                )
            })
            .map(|vr| net_inner_vul_returns(vr, &product))
            .expect("a return path")
    };

    let valid = entry_with(HashMap::from([
        (AssetClass::Equity, 0.55),
        (AssetClass::FixedIncome, 0.45),
    ]));
    // Sums to 0.9: the strict bridge rejects it on every scenario.
    let invalid = entry_with(HashMap::from([
        (AssetClass::Equity, 0.5),
        (AssetClass::FixedIncome, 0.4),
    ]));
    for entry in [&valid, &invalid] {
        for scenario in &scenarios {
            let expected = per_class_path(entry, scenario);
            let actual = scenario_assumptions_for(entry, &product, &valuation, scenario)
                .vul_returns
                .expect("a VUL policy keeps a return path");
            // 0 and past-the-end months included: in-range months match numerically,
            // past-the-end months both fail loudly with MissingData.
            for month in 0..=scenario.months.len() as u32 + 2 {
                let (e, a) = (
                    expected.weighted_monthly_return(month),
                    actual.weighted_monthly_return(month),
                );
                if month <= scenario.months.len() as u32 {
                    let (e, a) = (e.unwrap(), a.unwrap());
                    assert!(
                        (e - a).abs() <= 1e-12 * e.abs().max(1e-3),
                        "month {month}: per-class {e} vs blended {a}"
                    );
                } else {
                    assert!(e.is_err(), "month {month}: expected per-class error");
                    assert!(a.is_err(), "month {month}: expected blended error");
                }
            }
        }
    }
    // The scenario path is what fired, blended, on the valid allocation.
    assert!(matches!(
        scenario_assumptions_for(&valid, &product, &valuation, &scenarios[0]).vul_returns,
        Some(VulReturnAssumption::Blended { .. })
    ));
    assert!(
        matches!(
            scenario_assumptions_for(&valid, &product, &valuation, &scenarios[1]).vul_returns,
            Some(VulReturnAssumption::Scenario { .. })
        ),
        "a month missing a class falls back to the proxy"
    );
}

#[test]
fn vul_inner_loop_proxy_fires_when_scenario_lacks_asset_returns() {
    // VR-4: with an INTEREST-ONLY inner template (no asset_class_returns), a
    // VUL policy credits at the product's rate-derived proxy (10y yield +
    // spread), NOT the bare risk-free rate. So a VUL entry under a
    // proxy-carrying product differs from the risk-free (non-VUL) path.
    use actuarial_math::scenario::ScenarioConfig;
    use flexible_engine::product::VulProxy;
    use flexible_engine::{
        AssetClass, InnerLoopValuation, StochasticInnerConfig, VulReturnAssumption,
    };

    let mortality = test_mortality();
    let product_key = "VUL_PX";
    let mut product = test_product(product_key);
    // Required default proxy: 10y (120mo) risk-free + 300bps.
    product.vul_default_proxy = Some(VulProxy {
        tenor_months: 120,
        spread: 0.03,
    });
    let mut products = HashMap::new();
    products.insert(
        product_key.to_string(),
        Arc::new(BlockProduct::from(product.clone())),
    );
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    // Interest-only template (no asset_classes) — the generator emits no
    // asset_class_returns, so the proxy fallback fires for VUL.
    let mut template = ScenarioConfig::goes_style_prescribed();
    template.projection_months = 24;
    let stochastic = StochasticInnerConfig {
        num_scenarios: 40,
        seed: 999,
        cte_level: 0.70,
        scenario_template: template,
    };
    let valuation = || InnerLoopValuation {
        basis_name: "statutory".to_string(),
        assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let entry = |vul: Option<VulReturnAssumption>| {
        let mut state = PolicyState::with_details(100_000.0, 250_000.0, 35);
        state.cumulative_premiums = 0.0;
        state.tax_basis = 0.0;
        PolicyStateEntry {
            policy_id: "P0".to_string(),
            state,
            product_key: product_key.to_string(),
            product_id: product_key.to_string(),
            overrides: PolicyOverrides {
                face_amount: 250_000.0,
                annual_premium: 0.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            issue_date: TEST_START_DATE(),
            vul_returns: vul,
            contract: ContractState::None,
        }
    };
    let vul_entry = entry(Some(VulReturnAssumption::Deterministic {
        allocations: HashMap::from([(AssetClass::Equity, 1.0)]),
        returns: HashMap::from([(AssetClass::Equity, 0.04)]),
    }));
    let interest_entry = entry(None);

    let factor_values = [0.02, 0.01, 0.005];
    let scenarios = generate_inner_scenarios(&stochastic, factor_values, 0).expect("scenario set");
    let r_proxy = orchestrator
        .policy_standalone_cte(
            &vul_entry,
            &product,
            &valuation(),
            &stochastic,
            0.0,
            12,
            &scenarios,
        )
        .expect("proxy reserve");
    let r_riskfree = orchestrator
        .policy_standalone_cte(
            &interest_entry,
            &product,
            &valuation(),
            &stochastic,
            0.0,
            12,
            &scenarios,
        )
        .expect("risk-free reserve");

    // The proxy credits at 10y+300bps, not the short risk-free rate ⇒ the VUL
    // reserve differs. (Without the proxy a VUL policy would fall to risk-free
    // and equal r_riskfree.)
    assert!(
        (r_proxy - r_riskfree).abs() > 1.0,
        "proxy reserve {r_proxy} must differ from the risk-free path {r_riskfree}"
    );
}

#[test]
fn inner_loop_vul_returns_net_per_class_expense() {
    // VR-5: the inner-loop scenario/proxy returns are netted down to the
    // credited rate by subtracting each class's per-option M&E (monthly
    // equivalent of the annual rate). Classes not on the menu net zero.
    use flexible_engine::product::VulSeparateAccountOption;
    use flexible_engine::{AssetClass, VulReturnAssumption};

    let mut product = test_product("VUL_NET");
    product.separate_account_options = vec![VulSeparateAccountOption::new(
        AssetClass::Equity,
        0.012,
        0.08,
        None,
    )];

    let gross = VulReturnAssumption::Scenario {
        allocations: HashMap::from([(AssetClass::Equity, 1.0)]),
        return_series: HashMap::from([(AssetClass::Equity, vec![0.01, 0.02])]),
    };
    let exp_m = (1.0_f64 + 0.012).powf(1.0 / 12.0) - 1.0;
    let net = |g: f64| (1.0 + g) / (1.0 + exp_m) - 1.0; // multiplicative netting
    match net_inner_vul_returns(gross, &product) {
        VulReturnAssumption::Scenario { return_series, .. } => {
            let s = &return_series[&AssetClass::Equity];
            assert!((s[0] - net(0.01)).abs() < 1e-12);
            assert!((s[1] - net(0.02)).abs() < 1e-12);
        }
        _ => panic!("expected Scenario"),
    }

    // FixedIncome isn't on the menu ⇒ nets zero (unchanged).
    let off_menu = VulReturnAssumption::Scenario {
        allocations: HashMap::from([(AssetClass::FixedIncome, 1.0)]),
        return_series: HashMap::from([(AssetClass::FixedIncome, vec![0.005])]),
    };
    match net_inner_vul_returns(off_menu, &product) {
        VulReturnAssumption::Scenario { return_series, .. } => {
            assert!((return_series[&AssetClass::FixedIncome][0] - 0.005).abs() < 1e-12);
        }
        _ => panic!("expected Scenario"),
    }

    // The whole point of multiplicative netting: the monthly net (inner)
    // compounds EXACTLY to the annual net (outer). gross 8%, expense 1.25%.
    use flexible_engine::product::vul_net_rate;
    let g_m = (1.0_f64 + 0.08).powf(1.0 / 12.0) - 1.0;
    let e_m = (1.0_f64 + 0.0125).powf(1.0 / 12.0) - 1.0;
    let net_monthly = vul_net_rate(g_m, e_m);
    let net_annual = vul_net_rate(0.08, 0.0125);
    assert!(
        ((1.0 + net_monthly).powi(12) - (1.0 + net_annual)).abs() < 1e-12,
        "monthly net must compound to annual net"
    );
}

#[test]
fn stochastic_reserve_routes_recipe_dispatch_not_placeholder() {
    // Routing fix: with a recipe basis, policy_standalone_cte uses the
    // recipe-computed `inner_result.reserve` per scenario — NOT the placeholder
    // `reserve_fn`. The sentinel `reserve_fn` (-12345) would surface if the
    // placeholder were wrongly used; the recipe instead yields a positive
    // net-liability CTE.
    use actuarial_math::scenario::ScenarioConfig;
    use flexible_engine::reserve_recipe::{
        ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec, ReserveRecipe, ValuationPremiumSpec,
    };
    use flexible_engine::{InnerLoopValuation, StochasticInnerConfig};

    let mortality = test_mortality();
    let product_key = "REC_STOCH";
    let product = test_product(product_key);
    let mut products = HashMap::new();
    products.insert(
        product_key.to_string(),
        Arc::new(BlockProduct::from(product.clone())),
    );
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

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
    let valuation = InnerLoopValuation {
        basis_name: "statutory".to_string(),
        assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24),
        reserve_fn: Arc::new(|_| -12345.0), // sentinel — must NOT be used (recipe basis)
        premium_per_payment: Some(0.0),     // paid-up ⇒ positive net liability
        floor_at_zero: false,
        recipe: Some(recipe),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let mut template = ScenarioConfig::goes_style_prescribed();
    template.projection_months = 24;
    let stochastic = StochasticInnerConfig {
        num_scenarios: 16,
        seed: 7,
        cte_level: 0.70,
        scenario_template: template,
    };
    let mut state = PolicyState::with_details(100_000.0, 250_000.0, 35);
    state.cumulative_premiums = 0.0;
    state.tax_basis = 0.0;
    let entry = PolicyStateEntry {
        policy_id: "P0".to_string(),
        state,
        product_key: product_key.to_string(),
        product_id: product_key.to_string(),
        overrides: PolicyOverrides {
            face_amount: 250_000.0,
            annual_premium: 0.0,
            premium_mode: None,
            minimum_monthly_premium: None,
        },
        issue_date: TEST_START_DATE(),
        vul_returns: None,
        contract: ContractState::None,
    };

    let scenarios =
        generate_inner_scenarios(&stochastic, [0.02, 0.01, 0.005], 0).expect("scenario set");
    let r = orchestrator
        .policy_standalone_cte(
            &entry,
            &product,
            &valuation,
            &stochastic,
            0.0,
            12,
            &scenarios,
        )
        .expect("recipe stochastic reserve");
    assert!(
        r > 0.0,
        "recipe stochastic reserve should be a positive net liability: {r}"
    );
    assert!(
        (r + 12345.0).abs() > 1.0,
        "must NOT use the placeholder reserve_fn sentinel: {r}"
    );
}

#[test]
fn stochastic_scenario_sets_hoisted_once_per_product_key() {
    // Perf-audit hoist: the scenario config depends only on (seed,
    // alm_month, factor state) — nothing per-policy — so the set is
    // generated once per firing product key and shared across the policy
    // loop. Two properties pin equivalence with the old per-policy
    // regeneration: (1) generation is deterministic, so a shared set is
    // byte-identical to each policy regenerating; (2) the map keys/skips
    // exactly the product keys that reserve stochastically this firing.
    use actuarial_math::scenario::ScenarioConfig;
    use flexible_engine::{InnerLoopConfig, InnerLoopFrequency, StochasticInnerConfig};

    let mut template = ScenarioConfig::goes_style_prescribed();
    template.projection_months = 12;
    let stochastic = StochasticInnerConfig {
        num_scenarios: 8,
        seed: 42,
        cte_level: 0.70,
        scenario_template: template,
    };
    let factors = [0.02, 0.01, 0.005];

    // (1) Determinism: same config ⇒ bit-identical paths.
    let a = generate_inner_scenarios(&stochastic, factors, 3).expect("gen a");
    let b = generate_inner_scenarios(&stochastic, factors, 3).expect("gen b");
    assert_eq!(a.len(), 8);
    for (sa, sb) in a.iter().zip(&b) {
        assert_eq!(sa.months.len(), sb.months.len());
        for (ma, mb) in sa.months.iter().zip(&sb.months) {
            assert_eq!(ma.risk_free_rate.to_bits(), mb.risk_free_rate.to_bits());
        }
    }

    // (2) Keying: two K1 policies share one entry; K2 gets its own;
    // a lapsed K3 policy and a deterministic (no-stochastic) K4 get none.
    let entry = |id: &str, key: &str, inforce: f64| {
        let mut state = PolicyState::with_details(100_000.0, 250_000.0, 35);
        state.inforce = inforce;
        PolicyStateEntry {
            policy_id: id.to_string(),
            state,
            product_key: key.to_string(),
            product_id: key.to_string(),
            overrides: PolicyOverrides {
                face_amount: 250_000.0,
                annual_premium: 0.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            issue_date: TEST_START_DATE(),
            vul_returns: None,
            contract: ContractState::None,
        }
    };
    let policies = vec![
        entry("P0", "K1", 1.0),
        entry("P1", "K1", 1.0),
        entry("P2", "K2", 1.0),
        entry("P3", "K3", 0.0),
        entry("P4", "K4", 1.0),
    ];
    let config = |stoch: Option<StochasticInnerConfig>| InnerLoopConfig {
        valuations: vec![],
        frequency: InnerLoopFrequency::Monthly,
        stochastic: stoch,
    };
    let mut configs = HashMap::new();
    configs.insert("K1".to_string(), config(Some(stochastic.clone())));
    configs.insert("K2".to_string(), config(Some(stochastic.clone())));
    configs.insert("K3".to_string(), config(Some(stochastic.clone())));
    configs.insert("K4".to_string(), config(None));

    let empty_dispatched = HashSet::new();
    let sets =
        build_stochastic_scenario_sets(&policies, &configs, Some(factors), 3, &empty_dispatched);
    let keys: Vec<&String> = sets.keys().collect();
    assert_eq!(sets.len(), 2, "one entry per firing product key: {keys:?}");
    assert_eq!(sets["K1"].len(), 8);
    assert_eq!(sets["K2"].len(), 8);
    assert!(
        !sets.contains_key("K3"),
        "lapsed-only key must not generate"
    );
    assert!(
        !sets.contains_key("K4"),
        "deterministic key must not generate"
    );

    // (3) C2: product keys with identical stochastic configs share one
    // generation (the same allocation, not two copies); a key whose
    // config differs — here only the seed — gets its own set.
    assert!(
        Arc::ptr_eq(&sets["K1"], &sets["K2"]),
        "identical configs must share one generation"
    );
    let mut reseeded = HashMap::new();
    reseeded.insert("K1".to_string(), config(Some(stochastic.clone())));
    reseeded.insert(
        "K2".to_string(),
        config(Some(StochasticInnerConfig {
            seed: 43,
            ..stochastic.clone()
        })),
    );
    let split =
        build_stochastic_scenario_sets(&policies, &reseeded, Some(factors), 3, &empty_dispatched);
    assert!(!Arc::ptr_eq(&split["K1"], &split["K2"]));
    assert_ne!(
        split["K1"][0].months[1].risk_free_rate.to_bits(),
        split["K2"][0].months[1].risk_free_rate.to_bits(),
        "a different seed generates its own set"
    );

    // No factor state ⇒ no stochastic reserving this firing ⇒ empty map.
    assert!(
        build_stochastic_scenario_sets(&policies, &configs, None, 3, &empty_dispatched).is_empty()
    );

    // Issue #430: policies already dispatched (e.g. to GPU) must be skipped so
    // fully dispatched firings do zero redundant CPU CIR generation.
    let all_dispatched: HashSet<String> = policies.iter().map(|p| p.policy_id.clone()).collect();
    assert!(
        build_stochastic_scenario_sets(&policies, &configs, Some(factors), 3, &all_dispatched)
            .is_empty(),
        "fully dispatched firing must skip CPU scenario generation"
    );
    let k1_dispatched: HashSet<String> = policies
        .iter()
        .filter(|p| p.product_key == "K1")
        .map(|p| p.policy_id.clone())
        .collect();
    let partial =
        build_stochastic_scenario_sets(&policies, &configs, Some(factors), 3, &k1_dispatched);
    assert!(!partial.contains_key("K1"), "dispatched K1 must be skipped");
    assert!(
        partial.contains_key("K2"),
        "undispatched K2 must still generate"
    );
}

#[test]
fn stochastic_block_reserves_fire_and_match_across_paths() {
    // End-to-end coverage for the hoisted stochastic branch of
    // compute_block_reserves / _parallel (previously only the direct
    // policy_standalone_cte call was tested): with CIR factor state
    // on the outer scenario and a stochastic inner config, the block
    // reserve (a) actually fires, (b) is bitwise-identical between the
    // sequential and parallel paths (independent consumers of the hoisted
    // scenario sets), and (c) scales linearly across identical policies —
    // every policy prices against the same shared economy.
    use actuarial_math::scenario::ScenarioConfig;
    use flexible_engine::{InnerLoopConfig, InnerLoopFrequency, StochasticInnerConfig};

    let pk = "UL_STOCH_BLOCK";
    let mortality = test_mortality();

    let mut template = ScenarioConfig::goes_style_prescribed();
    template.projection_months = 24;
    let stochastic = StochasticInnerConfig {
        num_scenarios: 8,
        seed: 4242,
        cte_level: 0.70,
        scenario_template: template,
    };

    let make_config = || AlmRunConfig {
        projection_months: 3,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..3)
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
        },
        projection_start_date: TEST_START_DATE(),
    };

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(pk.to_string(), FlexibleAssumptions::new(&mortality, 0.04));

    let run_with = |parallel: bool, num_policies: usize| -> Vec<f64> {
        let mut products = HashMap::new();
        products.insert(
            pk.to_string(),
            Arc::new(BlockProduct::from(test_product(pk))),
        );
        let orchestrator = if parallel {
            AlmOrchestrator::with_parallel_config(
                products,
                AlmParallelConfig {
                    block_parallel_threshold: usize::MAX,
                    policy_parallel_threshold: 1,
                },
            )
        } else {
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
        };
        let mut inner_configs = HashMap::new();
        inner_configs.insert(
            pk.to_string(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "statutory".to_string(),
                    assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24),
                    reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Monthly,
                stochastic: Some(stochastic.clone()),
            },
        );
        let mut blocks = vec![test_block("block_0", pk, num_policies)];
        let result = orchestrator.run(
            &mut blocks,
            &make_config(),
            &asset_models,
            &strategies,
            &assumptions_by_product,
            Some(&inner_configs),
            None,
        );
        result.block_results["block_0"]
            .iter()
            .map(|r| r.total_reserves.get("statutory").copied().unwrap_or(0.0))
            .collect()
    };

    let seq3 = run_with(false, 3);
    assert!(
        seq3.iter().all(|r| r.abs() > 1e-9),
        "stochastic CTE reserve must fire each month: {seq3:?}"
    );

    let par3 = run_with(true, 3);
    assert_eq!(seq3.len(), par3.len());
    for (s, p) in seq3.iter().zip(&par3) {
        assert_eq!(s.to_bits(), p.to_bits(), "seq vs par: {s} vs {p}");
    }

    let seq1 = run_with(false, 1);
    for (s3, s1) in seq3.iter().zip(&seq1) {
        assert!(
            (s3 - 3.0 * s1).abs() < 1e-6 * s1.abs().max(1.0),
            "identical policies must share the economy: {s3} vs 3 × {s1}"
        );
    }
}

#[test]
fn stochastic_block_reserves_one_pass_matches_each_key_alone() {
    // The CTE bases of every product key run as one parallel pass. Keys
    // are independent, so each key's per-policy reserves from the block
    // pass must be bitwise what that key's policies give alone. Policies
    // are interleaved across keys in block order and each key carries two
    // bases, so a wrong job offset or slice shows up as a mismatch.
    use actuarial_math::scenario::ScenarioConfig;
    use flexible_engine::{InnerLoopConfig, InnerLoopFrequency, StochasticInnerConfig};

    let keys = ["UL_ONE_A", "UL_ONE_B"];
    let mortality = test_mortality();
    let mut template = ScenarioConfig::goes_style_prescribed();
    template.projection_months = 36;
    let stochastic = StochasticInnerConfig {
        num_scenarios: 12,
        seed: 31,
        cte_level: 0.70,
        scenario_template: template,
    };
    let mut products = HashMap::new();
    for k in keys {
        products.insert(k.to_string(), Arc::new(BlockProduct::from(test_product(k))));
    }
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
            .with_cte_aggregation_grouping(
                actuarial_math::gpvad::CteAggregationGrouping::ProductKey,
            );
    let basis = |name: &str, rate: f64| InnerLoopValuation {
        basis_name: name.to_string(),
        assumptions: FlexibleAssumptions::new(&mortality, rate).with_max_months(36),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let mut inner_configs = HashMap::new();
    for k in keys {
        inner_configs.insert(
            k.to_string(),
            InnerLoopConfig {
                valuations: vec![basis("statutory", 0.04), basis("best_estimate", 0.05)],
                frequency: InnerLoopFrequency::Monthly,
                stochastic: Some(stochastic.clone()),
            },
        );
    }
    // Five distinct policies, keys interleaved A B A B A.
    let mut block = test_block("block_0", keys[0], 5);
    for (i, p) in block.policies.iter_mut().enumerate() {
        p.product_key = keys[i % 2].to_string();
        p.product_id = keys[i % 2].to_string();
        p.state.account_value = 5_000.0 + 30_000.0 * i as f64;
        p.state.attained_age_months = (35 + 7 * i as u32) * 12;
        p.overrides.face_amount = 200_000.0 + 100_000.0 * i as f64;
    }
    let factors = [0.02, 0.01, 0.005];
    let dispatched = HashSet::new();
    let collector = DiagnosticCollector::new();
    let econ = test_econ_scenario();
    let pass = |policies: &[PolicyStateEntry], parallel: bool| {
        let scenarios =
            build_stochastic_scenario_sets(policies, &inner_configs, Some(factors), 0, &dispatched);
        orchestrator.stochastic_block_reserves(&StochasticBlockInputs {
            policies,
            inner_loop_configs: &inner_configs,
            stochastic_scenarios: &scenarios,
            alm_month: 0,
            valuation_date: TEST_START_DATE(),
            dispatched_ids: &dispatched,
            parallel,
            block_id: "block_0",
            collector: &collector,
            starting_assets_explicit: 0.0,
            block_earned_annual: 0.04,
            economic_scenario: &econ,
        })
    };
    let alone: HashMap<(String, String), f64> = keys
        .iter()
        .flat_map(|k| {
            let own: Vec<PolicyStateEntry> = block
                .policies
                .iter()
                .filter(|p| p.product_key == *k)
                .cloned()
                .collect();
            pass(&own, false)
        })
        .collect();
    assert_eq!(alone.len(), 10, "5 policies × 2 bases");
    for parallel in [false, true] {
        let together = pass(&block.policies, parallel);
        assert_eq!(together.len(), alone.len());
        for (k, v) in &alone {
            assert_eq!(
                together[k].to_bits(),
                v.to_bits(),
                "parallel={parallel}: {k:?} differs from its key alone"
            );
        }
    }
}

#[test]
fn stochastic_block_reserve_is_cte_of_the_aggregate_not_sum_of_ctes() {
    // aggregate-gpvad-reserve PR-4, REQ-401: a block of ≥ 2 (distinct)
    // policies reserves CTE(Σ_p reserve[p][s]) over scenarios, verified
    // against `gpvad::aggregate_cte` on the per-policy per-scenario values
    // from the same projection code; the allocation is additive; the
    // sequential and parallel seams agree bitwise; and the standalone
    // per-policy CTEs (D-5) sum to at least the block reserve.
    use actuarial_math::scenario::ScenarioConfig;
    use flexible_engine::{InnerLoopConfig, InnerLoopFrequency, StochasticInnerConfig};

    let pk = "UL_AGG";
    let mortality = test_mortality();
    let mut template = ScenarioConfig::goes_style_prescribed();
    template.projection_months = 36;
    let stochastic = StochasticInnerConfig {
        num_scenarios: 20,
        seed: 777,
        cte_level: 0.70,
        scenario_template: template,
    };
    let mut products = HashMap::new();
    products.insert(
        pk.to_string(),
        Arc::new(BlockProduct::from(test_product(pk))),
    );
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
    let mut inner_configs = HashMap::new();
    inner_configs.insert(
        pk.to_string(),
        InnerLoopConfig {
            valuations: vec![InnerLoopValuation {
                basis_name: "statutory".to_string(),
                assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(36),
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }],
            frequency: InnerLoopFrequency::Monthly,
            stochastic: Some(stochastic.clone()),
        },
    );
    // Three distinct policies: different account values, faces and ages.
    let mut block = test_block("block_0", pk, 3);
    for (i, p) in block.policies.iter_mut().enumerate() {
        p.state.account_value = 5_000.0 + 40_000.0 * i as f64;
        p.state.attained_age_months = (35 + 12 * i as u32) * 12;
        p.overrides.face_amount = 250_000.0 + 150_000.0 * i as f64;
    }
    let policies = &block.policies;
    let factors = [0.02, 0.01, 0.005];
    let dispatched = HashSet::new();
    let scenarios =
        build_stochastic_scenario_sets(policies, &inner_configs, Some(factors), 0, &dispatched);
    let collector = DiagnosticCollector::new();
    let econ = test_econ_scenario();
    let inputs = |parallel: bool| StochasticBlockInputs {
        policies,
        inner_loop_configs: &inner_configs,
        stochastic_scenarios: &scenarios,
        alm_month: 0,
        valuation_date: TEST_START_DATE(),
        dispatched_ids: &dispatched,
        parallel,
        block_id: "block_0",
        collector: &collector,
        starting_assets_explicit: 0.0,
        block_earned_annual: 0.04,
        economic_scenario: &econ,
    };
    let seq = orchestrator.stochastic_block_reserves(&inputs(false));
    let par = orchestrator.stochastic_block_reserves(&inputs(true));
    assert_eq!(seq.len(), 3);
    for (k, v) in &seq {
        assert_eq!(v.to_bits(), par[k].to_bits(), "seq vs par at {k:?}");
    }
    let block_reserve: f64 = seq.values().sum();

    // The reference: per-policy per-scenario values from the same
    // projection code, summed per scenario, CTE over scenarios.
    let product = test_product(pk);
    let valuation = &inner_configs[pk].valuations[0];
    let set = &scenarios[pk];
    // The pass resolves the premium schedule from the product mode.
    let mode = product.premium_mode.max(1);
    let (ppp, interval) = (3_000.0 / mode as f64, 12 / mode);
    let per_policy: Vec<Vec<f64>> = policies
        .iter()
        .map(|e| {
            orchestrator
                .compute_stochastic_scenario_reserves(e, &product, valuation, ppp, interval, set)
                .expect("projects")
                .into_iter()
                .map(|r| r.expect("every scenario projects"))
                .collect()
        })
        .collect();
    let sums: Vec<f64> = (0..set.len())
        .map(|s| per_policy.iter().map(|v| v[s]).sum())
        .collect();
    let expected = aggregate_cte(&sums, stochastic.cte_level).cte;
    assert!(
        (block_reserve - expected).abs() <= 1e-9 * expected.abs().max(1.0),
        "block reserve {block_reserve} must be CTE(Σ) {expected}"
    );
    // Σ CTE(policy) ≥ CTE(Σ): the standalone CTEs are not the reserve.
    let sum_of_ctes: f64 = policies
        .iter()
        .map(|e| {
            orchestrator
                .policy_standalone_cte(e, &product, valuation, &stochastic, ppp, interval, set)
                .expect("standalone cte")
        })
        .sum();
    assert!(
        sum_of_ctes >= expected - 1e-9 * expected.abs().max(1.0),
        "Σ CTE(policy) {sum_of_ctes} < CTE(Σ) {expected}"
    );
    // Sanity: the policies really are distinct — no allocation equals another.
    let mut allocs: Vec<f64> = seq.values().copied().collect();
    allocs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    assert!(allocs.windows(2).all(|w| w[0] != w[1]), "{allocs:?}");
}

// ── recipe-path-gpvad PR-2 ─────────────────────────────────────────

const GPVAD_SET: &str = "gpvad_set";

fn gpvad_registry(n: usize) -> flexible_engine::scenario_registry::ScenarioRegistry {
    use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};
    let mut registry = flexible_engine::scenario_registry::ScenarioRegistry::new();
    let scenarios: Vec<GeneratedScenario> = (1..=n)
        .map(|i| {
            let r = 0.02 + 0.01 * i as f64;
            GeneratedScenario {
                scenario_index: i as u32 - 1,
                months: vec![GeneratedMonth {
                    month: 0,
                    risk_free_rate: r,
                    credit_spread: 0.01,
                    yield_curve: vec![(3, r), (12, r + 0.005), (120, r + 0.01)],
                    equity_return: None,
                    asset_class_returns: None,
                    factor_values: [0.0; 3],
                    derived: Vec::new(),
                }],
            }
        })
        .collect();
    registry
        .register_generated_set(GPVAD_SET, scenarios)
        .unwrap();
    registry
}

fn gpvad_naer() -> flexible_engine::naer::NaerConfig {
    flexible_engine::naer::NaerConfig {
        gross_yield: 0.045,
        default_charge: 0.001,
        expense_charge: 0.0015,
        reinvestment_strategy: flexible_engine::naer::ReinvestmentStrategy::Constant,
    }
}

/// A cash-flow-method recipe: fan-out over `GPVAD_SET` with CTE(70) or a
/// single reprojected path; optional NAER, CSV floor, NPR floor.
fn gpvad_recipe(fan_out: bool, naer: bool, csv_floor: bool, npr_floor: bool) -> ReserveRecipe {
    use flexible_engine::reserve_recipe::{
        AggregationSpec, FloorKind, FloorsSpec, ProjectionAnchor, ProjectionPathSpec,
        ProjectionsSpec, ValuationPremiumSpec,
    };
    let mut stack = vec![FloorKind::Zero];
    if csv_floor {
        stack.push(FloorKind::CashSurrenderValue);
    }
    if npr_floor {
        stack.push(FloorKind::NetPremiumReserve {
            config: flexible_engine::npr::NprConfig {
                prescribed_basis: "gpvad_npr".into(),
            },
        });
    }
    ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: if fan_out {
                    "scenario_path"
                } else {
                    "reprojected"
                }
                .into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: fan_out.then(|| GPVAD_SET.to_string()),
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: naer,
            naer_config: naer.then(gpvad_naer),
        },
        floors: FloorsSpec { stack },
        aggregation: if fan_out {
            AggregationSpec::Cte { level: 0.7 }
        } else {
            AggregationSpec::Single
        },
        projection_basis: flexible_engine::product_config::InnerLoopBasis::Current,
        ..Default::default()
    }
}

fn gpvad_valuation<'a>(
    name: &str,
    recipe: Option<ReserveRecipe>,
    mort: &'a MortalityAssumptionSet,
    registry: Option<&'a flexible_engine::scenario_registry::ScenarioRegistry>,
    prescribed: Option<FlexibleAssumptions<'a>>,
) -> InnerLoopValuation<'a> {
    InnerLoopValuation {
        basis_name: name.to_string(),
        assumptions: FlexibleAssumptions::new(mort, 0.04).with_max_months(60),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe,
        prescribed_assumptions: prescribed,
        alt_min_assumptions: None,
        scenario_registry: registry,
    }
}

/// Three distinct policies (account value, age, face) on `pk`.
fn gpvad_policies(pk: &str) -> Vec<PolicyStateEntry> {
    let mut block = test_block("block_0", pk, 3);
    for (i, p) in block.policies.iter_mut().enumerate() {
        p.state.account_value = 5_000.0 + 40_000.0 * i as f64;
        p.state.attained_age_months = (35 + 12 * i as u32) * 12;
        p.overrides.face_amount = 250_000.0 + 150_000.0 * i as f64;
    }
    block.policies
}

/// The block pass on a hand-built firing (alm_month 0, no dispatch).
#[expect(clippy::too_many_arguments)]
fn gpvad_pass(
    orchestrator: &AlmOrchestrator,
    policies: &[PolicyStateEntry],
    inner_configs: &HashMap<String, InnerLoopConfig<'_>>,
    scenarios: &HashMap<String, ScenarioSet>,
    parallel: bool,
    a0: f64,
    earned: f64,
    collector: &DiagnosticCollector,
) -> HashMap<(String, String), f64> {
    let dispatched = HashSet::new();
    let econ = test_econ_scenario();
    orchestrator.stochastic_block_reserves(&StochasticBlockInputs {
        policies,
        inner_loop_configs: inner_configs,
        stochastic_scenarios: scenarios,
        alm_month: 0,
        valuation_date: TEST_START_DATE(),
        dispatched_ids: &dispatched,
        parallel,
        block_id: "block_0",
        collector,
        starting_assets_explicit: a0,
        block_earned_annual: earned,
        economic_scenario: &econ,
    })
}

/// A flat 4% path, long enough for any test horizon here. Only the
/// `Scenario` inflation mode reads it, and no test bundle states one, so
/// its values do not enter a result.
fn test_econ_scenario() -> EconomicScenario {
    EconomicScenario {
        months: (0..=720)
            .map(|month| MonthlyEconomicData {
                month,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: None,
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    }
}

fn gpvad_orchestrator(pk: &str, cfg: Option<GpvadReserveConfig>) -> AlmOrchestrator {
    let mut products = HashMap::new();
    products.insert(
        pk.to_string(),
        Arc::new(BlockProduct::from(test_product(pk))),
    );
    let mut o = AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
    o.set_gpvad_config(cfg);
    o
}

fn gpvad_provenance(o: &AlmOrchestrator, basis: &str) -> AggregateReserveProvenance {
    o.stochastic_reserve_provenance()
        .expect("provenance lock")
        .get(&format!("block_0_m0_{basis}"))
        .cloned()
        .expect("provenance recorded")
}

/// REQ-201/202/205/206/207 on the fan-out source: the basis total is the
/// `gpvad_block` reserve of the hand-folded per-policy vectors, on the
/// NAER earned path and the Treasury × 1.05 discount table; it is neither
/// the per-policy CTE sum (the recipe's `nsl`) nor floored per scenario;
/// sequential and parallel agree bitwise; provenance is recorded.
#[test]
fn gpvad_fan_out_basis_is_the_block_gpvad_cte_of_the_aggregate() {
    use crate::alm::gpvad_block::{BlockGpvadInputs, BlockScenarioPaths, block_gpvad_reserve};
    use flexible_engine::{InnerLoopConfig, InnerLoopFrequency};
    let pk = "UL_GPVAD_FANOUT";
    let mort = test_mortality();
    let registry = gpvad_registry(4);
    let policies = gpvad_policies(pk);
    let recipe = gpvad_recipe(true, true, true, false);
    let mut inner_configs = HashMap::new();
    inner_configs.insert(
        pk.to_string(),
        InnerLoopConfig {
            valuations: vec![gpvad_valuation(
                "sr",
                Some(recipe.clone()),
                &mort,
                Some(&registry),
                None,
            )],
            frequency: InnerLoopFrequency::Monthly,
            stochastic: None,
        },
    );
    let no_sets = HashMap::new();
    let collector = DiagnosticCollector::new();
    let o = gpvad_orchestrator(pk, Some(GpvadReserveConfig::default()));
    let a0 = 12_345.0;
    let seq = gpvad_pass(
        &o,
        &policies,
        &inner_configs,
        &no_sets,
        false,
        a0,
        0.05,
        &collector,
    );
    let par = gpvad_pass(
        &o,
        &policies,
        &inner_configs,
        &no_sets,
        true,
        a0,
        0.05,
        &collector,
    );
    assert_eq!(seq.len(), 3, "{seq:?}");
    for (k, v) in &seq {
        assert_eq!(v.to_bits(), par[k].to_bits(), "seq vs par at {k:?}");
    }
    let total: f64 = seq.values().sum();

    // Hand fold from the same projection code with emission on.
    let product = test_product(pk);
    let engine = FlexibleProductEngine::new();
    let valuation = &inner_configs[pk].valuations[0];
    let mode = product.premium_mode.max(1);
    let (ppp, interval) = (3_000.0 / mode as f64, 12 / mode);
    let mut vectors: Vec<Vec<Option<Vec<f64>>>> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut old_statistic = 0.0;
    for e in &policies {
        let emitting = scenario_valuation_for(
            valuation.assumptions.clone().with_net_cash_flows(),
            valuation,
        );
        let r = engine
            .project_inner_loop_with_face_amount_recipe_aware(
                &e.state,
                &product,
                &emitting,
                ppp,
                interval,
                e.overrides.face_amount,
                None,
            )
            .unwrap();
        let bd = r.breakdown.unwrap();
        old_statistic += bd.nsl; // Σ per-policy CTE of floored NSLs
        let per = bd.scenario_breakdowns.unwrap();
        names = per
            .iter()
            .map(|b| b.scenario_name.clone().unwrap())
            .collect();
        vectors.push(per.into_iter().map(|b| b.net_cash_flows).collect());
    }
    let refs: Vec<_> = names.iter().map(|n| registry.get(n).unwrap()).collect();
    let horizon = vectors
        .iter()
        .flatten()
        .flatten()
        .map(Vec::len)
        .max()
        .unwrap();
    let paths = BlockScenarioPaths::vm20(&refs, horizon, Some(&gpvad_naer()), 0.05);
    let inforce: Vec<f64> = policies.iter().map(|p| p.state.inforce).collect();
    let avs: Vec<f64> = policies.iter().map(|p| p.state.account_value).collect();
    let expected = block_gpvad_reserve(&BlockGpvadInputs {
        vectors: &vectors,
        inforce: &inforce,
        account_values: &avs,
        paths: &paths,
        starting_assets: StartingAssets::explicit(a0),
        cte_level: 0.7,
        allocation_basis: actuarial_math::gpvad::AllocationBasis::TailContribution,
        timing: CashFlowTiming::BeginningOfMonth,
    })
    .unwrap();
    assert!(
        (total - expected.reserve).abs() <= 1e-9 * expected.reserve.abs().max(1.0),
        "block total {total} vs gpvad {}",
        expected.reserve
    );
    for (p, alloc) in policies.iter().zip(&expected.allocated) {
        let got = seq[&(p.policy_id.clone(), "sr".to_string())];
        assert!(
            (got - alloc).abs() <= 1e-9 * alloc.abs().max(1.0),
            "{got} vs {alloc}"
        );
    }
    // Not the old statistic (per-policy CTE of per-scenario floored NSLs).
    assert!((total - old_statistic).abs() > 1e-6 * old_statistic.abs().max(1.0));
    // Provenance.
    let prov = gpvad_provenance(&o, "sr");
    assert_eq!(prov.discount_path_source, "vm20_treasury_x1.05");
    assert_eq!(
        prov.earned_rate_source.as_deref(),
        Some("recipe_naer_config")
    );
    assert_eq!(prov.starting_asset_basis, "explicit");
    assert_eq!(prov.starting_assets, a0);
    assert_eq!(prov.num_scenarios, 4);
    assert_eq!(prov.cte_level, 0.7);
    assert_eq!(prov.allocation_basis, expected.allocation_used.as_str());
    assert!(
        collector.snapshot().is_empty(),
        "{:?}",
        collector.snapshot()
    );

    // Opt-out ⇒ the pass reserves nothing for this product (the walk does).
    let off = gpvad_orchestrator(pk, None);
    assert!(
        gpvad_pass(
            &off,
            &policies,
            &inner_configs,
            &no_sets,
            false,
            a0,
            0.05,
            &collector
        )
        .is_empty()
    );
}

/// REQ-201 on the outer-firing source with the D-3 earned fallback, and
/// REQ-209: an ineligible (formulaic) basis under the same firing keeps
/// PR-4's rule bit for bit.
#[test]
fn gpvad_outer_firing_basis_uses_the_hoisted_set_and_leaves_formulaic_bases_alone() {
    use crate::alm::gpvad_block::{BlockGpvadInputs, BlockScenarioPaths, block_gpvad_reserve};
    use actuarial_math::scenario::ScenarioConfig;
    use flexible_engine::reserve_recipe::{
        ExpenseAllowanceSpec, ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec,
        ValuationPremiumSpec,
    };
    use flexible_engine::{InnerLoopConfig, InnerLoopFrequency, StochasticInnerConfig};
    let pk = "UL_GPVAD_OUTER";
    let mort = test_mortality();
    // Large faces against the fixture's premium so the cash-flow basis
    // carries a real liability (a premium-heavy block floors at zero on
    // both statistics and proves nothing).
    let mut policies = gpvad_policies(pk);
    for (i, p) in policies.iter_mut().enumerate() {
        p.overrides.face_amount = 2_000_000.0 + 500_000.0 * i as f64;
    }
    let mut template = ScenarioConfig::goes_style_prescribed();
    template.projection_months = 60;
    let stochastic = StochasticInnerConfig {
        num_scenarios: 6,
        seed: 99,
        cte_level: 0.7,
        scenario_template: template,
    };
    let crvm = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![
                ProjectionPathSpec {
                    name: "at_issue".into(),
                    anchor: ProjectionAnchor::AtIssue,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Some(flexible_engine::reserve_recipe::PathFundingSpec::HybridSeed),
                },
                ProjectionPathSpec {
                    name: "reprojected".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Default::default(),
                },
            ],
        },
        valuation_premium: ValuationPremiumSpec::TwoTierAlphaBeta {
            solve_against: "at_issue".into(),
        },
        expense_allowance: ExpenseAllowanceSpec::UlCrvm1980,
        ..Default::default()
    };
    let build = || {
        let mut m = HashMap::new();
        m.insert(
            pk.to_string(),
            InnerLoopConfig {
                valuations: vec![
                    gpvad_valuation(
                        "cfm",
                        Some(gpvad_recipe(false, false, false, false)),
                        &mort,
                        None,
                        None,
                    ),
                    gpvad_valuation("crvm", Some(crvm.clone()), &mort, None, None),
                ],
                frequency: InnerLoopFrequency::Monthly,
                stochastic: Some(stochastic.clone()),
            },
        );
        m
    };
    let inner_configs = build();
    let factors = [0.02, 0.01, 0.005];
    let sets = build_stochastic_scenario_sets(
        &policies,
        &inner_configs,
        Some(factors),
        0,
        &HashSet::new(),
    );
    assert_eq!(sets[pk].len(), 6);
    let collector = DiagnosticCollector::new();
    let on = gpvad_orchestrator(
        pk,
        Some(GpvadReserveConfig {
            outer_firing: true,
            ..Default::default()
        }),
    );
    let off = gpvad_orchestrator(pk, None);
    let with = gpvad_pass(
        &on,
        &policies,
        &inner_configs,
        &sets,
        false,
        0.0,
        0.05,
        &collector,
    );
    let without = gpvad_pass(
        &off,
        &policies,
        &inner_configs,
        &sets,
        false,
        0.0,
        0.05,
        &collector,
    );
    for p in &policies {
        let k = (p.policy_id.clone(), "crvm".to_string());
        assert_eq!(
            with[&k].to_bits(),
            without[&k].to_bits(),
            "formulaic basis untouched"
        );
        let k = (p.policy_id.clone(), "cfm".to_string());
        assert_ne!(
            with[&k].to_bits(),
            without[&k].to_bits(),
            "cash-flow basis moved to GPVAD"
        );
    }
    // Hand fold of the cfm basis from the same per-scenario projections.
    let product = test_product(pk);
    let valuation = &inner_configs[pk].valuations[0];
    let mode = product.premium_mode.max(1);
    let (ppp, interval) = (3_000.0 / mode as f64, 12 / mode);
    let vectors: Vec<Vec<Option<Vec<f64>>>> = policies
        .iter()
        .map(|e| {
            on.project_policy_under_scenarios(
                e, &product, valuation, ppp, interval, &sets[pk], true,
            )
            .into_iter()
            .map(|r| r.and_then(|r| r.net_cash_flows))
            .collect()
        })
        .collect();
    let refs: Vec<_> = sets[pk].iter().collect();
    let horizon = vectors
        .iter()
        .flatten()
        .flatten()
        .map(Vec::len)
        .max()
        .unwrap();
    let paths = BlockScenarioPaths::vm20(&refs, horizon, None, 0.05);
    let inforce: Vec<f64> = policies.iter().map(|p| p.state.inforce).collect();
    let avs: Vec<f64> = policies.iter().map(|p| p.state.account_value).collect();
    let expected = block_gpvad_reserve(&BlockGpvadInputs {
        vectors: &vectors,
        inforce: &inforce,
        account_values: &avs,
        paths: &paths,
        starting_assets: StartingAssets::explicit(0.0),
        cte_level: 0.7,
        allocation_basis: actuarial_math::gpvad::AllocationBasis::TailContribution,
        timing: CashFlowTiming::BeginningOfMonth,
    })
    .unwrap();
    let total: f64 = policies
        .iter()
        .map(|p| with[&(p.policy_id.clone(), "cfm".to_string())])
        .sum();
    assert!((total - expected.reserve).abs() <= 1e-9 * expected.reserve.abs().max(1.0));
    let prov = gpvad_provenance(&on, "cfm");
    assert_eq!(
        prov.earned_rate_source.as_deref(),
        Some("block_asset_model")
    );
    assert_eq!(prov.discount_path_source, "vm20_treasury_x1.05");
    assert_eq!(prov.num_scenarios, 6);
    assert!(
        !on.stochastic_reserve_provenance()
            .expect("provenance lock")
            .contains_key("block_0_m0_crvm")
    );
}

/// Design §5.3–5.4: a one-policy block reserves its own scenario
/// reserve's CTE (tail contribution gives it everything), and the sum of
/// singleton blocks is at least the block reserve (subadditivity).
#[test]
fn gpvad_single_policy_reduction_and_subadditivity() {
    use flexible_engine::{InnerLoopConfig, InnerLoopFrequency};
    let pk = "UL_GPVAD_SUB";
    let mort = test_mortality();
    let registry = gpvad_registry(5);
    let policies = gpvad_policies(pk);
    let mut inner_configs = HashMap::new();
    inner_configs.insert(
        pk.to_string(),
        InnerLoopConfig {
            valuations: vec![gpvad_valuation(
                "sr",
                Some(gpvad_recipe(true, true, false, false)),
                &mort,
                Some(&registry),
                None,
            )],
            frequency: InnerLoopFrequency::Monthly,
            stochastic: None,
        },
    );
    let no_sets = HashMap::new();
    let collector = DiagnosticCollector::new();
    let o = gpvad_orchestrator(pk, Some(GpvadReserveConfig::default()));
    let block = gpvad_pass(
        &o,
        &policies,
        &inner_configs,
        &no_sets,
        false,
        0.0,
        0.05,
        &collector,
    );
    let block_total: f64 = block.values().sum();
    let mut singles = 0.0;
    for p in &policies {
        let one = gpvad_pass(
            &o,
            std::slice::from_ref(p),
            &inner_configs,
            &no_sets,
            false,
            0.0,
            0.05,
            &collector,
        );
        let v = one[&(p.policy_id.clone(), "sr".to_string())];
        let prov = gpvad_provenance(&o, "sr");
        // One policy: the allocation is the whole reserve.
        assert_eq!(prov.num_scenarios, 5);
        singles += v;
    }
    assert!(
        singles >= block_total - 1e-9 * block_total.abs().max(1.0),
        "Σ singles {singles} < block {block_total}"
    );
}

/// REQ-301: a `max_of` recipe reports the block max of the summed
/// components — Σ DR against the block SR — not the sum of per-policy
/// maxes; the sub-bases carry the block components; the allocation sums
/// to the reported reserve.
#[test]
fn gpvad_max_of_recipe_reports_the_block_max() {
    use flexible_engine::reserve_recipe::ReportedReserveRule;
    use flexible_engine::{InnerLoopConfig, InnerLoopFrequency};
    let pk = "UL_GPVAD_MAXOF";
    let mort = test_mortality();
    let registry = gpvad_registry(4);
    let mut policies = gpvad_policies(pk);
    // One policy premium-heavy, one paid-up with a large face (a real
    // liability), so the components disagree by policy.
    policies[0].overrides.face_amount = 100_000.0;
    policies[2].overrides.face_amount = 3_000_000.0;
    policies[2].overrides.annual_premium = 0.0;
    let mut recipe = gpvad_recipe(true, true, false, false);
    recipe.reported_reserve_rule = ReportedReserveRule::MaxOf {
        components: vec![ReserveComponent::Dr, ReserveComponent::Sr],
    };
    let mut inner_configs = HashMap::new();
    inner_configs.insert(
        pk.to_string(),
        InnerLoopConfig {
            valuations: vec![gpvad_valuation(
                "rep",
                Some(recipe.clone()),
                &mort,
                Some(&registry),
                None,
            )],
            frequency: InnerLoopFrequency::Monthly,
            stochastic: None,
        },
    );
    let no_sets = HashMap::new();
    let collector = DiagnosticCollector::new();
    let o = gpvad_orchestrator(pk, Some(GpvadReserveConfig::default()));
    let out = gpvad_pass(
        &o,
        &policies,
        &inner_configs,
        &no_sets,
        false,
        0.0,
        0.05,
        &collector,
    );
    let key = |p: &PolicyStateEntry, b: &str| (p.policy_id.clone(), b.to_string());
    let sum_dr: f64 = policies.iter().map(|p| out[&key(p, "rep_dr")]).sum();
    let block_sr: f64 = policies.iter().map(|p| out[&key(p, "rep_sr")]).sum();
    let reported: f64 = policies.iter().map(|p| out[&key(p, "rep")]).sum();
    assert!(
        policies
            .iter()
            .all(|p| !out.contains_key(&key(p, "rep_npr"))),
        "npr not listed"
    );
    let expected = sum_dr.max(block_sr);
    assert!(
        (reported - expected).abs() <= 1e-9 * expected.abs().max(1.0),
        "{reported} vs max({sum_dr}, {block_sr})"
    );
    // Not the sum of per-policy maxes: each policy's own dispatcher max
    // is at least its component, so Σ maxes ≥ the block max — and on a
    // block where the components disagree by policy, strictly.
    let product = test_product(pk);
    let engine = FlexibleProductEngine::new();
    let valuation = &inner_configs[pk].valuations[0];
    let mode = product.premium_mode.max(1);
    let (ppp, interval) = (3_000.0 / mode as f64, 12 / mode);
    let _ = ppp;
    let sum_of_policy_maxes: f64 = policies
        .iter()
        .map(|e| {
            engine
                .project_inner_loop_with_face_amount_recipe_aware(
                    &e.state,
                    &product,
                    valuation,
                    e.overrides.annual_premium / mode as f64,
                    interval,
                    e.overrides.face_amount,
                    None,
                )
                .unwrap()
                .reserve
        })
        .sum();
    assert!(reported > 0.0, "the paid-up policy must carry a liability");
    assert!(reported <= sum_of_policy_maxes + 1e-9 * sum_of_policy_maxes.abs().max(1.0));
    println!(
        "block max_of: Σ DR {sum_dr:.2}, block SR {block_sr:.2}, reported {reported:.2}, Σ per-policy maxes {sum_of_policy_maxes:.2}"
    );
    let prov = gpvad_provenance(&o, "rep");
    assert_eq!(prov.num_scenarios, 4);
}

/// REQ-305 (D-7): a recipe whose Stochastic Exclusion Test always
/// short-circuits the SR has no per-scenario detail; the block pass
/// reserves nothing for it and the per-policy walk keeps its value.
#[test]
fn gpvad_set_short_circuit_keeps_the_per_policy_walk() {
    use flexible_engine::reserve_recipe::{ExclusionMethod, StochasticExclusionSpec};
    use flexible_engine::{InnerLoopConfig, InnerLoopFrequency};
    let pk = "UL_GPVAD_SET";
    let mort = test_mortality();
    let registry = gpvad_registry(4);
    let policies = gpvad_policies(pk);
    let mut recipe = gpvad_recipe(true, true, false, false);
    recipe.stochastic_exclusion = StochasticExclusionSpec::Always {
        method: ExclusionMethod::Demonstration,
        attestation_ref: "test".into(),
    };
    let mut inner_configs = HashMap::new();
    inner_configs.insert(
        pk.to_string(),
        InnerLoopConfig {
            valuations: vec![gpvad_valuation(
                "sr",
                Some(recipe),
                &mort,
                Some(&registry),
                None,
            )],
            frequency: InnerLoopFrequency::Monthly,
            stochastic: None,
        },
    );
    let no_sets = HashMap::new();
    let collector = DiagnosticCollector::new();
    let o = gpvad_orchestrator(pk, Some(GpvadReserveConfig::default()));
    let out = gpvad_pass(
        &o,
        &policies,
        &inner_configs,
        &no_sets,
        false,
        0.0,
        0.05,
        &collector,
    );
    assert!(
        out.is_empty(),
        "SET-skipped policies are not block-reserved: {out:?}"
    );
    assert!(
        o.stochastic_reserve_provenance()
            .expect("provenance lock")
            .is_empty()
    );
    assert!(collector.snapshot().is_empty());
}

/// D-10: the fan-out source is on by default, the outer-firing source
/// opt-in, and `enabled = false` turns both off.
#[test]
fn gpvad_default_config_covers_the_fan_out_source_only() {
    let pk = "UL_GPVAD_DEFAULT";
    let mort = test_mortality();
    let registry = gpvad_registry(2);
    let fan_out = gpvad_valuation(
        "sr",
        Some(gpvad_recipe(true, true, false, false)),
        &mort,
        Some(&registry),
        None,
    );
    let single = gpvad_valuation(
        "cfm",
        Some(gpvad_recipe(false, false, false, false)),
        &mort,
        None,
        None,
    );
    let pv = gpvad_valuation("pv", None, &mort, None, None);
    let default = gpvad_orchestrator(pk, Some(GpvadReserveConfig::default()));
    assert!(matches!(
        default.gpvad_source(&fan_out, false),
        Some(GpvadSource::FanOut(_))
    ));
    assert!(default.gpvad_source(&single, true).is_none());
    assert!(default.gpvad_source(&pv, true).is_none());
    let outer = gpvad_orchestrator(
        pk,
        Some(GpvadReserveConfig {
            outer_firing: true,
            ..Default::default()
        }),
    );
    assert!(matches!(
        outer.gpvad_source(&single, true),
        Some(GpvadSource::OuterFiring)
    ));
    assert!(matches!(
        outer.gpvad_source(&pv, true),
        Some(GpvadSource::OuterFiring)
    ));
    assert!(outer.gpvad_source(&single, false).is_none());
    let off = gpvad_orchestrator(
        pk,
        Some(GpvadReserveConfig {
            enabled: false,
            outer_firing: true,
            ..Default::default()
        }),
    );
    assert!(off.gpvad_source(&fan_out, true).is_none());
    assert!(off.gpvad_source(&single, true).is_none());
    // A max_of recipe is eligible on the fan-out source but not the outer.
    let mut maxof = gpvad_recipe(false, true, false, false);
    maxof.reported_reserve_rule = flexible_engine::reserve_recipe::ReportedReserveRule::MaxOf {
        components: vec![ReserveComponent::Dr, ReserveComponent::Sr],
    };
    let maxof_v = gpvad_valuation("rep", Some(maxof), &mort, None, None);
    assert!(outer.gpvad_source(&maxof_v, true).is_none());
}

/// REQ-304 (T-3.5): the pre-fix → block-GPVAD delta decomposed on a
/// three-policy fan-out block, printed for the write-up.
#[test]
fn gpvad_decomposition_on_the_fan_out_fixture() {
    use crate::alm::gpvad_block::{BlockGpvadInputs, BlockScenarioPaths, block_gpvad_reserve};
    use flexible_engine::{InnerLoopConfig, InnerLoopFrequency};
    let pk = "UL_GPVAD_DECOMP";
    let mort = test_mortality();
    let registry = gpvad_registry(8);
    let mut policies = gpvad_policies(pk);
    for (i, p) in policies.iter_mut().enumerate() {
        p.overrides.face_amount = 1_500_000.0 + 500_000.0 * i as f64;
        // Paid up: the block carries a real liability rather than
        // flooring at the cash surrender value.
        p.overrides.annual_premium = 0.0;
    }
    let recipe = gpvad_recipe(true, true, true, false);
    let mut inner_configs = HashMap::new();
    inner_configs.insert(
        pk.to_string(),
        InnerLoopConfig {
            valuations: vec![gpvad_valuation(
                "sr",
                Some(recipe),
                &mort,
                Some(&registry),
                None,
            )],
            frequency: InnerLoopFrequency::Monthly,
            stochastic: None,
        },
    );
    let product = test_product(pk);
    let engine = FlexibleProductEngine::new();
    let valuation = &inner_configs[pk].valuations[0];
    let mode = product.premium_mode.max(1);
    let (ppp, interval) = (0.0, 12 / mode);
    let mut s0 = 0.0;
    let mut s1 = 0.0;
    let mut per_scenario_pv: Vec<Vec<f64>> = Vec::new();
    let mut vectors: Vec<Vec<Option<Vec<f64>>>> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for e in &policies {
        let emitting = scenario_valuation_for(
            valuation.assumptions.clone().with_net_cash_flows(),
            valuation,
        );
        let bd = engine
            .project_inner_loop_with_face_amount_recipe_aware(
                &e.state,
                &product,
                &emitting,
                ppp,
                interval,
                e.overrides.face_amount,
                None,
            )
            .unwrap()
            .breakdown
            .unwrap();
        s0 += bd.nsl;
        let per = bd.scenario_breakdowns.unwrap();
        let pvs: Vec<f64> = per.iter().map(|b| b.prospective_reserve).collect();
        s1 += aggregate_cte(&pvs, 0.7).cte;
        per_scenario_pv.push(pvs);
        names = per
            .iter()
            .map(|b| b.scenario_name.clone().unwrap())
            .collect();
        vectors.push(per.into_iter().map(|b| b.net_cash_flows).collect());
    }
    let n = names.len();
    let sums: Vec<f64> = (0..n)
        .map(|s| per_scenario_pv.iter().map(|v| v[s]).sum())
        .collect();
    let s2 = aggregate_cte(&sums, 0.7).cte;
    let refs: Vec<_> = names.iter().map(|k| registry.get(k).unwrap()).collect();
    let horizon = vectors
        .iter()
        .flatten()
        .flatten()
        .map(Vec::len)
        .max()
        .unwrap();
    let inforce: Vec<f64> = policies.iter().map(|p| p.state.inforce).collect();
    let avs: Vec<f64> = policies.iter().map(|p| p.state.account_value).collect();
    let run = |paths: &BlockScenarioPaths, a0: f64| {
        block_gpvad_reserve(&BlockGpvadInputs {
            vectors: &vectors,
            inforce: &inforce,
            account_values: &avs,
            paths,
            starting_assets: StartingAssets::explicit(a0),
            cte_level: 0.7,
            allocation_basis: actuarial_math::gpvad::AllocationBasis::TailContribution,
            timing: CashFlowTiming::BeginningOfMonth,
        })
        .unwrap()
        .reserve
    };
    let vm20 = BlockScenarioPaths::vm20(&refs, horizon, Some(&gpvad_naer()), 0.05);
    let naer_annual = 0.045 - 0.001 - 0.0015;
    let mut flat = vm20.clone();
    for d in &mut flat.discount_annual {
        for r in d.iter_mut() {
            *r = naer_annual;
        }
    }
    let s3 = run(&flat, 0.0);
    let s4 = run(&vm20, 0.0);
    let a0: f64 = avs.iter().sum::<f64>() * 1.05;
    let s5 = run(&vm20, a0);
    println!();
    println!(
        "recipe-path GPVAD decomposition — {} policies × {n} scenarios, CTE(70)",
        policies.len()
    );
    let mut prev = s0;
    for (label, v) in [
        ("S0 pre-fix: Σ_p CTE_p(floored per-scenario NSL)", s0),
        ("S1 floors off: Σ_p CTE_p(per-scenario PV at NAER)", s1),
        ("S2 aggregation order: CTE_s(Σ_p PV at NAER)", s2),
        ("S3 statistic: GPVAD at NAER earned = discount, A0 = 0", s3),
        ("S4 discount path: VM-20 Treasury × 1.05", s4),
        ("S5 starting assets: A0 = 1.05 × Σ AV", s5),
    ] {
        println!("  {label:<56} {v:>14.2} {:>+14.2}", v - prev);
        prev = v;
    }
    assert!([s0, s1, s2, s3, s4, s5].iter().all(|v| v.is_finite()));
    assert!(
        s2 <= s1 + 1e-9 * s1.abs().max(1.0),
        "aggregation order is subadditive"
    );
}

/// REQ-203: starting assets seeded from the policies' NPR floor values
/// and from a sibling deterministic-reserve basis, each recorded.
#[test]
fn gpvad_seeds_starting_assets_from_npr_floor_and_dr_basis() {
    use flexible_engine::{InnerLoopConfig, InnerLoopFrequency};
    let pk = "UL_GPVAD_SEED";
    let mort = test_mortality();
    let prescribed_mort = test_mortality();
    let registry = gpvad_registry(4);
    let policies = gpvad_policies(pk);
    let prescribed = || Some(FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(60));
    let mut inner_configs = HashMap::new();
    inner_configs.insert(
        pk.to_string(),
        InnerLoopConfig {
            valuations: vec![
                gpvad_valuation(
                    "sr",
                    Some(gpvad_recipe(true, true, false, true)),
                    &mort,
                    Some(&registry),
                    prescribed(),
                ),
                gpvad_valuation(
                    "dr",
                    Some(gpvad_recipe(false, true, false, false)),
                    &mort,
                    None,
                    None,
                ),
            ],
            frequency: InnerLoopFrequency::Monthly,
            stochastic: None,
        },
    );
    let no_sets = HashMap::new();
    let collector = DiagnosticCollector::new();
    let product = test_product(pk);
    let engine = FlexibleProductEngine::new();
    let mode = product.premium_mode.max(1);
    let (ppp, interval) = (3_000.0 / mode as f64, 12 / mode);

    // NPR: Σ of the floor's value per policy.
    let npr_cfg = GpvadReserveConfig {
        starting_asset_basis: StartingAssetBasis::Npr,
        ..Default::default()
    };
    let o = gpvad_orchestrator(pk, Some(npr_cfg));
    let out = gpvad_pass(
        &o,
        &policies,
        &inner_configs,
        &no_sets,
        false,
        999.0,
        0.05,
        &collector,
    );
    assert_eq!(out.len(), 3, "{:?}", collector.snapshot());
    let sr = &inner_configs[pk].valuations[0];
    let expected_npr: f64 = policies
        .iter()
        .map(|e| {
            let bd = engine
                .project_inner_loop_with_face_amount_recipe_aware(
                    &e.state,
                    &product,
                    sr,
                    ppp,
                    interval,
                    e.overrides.face_amount,
                    None,
                )
                .unwrap()
                .breakdown
                .unwrap();
            // Stack: [Zero, NetPremiumReserve] ⇒ index 1.
            bd.floor_values[1] * e.state.inforce
        })
        .sum();
    let prov = gpvad_provenance(&o, "sr");
    assert_eq!(prov.starting_asset_basis, "npr");
    assert!((prov.starting_assets - expected_npr).abs() <= 1e-9 * expected_npr.abs().max(1.0));
    assert_ne!(prov.starting_assets, 999.0);

    // DR: Σ of the sibling basis's reserve per policy.
    let dr_cfg = GpvadReserveConfig {
        starting_asset_basis: StartingAssetBasis::DeterministicReserve,
        deterministic_reserve_basis: Some("dr".into()),
        ..Default::default()
    };
    let o = gpvad_orchestrator(pk, Some(dr_cfg));
    let out = gpvad_pass(
        &o,
        &policies,
        &inner_configs,
        &no_sets,
        false,
        999.0,
        0.05,
        &collector,
    );
    assert_eq!(out.len(), 3);
    let dr = &inner_configs[pk].valuations[1];
    let expected_dr: f64 = policies
        .iter()
        .map(|e| {
            engine
                .project_inner_loop_with_face_amount_recipe_aware(
                    &e.state,
                    &product,
                    dr,
                    ppp,
                    interval,
                    e.overrides.face_amount,
                    None,
                )
                .unwrap()
                .reserve
                * e.state.inforce
        })
        .sum();
    let prov = gpvad_provenance(&o, "sr");
    assert_eq!(prov.starting_asset_basis, "deterministic_reserve");
    assert!((prov.starting_assets - expected_dr).abs() <= 1e-9 * expected_dr.abs().max(1.0));
    // The dr basis itself is not GPVAD-eligible here (no fan-out, no firing).
    assert!(
        !o.stochastic_reserve_provenance()
            .expect("provenance lock")
            .contains_key("block_0_m0_dr")
    );
}

#[test]
fn audit_run_surfaces_recipe_reserve_and_preserves_pv_basis() {
    // Gap 1: under audit the inner loop runs with a placeholder-reserve_fn
    // clone. A recipe-dispatch basis (breakdown == Some) must keep its
    // recipe-computed reserve (NOT the recompute via the sentinel reserve_fn);
    // a PV/closure basis (breakdown == None) must keep using its real reserve_fn.
    use flexible_engine::reserve_recipe::{
        ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec, ReserveRecipe, ValuationPremiumSpec,
    };

    let mortality = test_mortality();
    let product_key = "AUDIT_REC";
    let product = Arc::new(BlockProduct::from(test_product(product_key)));
    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product);
    let mut orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
    orchestrator.set_audit_policies(HashSet::from(["P0".to_string()]));

    let mut blocks = vec![test_block("block_0", product_key, 1)];
    assert_eq!(blocks[0].policies[0].policy_id, "P0"); // matches the audit set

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
    let mk_val = |basis: &str, recipe: Option<ReserveRecipe>, sentinel: bool| InnerLoopValuation {
        basis_name: basis.to_string(),
        assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(120),
        reserve_fn: if sentinel {
            Arc::new(|_| -99999.0) // must NOT surface under audit for the recipe basis
        } else {
            Arc::new(|acc| acc.pv_benefits - acc.pv_premiums)
        },
        premium_per_payment: Some(0.0),
        floor_at_zero: false,
        recipe,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let inner_config = InnerLoopConfig {
        valuations: vec![mk_val("rec", Some(recipe), true), mk_val("pv", None, false)],
        frequency: InnerLoopFrequency::Annual,
        stochastic: None,
    };
    let mut inner_loop_configs = HashMap::new();
    inner_loop_configs.insert(product_key.to_string(), inner_config);

    let econ = EconomicScenario {
        months: (0..14)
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
        projection_months: 13,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.to_string(), assumptions);

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_loop_configs),
        None,
    );

    let br = &result.block_results["block_0"];
    let rec = *br
        .iter()
        .filter_map(|m| m.total_reserves.get("rec"))
        .find(|&&v| v != 0.0)
        .expect("recipe basis must surface a non-zero reserve under audit");
    let pv = *br
        .iter()
        .filter_map(|m| m.total_reserves.get("pv"))
        .find(|&&v| v != 0.0)
        .expect("pv basis must surface a non-zero reserve under audit");
    // Recipe basis: the recipe-computed net liability (here negative), NOT the
    // -99999 sentinel that the audit recompute would have produced before Gap 1.
    assert!(rec.is_finite() && (rec + 99999.0).abs() > 1.0);
    assert!(
        rec.abs() > 1.0,
        "recipe basis should carry a real reserve: {rec}"
    );
    // PV basis: preserved (real reserve_fn = pv_benefits − pv_premiums, paid-up
    // ⇒ positive) — the regression the breakdown guard fixed (a
    // `recipe.is_some()` guard would have zeroed this PV basis under audit).
    assert!(
        pv > 0.0,
        "pv basis under audit must keep its reserve_fn value: {pv}"
    );
}

#[test]
fn scenario_runner_vul_credits_track_each_scenarios_returns() {
    // VA-7/VA-8: the scenario runner rebuilds each VUL policy's returns from
    // the per-scenario asset-class returns. A 100%-Equity policy credits at
    // each scenario's monthly Equity return (1%/mo vs 0.5%/mo), overriding the
    // deterministic placeholder.
    use crate::alm::scenario_runner::{ScenarioRunConfig, ScenarioRunner};
    use actuarial_math::scenario::generator::{GeneratedMonth, GeneratedScenario};
    use flexible_engine::{AssetClass, VulReturnAssumption};

    let mortality = test_mortality();
    let product_key = "VUL_SCEN";
    let product = Arc::new(BlockProduct::from(test_product(product_key)));
    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product);
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let alloc = HashMap::from([(AssetClass::Equity, 1.0)]);
    let mut state = PolicyState::with_details(100_000.0, 250_000.0, 35);
    state.cumulative_premiums = 0.0;
    state.tax_basis = 0.0;
    let entry = PolicyStateEntry {
        policy_id: "P0".to_string(),
        state,
        product_key: product_key.to_string(),
        product_id: product_key.to_string(),
        overrides: PolicyOverrides {
            face_amount: 250_000.0,
            annual_premium: 0.0,
            premium_mode: None,
            minimum_monthly_premium: None,
        },
        issue_date: TEST_START_DATE(),
        // Deterministic placeholder — the scenario runner overrides it.
        vul_returns: Some(VulReturnAssumption::Deterministic {
            allocations: alloc,
            returns: HashMap::from([(AssetClass::Equity, 0.04)]),
        }),
        contract: ContractState::None,
    };
    let initial_av = entry.state.account_value;
    let blocks = vec![BlockState {
        block_id: "block_0".to_string(),
        asset_portfolio: AssetPortfolio::new(initial_av * 1.05),
        policies: vec![entry],
        credited_rates: std::collections::BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: std::collections::BTreeMap::new(),
        dividend_scales: Default::default(),
        month_results: Vec::new(),
    }];

    // Two scenarios with different MONTHLY Equity returns.
    let mk = |idx: u32, eq: f64| GeneratedScenario {
        scenario_index: idx,
        months: (0..3)
            .map(|m| GeneratedMonth {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: vec![(3, 0.04)],
                equity_return: None,
                asset_class_returns: Some(vec![(AssetClass::Equity, eq)]),
                factor_values: [0.0; 3],
                derived: Vec::new(),
            })
            .collect(),
    };
    let scenarios = vec![mk(0, 0.01), mk(1, 0.005)];

    let config = ScenarioRunConfig {
        projection_months: 2,
        seed_credited_rate: 0.04,
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.to_string(), assumptions);

    let result = ScenarioRunner::run(
        &scenarios,
        &config,
        &blocks,
        &orchestrator,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
    );

    let av_growth = |idx: usize| {
        let br = &result.scenario_results[idx].1.block_results["block_0"];
        br[1].total_account_value / br[0].total_account_value - 1.0
    };
    let g0 = av_growth(0); // Equity 1%/mo
    let g1 = av_growth(1); // Equity 0.5%/mo
    assert!(
        g0 > g1,
        "higher-return scenario must credit more: {g0} vs {g1}"
    );
    assert!((g0 - 0.01).abs() < 1e-3, "scenario 0 ≈ 1%/mo: {g0}");
    assert!((g1 - 0.005).abs() < 1e-3, "scenario 1 ≈ 0.5%/mo: {g1}");
}

#[test]
fn run_with_new_money_creates_cohorts_at_strategy_rate() {
    use flexible_engine::fund_bucket::{
        BucketVariant, BucketedAccountValue, ChargeDeductionStrategy, FixedHoldingBucket,
    };

    let mortality = test_mortality();
    let product_key = "UL_NM";
    let product = Arc::new(BlockProduct::from(test_product(product_key)));
    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product);

    let mut orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let mut blocks = vec![test_block("block_0", product_key, 2)];
    // Enroll: bucket each policy with a fixed (portfolio) holding — this is what
    // projection.rs does at setup when a product has new-money config.
    for entry in &mut blocks[0].policies {
        let mut bav = BucketedAccountValue::new(ChargeDeductionStrategy::ProRata);
        bav.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
            value: entry.state.account_value,
            credited_rate_annual: 0.0,
        }));
        entry.state.buckets = Some(bav);
    }

    // New-money strategy: risk-free (4%) + 2% spread = 6%, 12-month guarantee.
    let mut nm: HashMap<String, NewMoneyStrategy> = HashMap::new();
    nm.insert(
        "block_0".to_string(),
        NewMoneyStrategy {
            strategy: Box::new(IndexLinked { index_spread: 0.02 }),
            guarantee_months: 12,
        },
    );
    orchestrator.set_new_money_configs(nm);

    let econ = EconomicScenario {
        months: (0..14)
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
        projection_months: 13,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.to_string(), assumptions);

    orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
    );

    // Each enrolled policy accreted new-money cohorts from its deposits, all
    // locked at the 6% new-money strategy rate (not the portfolio rate).
    for entry in &blocks[0].policies {
        let buckets = entry.state.buckets.as_ref().unwrap().buckets();
        let cohorts: Vec<_> = buckets
            .iter()
            .filter_map(|b| match b {
                BucketVariant::NewMoneyRate(c) => Some(c),
                _ => None,
            })
            .collect();
        assert!(
            !cohorts.is_empty(),
            "enrolled policy should accrete new-money cohorts from deposits"
        );
        for c in cohorts {
            assert!(
                (c.credited_rate_annual - 0.06).abs() < 1e-9,
                "cohort locked at the 6% new-money strategy rate, got {}",
                c.credited_rate_annual
            );
            assert_eq!(c.guarantee_months, 12);
        }
    }
}

#[test]
fn run_with_no_reserves() {
    let mortality = test_mortality();
    let product_key = "UL_TEST";
    let product = Arc::new(BlockProduct::from(test_product(product_key)));

    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product);

    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let mut blocks = vec![test_block("block_0", product_key, 5)];

    let econ = EconomicScenario {
        months: (0..24)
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
        projection_months: 24,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));

    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.to_string(), assumptions);

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
    );

    assert_eq!(result.block_results.len(), 1);
    let block_results = &result.block_results["block_0"];
    // 24 marched months + the t=0 inception opening (alm-time-zero / H1).
    assert_eq!(block_results.len(), 25);

    // No reserves configured — all should be empty
    for r in block_results {
        assert!(r.total_reserves.is_empty());
    }
}

// Earned-rate feature (T-020): run a minimal block and return the
// recorded outer-loop earned-rate history under a given outer-loop spec.
fn earned_rate_history_under(outer_spec: Option<EarnedRateSpec>) -> Vec<f64> {
    let mortality = test_mortality();
    let product_key = "UL_ER";
    let mut products = HashMap::new();
    products.insert(
        product_key.to_string(),
        Arc::new(BlockProduct::from(test_product(product_key))),
    );
    let mut orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
    orchestrator.outer_loop_earned_rate = outer_spec;

    let mut blocks = vec![test_block("block_0", product_key, 3)];
    let econ = EconomicScenario {
        months: (0..12)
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
        projection_months: 12,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut abp = HashMap::new();
    abp.insert(product_key.to_string(), assumptions);

    let _ = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &abp,
        None,
        None,
    );
    blocks[0].earned_rate_history.clone()
}

#[test]
fn outer_loop_earned_rate_flat_override_substitutes() {
    // SimpleAssetModel earned = risk_free + credit_spread = 0.05.
    let baseline = earned_rate_history_under(None);
    assert_eq!(baseline.len(), 12);
    assert!(
        baseline.iter().all(|r| (r - 0.05).abs() < 1e-12),
        "baseline should be the asset-model rate 0.05: {baseline:?}"
    );
    // A Flat override substitutes that controlled rate every month.
    let flat = earned_rate_history_under(Some(EarnedRateSpec::Flat { rate: 0.09 }));
    assert!(
        flat.iter().all(|r| (r - 0.09).abs() < 1e-12),
        "Flat override should substitute 0.09: {flat:?}"
    );
}

#[test]
fn build_credited_rate_series_naer_glidepath_and_indexing() {
    use flexible_engine::earned_rate_spec::{
        EarnedRateSpec, GrossYieldSource, NewMoneyParams, RunoffParams,
    };
    // Forward scenario: flat 3% short rate, no yield_curve (new money falls
    // back to risk_free_rate). 200 months.
    let econ = EconomicScenario {
        months: (0..200)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.03,
                credit_spread: 0.0,
                yield_curve: None,
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    };
    let spec = EarnedRateSpec::Naer {
        gross_yield: GrossYieldSource::FromPortfolio,
        default_charge: 0.001,
        expense_charge: 0.001,
        new_money: NewMoneyParams {
            rating: "A".into(),
            tenor_months: 120,
            spread_bps: 90.0,
        },
        runoff: RunoffParams { horizon_months: 84 },
    };
    let pm0 = 60u32;
    let block_earned = 0.05;
    let to_monthly = |a: f64| (1.0_f64 + a).powf(1.0 / 12.0) - 1.0;
    let series = build_credited_rate_series(&spec, pm0, 0, &econ, block_earned, 0.004);

    // Leading [0, pm0) are the fallback (historical, unread for the reserve).
    assert!((series[0] - 0.004).abs() < 1e-12);
    assert!((series[(pm0 - 1) as usize] - 0.004).abs() < 1e-12);
    // t=0 (policy_month == pm0): existing_share = 1 → blend = gross 0.05;
    // NAER = 0.05 − 0.001 − 0.001 = 0.048 annual.
    assert!((series[pm0 as usize] - to_monthly(0.048)).abs() < 1e-12);
    // t ≥ horizon (84): existing_share = 0 → blend = new money
    // (risk_free 0.03 + 90bps = 0.039); NAER = 0.039 − 0.002 = 0.037.
    assert!((series[(pm0 + 84) as usize] - to_monthly(0.037)).abs() < 1e-12);

    // FromAssets → start yield (block earned rate) held flat.
    let fa = build_credited_rate_series(
        &EarnedRateSpec::FromAssets,
        pm0,
        0,
        &econ,
        block_earned,
        0.004,
    );
    assert!((fa[pm0 as usize] - to_monthly(block_earned)).abs() < 1e-12);
}

#[test]
fn build_credited_rate_series_scenario_blend_reads_derived_slot() {
    use actuarial_math::scenario::DerivedKey;
    use flexible_engine::{BlendMeasure, BlendTerm, GoesBlend};
    // Each forward month stamps a distinct EarnedRate derived value.
    let econ = EconomicScenario {
        months: (0..50)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.03,
                credit_spread: 0.0,
                yield_curve: None,
                factor_values: None,
                derived: vec![(DerivedKey::EarnedRate, 0.04 + 0.0001 * m as f64)],
                equity_return: None,
            })
            .collect(),
    };
    let spec = EarnedRateSpec::ScenarioBlend {
        blend: GoesBlend {
            measure: BlendMeasure::TotalReturn,
            terms: vec![BlendTerm {
                class: "long_inv_corp_bonds".into(),
                govt: None,
                weight: 1.0,
            }],
            annualize: false,
        },
    };
    let pm0 = 10u32;
    let to_monthly = |a: f64| (1.0_f64 + a).powf(1.0 / 12.0) - 1.0;
    let series = build_credited_rate_series(&spec, pm0, 0, &econ, 0.05, 0.004);
    // Historical months are the fallback; from pm0 the per-month derived value.
    assert!((series[(pm0 - 1) as usize] - 0.004).abs() < 1e-12);
    assert!((series[pm0 as usize] - to_monthly(0.04)).abs() < 1e-12);
    assert!((series[(pm0 + 5) as usize] - to_monthly(0.04 + 0.0005)).abs() < 1e-12);
}

#[test]
fn build_credited_rate_series_scenario_blend_falls_back_without_derived() {
    use flexible_engine::{BlendMeasure, BlendTerm, GoesBlend};
    // No derived value stamped (e.g. a non-GOES scenario) → defensive fallback
    // to the block earned rate. (Config-time guard rejects this combination.)
    let econ = EconomicScenario {
        months: (0..50)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.03,
                credit_spread: 0.0,
                yield_curve: None,
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    };
    let spec = EarnedRateSpec::ScenarioBlend {
        blend: GoesBlend {
            measure: BlendMeasure::Income,
            terms: vec![BlendTerm {
                class: "long_inv_corp_bonds".into(),
                govt: None,
                weight: 1.0,
            }],
            annualize: false,
        },
    };
    let to_monthly = |a: f64| (1.0_f64 + a).powf(1.0 / 12.0) - 1.0;
    let series = build_credited_rate_series(&spec, 10, 0, &econ, 0.055, 0.004);
    assert!((series[10] - to_monthly(0.055)).abs() < 1e-12);
}

#[test]
fn earned_rate_changes_inner_loop_reserve_vs_flat_baseline() {
    use actuarial_math::ProjectionBasis;
    // Golden (T-035 / NFR-002): a reserve basis that consumes an earned rate
    // produces a reserve distinct from the flat-credited baseline (the
    // earned rate flows through compute_block_reserves → series → cycle →
    // AV rollforward → reserve), and a flat earned rate equal to the scalar
    // reproduces the baseline exactly (pins the clone/recompute path).
    let month0_reserve = |earned: Option<EarnedRateSpec>| -> f64 {
        let mortality = test_mortality();
        let product_key = "UL_NAER";
        let mut products = HashMap::new();
        products.insert(
            product_key.to_string(),
            Arc::new(BlockProduct::from(test_product(product_key))),
        );
        let orchestrator =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
        let mut blocks = vec![test_block("block_0", product_key, 3)];
        let econ = EconomicScenario {
            months: (0..24)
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
            projection_months: 24,
            seed_credited_rate: 0.04,
            economic_scenario: econ,
            projection_start_date: TEST_START_DATE(),
        };
        let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
        let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
        strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
        let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
        let mut reserve_assumptions = FlexibleAssumptions::new(&mortality, 0.04)
            .with_max_months(120)
            .with_projection_basis(ProjectionBasis::Current);
        if let Some(spec) = earned {
            reserve_assumptions = reserve_assumptions.with_earned_rate_spec(spec);
        }
        let mut abp = HashMap::new();
        abp.insert(product_key.to_string(), assumptions);
        let inner_config = InnerLoopConfig {
            valuations: vec![InnerLoopValuation {
                basis_name: "statutory".to_string(),
                assumptions: reserve_assumptions,
                // Use the projected final account value as the reserve
                // observable: it is directly sensitive to the credited rate
                // (unlike pv_benefits − pv_premiums for a level-DB / no-lapse
                // product, where benefits don't depend on AV).
                reserve_fn: Arc::new(|acc| acc.final_account_value),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }],
            frequency: InnerLoopFrequency::Annual,
            stochastic: None,
        };
        let mut inner_loop_configs = HashMap::new();
        inner_loop_configs.insert(product_key.to_string(), inner_config);
        let result = orchestrator.run(
            &mut blocks,
            &config,
            &asset_models,
            &strategies,
            &abp,
            Some(&inner_loop_configs),
            None,
        );
        *result.block_results["block_0"][0]
            .total_reserves
            .get("statutory")
            .unwrap_or(&0.0)
    };

    let baseline = month0_reserve(None);
    // A high flat earned rate (12%) changes the reserve vs the 4% baseline.
    let high = month0_reserve(Some(EarnedRateSpec::Flat { rate: 0.12 }));
    assert!(
        (high - baseline).abs() > 1e-6,
        "earned rate must change the reserve: high={high}, baseline={baseline}"
    );
    // A flat earned rate equal to the scalar reproduces the baseline exactly
    // — proves the per-firing clone + reserve recompute is correct (no
    // placeholder-reserve_fn zeroing).
    let same = month0_reserve(Some(EarnedRateSpec::Flat { rate: 0.04 }));
    assert!(
        (same - baseline).abs() < 1e-6,
        "flat earned rate == scalar must reproduce the baseline: same={same}, baseline={baseline}"
    );
}

#[test]
fn outer_loop_earned_rate_from_assets_is_noop() {
    // FromAssets must be byte-identical to the no-spec default (NFR-001).
    let baseline = earned_rate_history_under(None);
    let from_assets = earned_rate_history_under(Some(EarnedRateSpec::FromAssets));
    assert_eq!(baseline, from_assets);
}

#[test]
fn window_then_anniversary_walkthrough_with_an_anniversary_inside_the_window() {
    // spec/reserve-carry-path FR-1 (acceptance test 0), as a walkthrough.
    //
    // Two one-policy blocks, 36 projection months, monthly window M = 12:
    //   block_nb — new business, issued on the projection date
    //   block_if — in force, issued 5 months before the projection date
    //              (policy_month 6 at inception: completed duration 5)
    //
    //   ALM month   block_nb                      block_if
    //   0           inception, fires              inception, fires
    //   1..=12      window, fires every month     window, fires every month
    //   7           window                        ALSO its first anniversary
    //                                             (completed 12). Inside the
    //                                             window that is just another
    //                                             monthly firing.
    //   12          window; also its anniversary  window
    //   13..=18     nothing                       nothing
    //   19          nothing                       anniversary (24), fires
    //   24          anniversary (24), fires       nothing
    //   31          nothing                       anniversary (36), fires
    //   36          anniversary (36), fires       nothing
    //
    // The window is in ALM months and applies to everyone; after it, each
    // policy fires on its own grid, so the two blocks alternate. In PR-1 a
    // month with no firing has an empty `total_reserves`; PR-3 of the spec
    // fills those months from the carry path.
    let mortality = test_mortality();
    let product_key = "UL_WIN";
    let product = Arc::new(BlockProduct::from(test_product(product_key)));
    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product);
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let mut block_if = test_block("block_if", product_key, 1);
    {
        // Issued 5 months before the projection date: the T-311 aging
        // invariant `attained_age_months = issue_age*12 + (policy_month - 1)`.
        let st = &mut block_if.policies[0].state;
        st.policy_month = 6;
        st.attained_age_months = 35 * 12 + 5;
    }
    let mut blocks = vec![test_block("block_nb", product_key, 1), block_if];

    let months = 36u32;
    let econ = EconomicScenario {
        months: (0..months)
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
        projection_months: months,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    for id in ["block_nb", "block_if"] {
        asset_models.insert(id.to_string(), Box::new(SimpleAssetModel));
        strategies.insert(id.to_string(), Box::new(PriorMonthEarned));
    }

    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(
        product_key.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04),
    );
    let inner_config = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "statutory".to_string(),
            assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(120),
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: true,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::WindowThenAnniversary { monthly_until: 12 },
        stochastic: None,
    };
    let mut inner_loop_configs = HashMap::new();
    inner_loop_configs.insert(product_key.to_string(), inner_config);

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_loop_configs),
        None,
    );

    // PR-3: every month now has a statutory figure (fired or carried);
    // the firing months are the ones whose movement says `fired`.
    let fired = |block: &str| -> Vec<u32> {
        result.block_results[block]
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.reserve_movements
                    .get("statutory")
                    .is_some_and(|m| m.fired > 0)
            })
            .map(|(m, _)| m as u32)
            .collect()
    };
    for block in ["block_nb", "block_if"] {
        for (m, r) in result.block_results[block].iter().enumerate() {
            assert!(
                r.total_reserves.contains_key("statutory"),
                "{block} month {m}: fired or carried, never absent"
            );
        }
    }
    let window: Vec<u32> = (0..=12).collect();
    let expect_nb: Vec<u32> = window.iter().copied().chain([24, 36]).collect();
    let expect_if: Vec<u32> = window.iter().copied().chain([19, 31]).collect();
    assert_eq!(result.block_results["block_nb"].len(), 37);
    assert_eq!(
        fired("block_nb"),
        expect_nb,
        "new business: window then ALM 24, 36"
    );
    assert_eq!(
        fired("block_if"),
        expect_if,
        "in force (offset 5): window then its own anniversaries at ALM 19, 31; \
         the anniversary at ALM 7 is inside the window"
    );
    // Both blocks stay in force to the horizon, so every gap is a
    // non-firing month and not a terminated policy.
    for block in ["block_nb", "block_if"] {
        assert!(
            result.block_results[block][36].policy_count > 0,
            "{block} in force at 36"
        );
    }
}

/// Annual firings with the carry path requested: the block, blocks and
/// inner-loop config for the two carry tests below.
struct CarryFixture<'a> {
    orch: AlmOrchestrator,
    blocks: Vec<BlockState>,
    config: AlmRunConfig,
    asset_models: HashMap<String, Box<dyn AssetModel>>,
    strategies: HashMap<String, Box<dyn CreditedRateStrategy>>,
    assumptions: HashMap<String, FlexibleAssumptions<'a>>,
    inner: HashMap<String, InnerLoopConfig<'a>>,
}

impl CarryFixture<'_> {
    fn run(mut self) -> Vec<MonthlyBlockResult> {
        let result = self.orch.run(
            &mut self.blocks,
            &self.config,
            &self.asset_models,
            &self.strategies,
            &self.assumptions,
            Some(&self.inner),
            None,
        );
        result.block_results["block_0"].clone()
    }

    /// Run with `audit` as the audit set; returns the block months and
    /// the per-policy provenance the run recorded.
    #[expect(clippy::type_complexity)]
    fn run_with_provenance(
        mut self,
        audit: &[&str],
    ) -> (
        Vec<MonthlyBlockResult>,
        HashMap<(String, u32, String), PolicyReserveProvenance>,
    ) {
        self.orch
            .set_audit_policies(audit.iter().map(|s| s.to_string()).collect());
        let result = self.orch.run(
            &mut self.blocks,
            &self.config,
            &self.asset_models,
            &self.strategies,
            &self.assumptions,
            Some(&self.inner),
            None,
        );
        let prov = self.orch.audit_reserve_provenance.lock().unwrap().clone();
        (result.block_results["block_0"].clone(), prov)
    }
}

/// `spec/reserve-carry-path` FR-4 per policy: an audit policy has a
/// provenance record for every month, fired on firing months and carried
/// between, its legs sum to the change in its own reserve, and the audit
/// policies' records sum to their share of the block movement; a policy
/// outside the audit set records nothing.
#[test]
fn audit_policies_record_per_policy_reserve_provenance() {
    let mortality = test_mortality();
    let (br, prov) = carry_fixture(&mortality, AlmParallelConfig::sequential(), false)
        .run_with_provenance(&["P0", "P1"]);
    assert_eq!(br.len(), 37);
    assert!(
        prov.keys().all(|(pid, _, _)| pid == "P0" || pid == "P1"),
        "only audit policies are recorded"
    );
    for pid in ["P0", "P1"] {
        let mut prev = 0.0;
        for m in 0..37u32 {
            let p = prov
                .get(&(pid.to_string(), m, "statutory".to_string()))
                .unwrap_or_else(|| panic!("{pid} month {m}: provenance present"));
            let want = if m % 12 == 0 {
                ReserveSource::Fired
            } else {
                ReserveSource::Carried
            };
            assert_eq!(p.source, want, "{pid} month {m}");
            if want == ReserveSource::Carried {
                assert_eq!(p.true_up, 0.0, "{pid} month {m}");
            }
            assert!(
                (p.release + p.accrual + p.true_up - (p.reserve - prev)).abs() < 1e-9,
                "{pid} month {m}: legs {} + {} + {} vs Δ {}",
                p.release,
                p.accrual,
                p.true_up,
                p.reserve - prev
            );
            prev = p.reserve;
        }
    }
    // Three identical policies: two audited records are two thirds of
    // the block's reserve and of its movement.
    for (m, r) in br.iter().enumerate() {
        let mv = &r.reserve_movements["statutory"];
        let key = |pid: &str| (pid.to_string(), m as u32, "statutory".to_string());
        let sum: f64 = ["P0", "P1"].iter().map(|pid| prov[&key(pid)].reserve).sum();
        assert!(
            (sum - r.total_reserves["statutory"] * 2.0 / 3.0).abs() < 1e-6,
            "month {m}: audited sum {sum} vs block {} (P0 {:?}, P1 {:?})",
            r.total_reserves["statutory"],
            prov[&key("P0")],
            prov[&key("P1")]
        );
        let legs: f64 = ["P0", "P1"]
            .iter()
            .map(|pid| {
                let p = &prov[&key(pid)];
                p.release + p.accrual + p.true_up
            })
            .sum();
        assert!((legs - mv.total() * 2.0 / 3.0).abs() < 1e-6, "month {m}");
    }
}

/// A derived basis moves with its parent: the tax multiple's movement is
/// the parent's scaled to the derived total, with the parent's counts.
#[test]
fn derived_basis_movement_scales_the_parents() {
    let mortality = test_mortality();
    let mut fx = carry_fixture(&mortality, AlmParallelConfig::sequential(), false);
    fx.orch
        .set_derived_reserves(vec![derived_reserve::DerivedReserve {
            name: "tax".to_string(),
            formula: derived_reserve::DerivedFormula::Single(
                derived_reserve::DerivedComponent::FactorOfReserve {
                    source_reserve: "statutory".to_string(),
                    factor: 0.9281,
                },
            ),
        }]);
    let br = fx.run();
    for (m, r) in br.iter().enumerate() {
        let stat = &r.reserve_movements["statutory"];
        let tax = r
            .reserve_movements
            .get("tax")
            .unwrap_or_else(|| panic!("month {m}: tax movement present"));
        assert_eq!(
            (tax.fired, tax.carried, tax.carried_flat),
            (stat.fired, stat.carried, stat.carried_flat)
        );
        for (a, b) in [
            (tax.release, stat.release),
            (tax.accrual, stat.accrual),
            (tax.true_up, stat.true_up),
        ] {
            assert!(
                (a - b * 0.9281).abs() < 1e-9,
                "month {m}: {a} vs {b} × 0.9281"
            );
        }
    }
}

fn carry_fixture<'a>(
    mortality: &'a MortalityAssumptionSet,
    parallel: AlmParallelConfig,
    paid_up: bool,
) -> CarryFixture<'a> {
    let product_key = "UL_CARRY";
    let product = Arc::new(BlockProduct::from(test_product(product_key)));
    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product);
    let orchestrator = AlmOrchestrator::with_parallel_config(products, parallel);
    let blocks = vec![test_block("block_0", product_key, 3)];
    let months = 36u32;
    let econ = EconomicScenario {
        months: (0..months)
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
        projection_months: months,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(
        product_key.to_string(),
        FlexibleAssumptions::new(mortality, 0.04),
    );
    let inner_config = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "statutory".to_string(),
            assumptions: FlexibleAssumptions::new(mortality, 0.04).with_carry_path(),
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            // Continuing premiums: an unfloored PV(B) − PV(P) that moves
            // every month. Paid-up: PV(benefits) alone on a fund the
            // valuation projection lapses within months, so the path is
            // shorter than the gap.
            premium_per_payment: paid_up.then_some(0.0),
            floor_at_zero: false,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::Annual,
        stochastic: None,
    };
    let mut inner_loop_configs = HashMap::new();
    inner_loop_configs.insert(product_key.to_string(), inner_config);
    CarryFixture {
        orch: orchestrator,
        blocks,
        config,
        asset_models,
        strategies,
        assumptions: assumptions_by_product,
        inner: inner_loop_configs,
    }
}

#[test]
fn carried_months_follow_the_path_times_in_force() {
    // spec/reserve-carry-path FR-3, FR-4, FR-5 with a real path: every
    // month has the basis; non-firing months are carried from the path
    // (not flat); the movement split sums to the change in reserve; the
    // true-up is non-zero only on firing months.
    let mortality = test_mortality();
    let br = &carry_fixture(&mortality, AlmParallelConfig::sequential(), false).run();
    assert_eq!(br.len(), 37);
    for (m, r) in br.iter().enumerate() {
        let mv = r
            .reserve_movements
            .get("statutory")
            .unwrap_or_else(|| panic!("month {m}: movement present"));
        assert!(r.total_reserves.contains_key("statutory"), "month {m}");
        if m % 12 == 0 {
            assert_eq!(
                (mv.fired, mv.carried, mv.carried_flat),
                (3, 0, 0),
                "month {m}"
            );
        } else {
            assert_eq!(
                (mv.fired, mv.carried, mv.carried_flat),
                (0, 3, 0),
                "month {m}"
            );
            assert_eq!(mv.true_up, 0.0, "month {m}");
        }
        if m > 0 {
            let delta = r.total_reserves["statutory"] - br[m - 1].total_reserves["statutory"];
            assert!(
                (delta - mv.total()).abs() <= 1e-9 * delta.abs().max(1.0),
                "month {m}: movements {} vs change {delta}",
                mv.total()
            );
        }
    }
    // The carried series moves every month (a path, not a flat hold).
    let r5 = br[5].total_reserves["statutory"];
    let r6 = br[6].total_reserves["statutory"];
    assert!(r5 != r6, "carried months differ: {r5} vs {r6}");
}

#[test]
fn carried_months_hold_the_last_path_value_when_the_path_is_shorter_than_the_gap() {
    // A firing's path can be shorter than the gap to the next firing
    // (the walk ended: a paid-up basis lapsing a thin fund, a cap on
    // `max_months`). The actual policy is still in force, so the months
    // past the path hold its last value — or the fired value when the
    // path is empty — counted as flat (provenance), never absent, and
    // the movement split still closes.
    let mortality = test_mortality();
    let fx = carry_fixture(&mortality, AlmParallelConfig::sequential(), false);
    let entry = &fx.blocks[0].policies[0];
    let cfg = &fx.inner["UL_CARRY"];
    let inforce = entry.state.inforce;
    let mut short = CarryPath::flat(0.0);
    short.kind = CarryKind::Path;
    short.len = 3;
    short.r[..3].copy_from_slice(&[10.0, 11.0, 12.0]);
    let mut guard = fx
        .orch
        .checkout_block_carry("block_0", &fx.blocks[0].policies, &fx.inner);
    let slots = guard.store_mut().policy_slots_mut(0);
    slots[0] = Some(CarryEntry {
        fired_at: 12,
        path: Some(short),
        r_fired: 9.0,
        monthly_rate: 0.0,
        last_r: 12.0,
        last_inforce: inforce,
        model_tier: actuarial_math::gpvad::ReserveModelTier::FullEngine,
    });
    let mut movements = HashMap::new();
    // Month 17 is k = 5, past the three-month path: held at 12.
    let out = fx
        .orch
        .carried_reserves(entry, cfg, 17, 0.0, slots, &mut movements);
    assert_eq!(out["statutory"], 12.0 * inforce);
    {
        let m = &movements["statutory"];
        assert_eq!((m.fired, m.carried, m.carried_flat), (0, 0, 1));
        assert_eq!(m.accrual, 0.0);
        assert_eq!(m.release, 0.0);
    }
    // Month 14 is k = 2, inside the path: carried, not flat.
    let out = fx
        .orch
        .carried_reserves(entry, cfg, 14, 0.0, slots, &mut movements);
    assert_eq!(out["statutory"], 11.0 * inforce);
    assert_eq!(movements["statutory"].carried, 1);
    // An empty path holds the fired value.
    let mut empty = CarryPath::flat(0.0);
    empty.kind = CarryKind::Path;
    empty.len = 0;
    slots[0] = Some(CarryEntry {
        fired_at: 24,
        path: Some(empty),
        r_fired: 9.0,
        monthly_rate: 0.0,
        last_r: 9.0,
        last_inforce: inforce,
        model_tier: actuarial_math::gpvad::ReserveModelTier::FullEngine,
    });
    let out = fx
        .orch
        .carried_reserves(entry, cfg, 25, 0.0, slots, &mut movements);
    assert_eq!(out["statutory"], 9.0 * inforce);
    assert_eq!(movements["statutory"].carried_flat, 2);
}

#[test]
fn a_firing_that_follows_a_firing_reports_accrual_not_true_up() {
    // With a monthly schedule every month fires, so no path is ever
    // wanted and nothing is expected: the change between two firings is
    // accrual (plus release), never a true-up, and no month is carried.
    let mortality = test_mortality();
    let mut fx = carry_fixture(&mortality, AlmParallelConfig::sequential(), false);
    fx.inner.get_mut("UL_CARRY").unwrap().frequency = InnerLoopFrequency::Monthly;
    let br = fx.run();
    for (m, r) in br.iter().enumerate() {
        let mv = &r.reserve_movements["statutory"];
        assert_eq!(
            (mv.fired, mv.carried, mv.carried_flat),
            (3, 0, 0),
            "month {m}"
        );
        assert_eq!(mv.true_up, 0.0, "month {m}: nothing was expected");
        if m > 0 {
            let delta = r.total_reserves["statutory"] - br[m - 1].total_reserves["statutory"];
            assert!(
                (delta - mv.total()).abs() <= 1e-9 * delta.abs().max(1.0),
                "month {m}: movements {} vs change {delta}",
                mv.total()
            );
        }
    }
}

#[test]
fn carried_reserves_agree_between_sequential_and_parallel() {
    // NFR-3: the carried values and the movement split are the same on
    // the sequential and the policy-parallel paths.
    let mortality = test_mortality();
    let a = &carry_fixture(&mortality, AlmParallelConfig::sequential(), false).run();
    let b = &carry_fixture(
        &mortality,
        AlmParallelConfig {
            block_parallel_threshold: usize::MAX,
            policy_parallel_threshold: 1,
        },
        false,
    )
    .run();
    assert_eq!(a.len(), b.len());
    let close = |x: f64, y: f64| (x - y).abs() <= 1e-9 * x.abs().max(1.0);
    for m in 0..a.len() {
        let (ra, rb) = (&a[m].total_reserves, &b[m].total_reserves);
        assert_eq!(ra.len(), rb.len(), "month {m}: key sets");
        for (k, va) in ra {
            assert!(close(*va, rb[k]), "month {m} {k}: {va} vs {}", rb[k]);
        }
        let (ma, mb) = (
            &a[m].reserve_movements["statutory"],
            &b[m].reserve_movements["statutory"],
        );
        assert_eq!(
            (ma.fired, ma.carried, ma.carried_flat),
            (mb.fired, mb.carried, mb.carried_flat)
        );
        assert!(
            close(ma.release, mb.release)
                && close(ma.accrual, mb.accrual)
                && close(ma.true_up, mb.true_up),
            "month {m}: movements"
        );
    }
}

#[test]
fn core2_heterogeneous_carry_offsets_par_chunks_determinism_and_reset() {
    // CORE-2 (#297):
    // 1. Variable valuation-basis counts across policies in one block
    //    (`UL_TWO_BASES` = 2 bases, `UL_ONE_BASIS` = 1 basis) across 150
    //    policies (> 2 `POLICY_CHUNK = 64` chunks) produce exact variable-
    //    stride `policy_carry_offsets`, deterministic bit-identical parallel
    //    reserves/movements across repeated runs, and match sequential.
    // 2. Reusing `&AlmOrchestrator` across runs (`run_with_diagnostics`)
    //    clears `BlockCarryStore` slots cleanly so Run 2 matches a fresh
    //    orchestrator bit-for-bit.
    let mortality = test_mortality();
    let prod_two = "UL_TWO_BASES";
    let prod_one = "UL_ONE_BASIS";

    let make_products = || {
        HashMap::from([
            (
                prod_two.to_string(),
                Arc::new(BlockProduct::from(test_product(prod_two))),
            ),
            (
                prod_one.to_string(),
                Arc::new(BlockProduct::from(test_product(prod_one))),
            ),
        ])
    };

    let make_block = || {
        let mut b = test_block("block_het", prod_two, 150);
        for (idx, p) in b.policies.iter_mut().enumerate() {
            if idx % 3 == 1 {
                p.product_key = prod_one.to_string();
                p.product_id = prod_one.to_string();
            }
            p.overrides.face_amount = 200_000.0 + (idx as f64) * 1_500.0;
        }
        b
    };

    let make_val = |name: &str, disc: f64| InnerLoopValuation {
        basis_name: name.to_string(),
        assumptions: FlexibleAssumptions::new(&mortality, disc).with_carry_path(),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let inner_configs = HashMap::from([
        (
            prod_two.to_string(),
            InnerLoopConfig {
                valuations: vec![make_val("statutory", 0.04), make_val("gaap", 0.05)],
                frequency: InnerLoopFrequency::Annual,
                stochastic: None,
            },
        ),
        (
            prod_one.to_string(),
            InnerLoopConfig {
                valuations: vec![make_val("statutory", 0.04)],
                frequency: InnerLoopFrequency::Annual,
                stochastic: None,
            },
        ),
    ]);

    let outer_assumptions = HashMap::from([
        (
            prod_two.to_string(),
            FlexibleAssumptions::new(&mortality, 0.04),
        ),
        (
            prod_one.to_string(),
            FlexibleAssumptions::new(&mortality, 0.04),
        ),
    ]);

    let months = 24u32;
    let econ = EconomicScenario {
        months: (0..months)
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
    let cfg = AlmRunConfig {
        projection_months: months,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };

    let run_once = |orch: &AlmOrchestrator| -> Vec<MonthlyBlockResult> {
        let mut blocks = vec![make_block()];
        let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        asset_models.insert("block_het".to_string(), Box::new(SimpleAssetModel));
        let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
        strategies.insert("block_het".to_string(), Box::new(PriorMonthEarned));
        let collector = DiagnosticCollector::new();
        let res = orch.run_with_diagnostics(
            &mut blocks,
            &cfg,
            &asset_models,
            &strategies,
            &outer_assumptions,
            Some(&inner_configs),
            None,
            &collector,
        );
        assert!(!collector.has_errors(), "{:?}", collector.snapshot());
        res.block_results["block_het"].clone()
    };

    let par_orch = AlmOrchestrator::with_parallel_config(
        make_products(),
        AlmParallelConfig {
            block_parallel_threshold: usize::MAX,
            policy_parallel_threshold: 1,
        },
    );
    let seq_orch =
        AlmOrchestrator::with_parallel_config(make_products(), AlmParallelConfig::sequential());

    let par_run_1 = run_once(&par_orch);
    // Verify variable-stride prefix-sum offsets: 100 two-basis + 50 one-basis = 250 slots.
    {
        let state = par_orch.scenario_state();
        let map = state.carry.lock().unwrap();
        let store = &map["block_het"];
        assert_eq!(store.policy_carry_offsets.len(), 151);
        assert_eq!(store.carry_entries.len(), 250);
        assert_eq!(
            store.policy_carry_offsets[1] - store.policy_carry_offsets[0],
            2
        );
        assert_eq!(
            store.policy_carry_offsets[2] - store.policy_carry_offsets[1],
            1
        );
    }

    // Run 2 on the SAME `par_orch` must reset carry state cleanly and be
    // 0-ULP bit-identical to Run 1 (and to a brand-new parallel orchestrator).
    let par_run_2 = run_once(&par_orch);
    let seq_run = run_once(&seq_orch);
    assert_eq!(par_run_1.len(), seq_run.len());

    let close = |x: f64, y: f64| (x - y).abs() <= 1e-9 * x.abs().max(1.0);
    for m in 0..par_run_1.len() {
        for basis in ["statutory", "gaap"] {
            // Bit-identical across repeated parallel runs (deterministic par_chunks fold)
            assert_eq!(
                par_run_1[m].total_reserves[basis].to_bits(),
                par_run_2[m].total_reserves[basis].to_bits(),
                "month {m} {basis}: parallel non-determinism"
            );
            let mv1 = &par_run_1[m].reserve_movements[basis];
            let mv2 = &par_run_2[m].reserve_movements[basis];
            assert_eq!(mv1.release.to_bits(), mv2.release.to_bits());
            assert_eq!(mv1.accrual.to_bits(), mv2.accrual.to_bits());
            assert_eq!(mv1.true_up.to_bits(), mv2.true_up.to_bits());
            assert_eq!(
                (mv1.fired, mv1.carried, mv1.carried_flat),
                (mv2.fired, mv2.carried, mv2.carried_flat)
            );

            // Matches sequential within FP association tolerance, with exact counts
            let mv_seq = &seq_run[m].reserve_movements[basis];
            assert!(close(
                par_run_1[m].total_reserves[basis],
                seq_run[m].total_reserves[basis]
            ));
            assert_eq!(
                (mv1.fired, mv1.carried, mv1.carried_flat),
                (mv_seq.fired, mv_seq.carried, mv_seq.carried_flat)
            );
            assert!(
                close(mv1.release, mv_seq.release)
                    && close(mv1.accrual, mv_seq.accrual)
                    && close(mv1.true_up, mv_seq.true_up)
            );
            if m > 0 {
                let delta =
                    par_run_1[m].total_reserves[basis] - par_run_1[m - 1].total_reserves[basis];
                assert!(close(delta, mv1.total()));
            }
        }
    }
}

#[test]
fn run_with_annual_reserves() {
    let mortality = test_mortality();
    let product_key = "UL_RES";
    let product = Arc::new(BlockProduct::from(test_product(product_key)));

    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product);

    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let mut blocks = vec![test_block("block_0", product_key, 3)];

    let econ = EconomicScenario {
        months: (0..24)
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
        projection_months: 24,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));

    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let reserve_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(120);

    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.to_string(), assumptions);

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
    inner_loop_configs.insert(product_key.to_string(), inner_config);

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_loop_configs),
        None,
    );

    let block_results = &result.block_results["block_0"];
    // 24 marched months + the t=0 inception opening (alm-time-zero / H1).
    assert_eq!(block_results.len(), 25);

    // Annual frequency: month 0, 12 should have reserves
    assert!(
        block_results[0].total_reserves.contains_key("statutory"),
        "Month 0 should have statutory reserve (0 % 12 == 0)"
    );
    assert!(
        block_results[12].total_reserves.contains_key("statutory"),
        "Month 12 should have statutory reserve"
    );

    // spec/reserve-carry-path FR-3: a non-anniversary month carries the
    // last firing's per-unit value × actual in force. This config emits
    // no path (the flag is off), so the carry is flat (FR-7) and says so.
    let m6 = &block_results[6];
    assert!(
        m6.total_reserves.contains_key("statutory"),
        "Month 6 carries the statutory reserve"
    );
    let mv6 = &m6.reserve_movements["statutory"];
    assert_eq!((mv6.fired, mv6.carried, mv6.carried_flat), (0, 0, 3));
    assert_eq!(mv6.true_up, 0.0);
    for m in 1..=24usize {
        let delta = block_results[m].total_reserves["statutory"]
            - block_results[m - 1].total_reserves["statutory"];
        let total = block_results[m].reserve_movements["statutory"].total();
        assert!(
            (delta - total).abs() <= 1e-9 * delta.abs().max(1.0),
            "month {m}: movements {total} vs change {delta}"
        );
    }

    // Check policies are still in force at month 12
    assert!(
        block_results[12].policy_count > 0,
        "Month 12 should have in-force policies, got {}",
        block_results[12].policy_count
    );

    // Verify reserves are present and non-negative (floor_at_zero = true)
    for month_idx in [0, 12] {
        let reserves = &block_results[month_idx].total_reserves;
        assert!(
            reserves.contains_key("statutory"),
            "Month {} should have statutory reserve entry, got {:?}",
            month_idx,
            reserves
        );
        assert!(
            *reserves.get("statutory").unwrap() >= 0.0,
            "Month {} statutory reserve should be >= 0",
            month_idx,
        );
    }
}

/// reinvest-dynamic-strategy R6 (REQ-520/521): a best-estimate basis using
/// the cash-flow method with `accumulate_liability_duration` set surfaces a
/// per-policy duration that the orchestrator PV-weights and writes onto the
/// block portfolio at each firing — the channel the reinvestment model
/// reads next month. A paid-up basis (no future premiums) guarantees a
/// positive prospective net liability, so the duration is well-defined.
#[test]
fn best_estimate_firing_writes_block_liability_duration_to_portfolio() {
    use flexible_engine::reserve_recipe::{
        ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec, ReserveRecipe, ValuationPremiumSpec,
    };

    let mortality = test_mortality();
    let product_key = "UL_DUR";
    let product = Arc::new(BlockProduct::from(test_product(product_key)));
    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product);

    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
    let mut blocks = vec![test_block("block_0", product_key, 3)];
    // Paid-up policies (the recipe-aware cash-flow method reprojects the
    // outer premium, so zeroing it here is what makes the net liability
    // positive and the Macaulay duration well-defined).
    for p in &mut blocks[0].policies {
        p.overrides.annual_premium = 0.0;
    }

    let econ = EconomicScenario {
        months: (0..24)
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
        projection_months: 24,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.to_string(), assumptions);

    // Best-estimate basis: cash-flow method, paid-up (premium 0 ⇒ positive
    // net liability), with duration accumulation switched on (the flag the
    // engine sets at setup under `dynamic.duration_targeting`).
    let mut be_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(120);
    be_assumptions.accumulate_liability_duration = true;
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
    let inner_config = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: BEST_ESTIMATE_BASIS.to_string(),
            assumptions: be_assumptions,
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: Some(0.0), // paid-up
            floor_at_zero: false,
            recipe: Some(recipe),
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::Annual,
        stochastic: None,
    };
    let mut inner_loop_configs = HashMap::new();
    inner_loop_configs.insert(product_key.to_string(), inner_config);

    // Before any firing the portfolio carries no liability duration.
    assert!(blocks[0].asset_portfolio.liability_duration.is_none());

    let _ = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_loop_configs),
        None,
    );

    // After the annual firings the orchestrator has published a positive,
    // plausible block liability duration onto the portfolio channel.
    let d = blocks[0]
        .asset_portfolio
        .liability_duration
        .expect("a best-estimate firing must write the block liability duration");
    assert!(
        d > 0.0 && d < 30.0,
        "block liability duration {d} implausible"
    );
}

#[test]
fn run_with_monthly_reserves() {
    let mortality = test_mortality();
    let product_key = "UL_MRES";
    let product = Arc::new(BlockProduct::from(test_product(product_key)));

    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product);

    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let mut blocks = vec![test_block("block_0", product_key, 2)];

    let econ = EconomicScenario {
        months: (0..6)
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
        projection_months: 6,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));

    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let reserve_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(60);

    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.to_string(), assumptions);

    let inner_config = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "best_estimate".to_string(),
            assumptions: reserve_assumptions,
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::Monthly,
        stochastic: None,
    };

    let mut inner_loop_configs = HashMap::new();
    inner_loop_configs.insert(product_key.to_string(), inner_config);

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_loop_configs),
        None,
    );

    let block_results = &result.block_results["block_0"];

    // Monthly frequency: every month should have reserves
    for (i, r) in block_results.iter().enumerate() {
        assert!(
            r.total_reserves.contains_key("best_estimate"),
            "Month {} should have best_estimate reserve",
            i
        );
    }
}

#[test]
fn calendar_adjustment_t0_clean_marched_discounts_from_monthiversary() {
    // T-312 convention (actuary): t=0 is the as-of-extract snapshot (reported
    // as-is); each marched month discounts the next-monthiversary reserve back
    // to the valuation date. Two blocks with identical policies but different
    // issue day-of-month (the 1st vs the 15th, projection starting on the 1st):
    //  - month 0: equal — both snapshots, no adjustment.
    //  - marched: differ — the 1st-issue block's monthiversary IS the valuation
    //    date (no discount), the 15th-issue block's is ~half a month ahead
    //    (discounted back).
    let mortality = test_mortality();
    let product_key = "UL_VAL";
    let product = Arc::new(BlockProduct::from(test_product(product_key)));

    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product);

    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let start_date = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
    let issue_date_aligned = start_date; // no offset
    let issue_date_mid = NaiveDate::from_ymd_opt(2025, 1, 15).unwrap(); // 14 days offset

    let face = 250_000.0;
    let premium = 3_000.0;

    // Build two blocks: one aligned, one mid-month
    let make_block = |block_id: &str, idate: NaiveDate| -> BlockState {
        let policies = vec![PolicyStateEntry {
            policy_id: "P0".to_string(),
            state: PolicyState::with_details(premium / 12.0, face, 35),
            product_key: product_key.to_string(),
            product_id: product_key.to_string(),
            overrides: PolicyOverrides {
                face_amount: face,
                annual_premium: premium,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            issue_date: idate,
            vul_returns: None,
            contract: ContractState::None,
        }];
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
    };

    let mut blocks = vec![
        make_block("aligned", issue_date_aligned),
        make_block("mid_month", issue_date_mid),
    ];

    let econ = EconomicScenario {
        months: (0..13)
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
        projection_months: 13,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: start_date,
    };

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("aligned".to_string(), Box::new(SimpleAssetModel));
    asset_models.insert("mid_month".to_string(), Box::new(SimpleAssetModel));

    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("aligned".to_string(), Box::new(PriorMonthEarned));
    strategies.insert("mid_month".to_string(), Box::new(PriorMonthEarned));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let reserve_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(120);

    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.to_string(), assumptions);

    let inner_config = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "statutory".to_string(),
            assumptions: reserve_assumptions,
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: false, // allow negative to see the raw adjustment
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::Monthly,
        stochastic: None,
    };

    let mut inner_loop_configs = HashMap::new();
    inner_loop_configs.insert(product_key.to_string(), inner_config);

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_loop_configs),
        None,
    );

    let aligned = &result.block_results["aligned"];
    let mid = &result.block_results["mid_month"];

    // Identical policies ⇒ identical raw reserve at each month; only the
    // calendar adjustment differs by issue day.
    // Month 0 (t=0): both reported as-is (snapshot) ⇒ equal.
    let a0 = *aligned[0]
        .total_reserves
        .get("statutory")
        .expect("aligned m0");
    let m0 = *mid[0].total_reserves.get("statutory").expect("mid m0");
    assert!(
        (a0 - m0).abs() < 1e-10,
        "t=0 must match (snapshot as-is): {a0} vs {m0}"
    );

    // Marched month 1: the 1st-issue block's monthiversary == the valuation
    // date (no discount); the 15th-issue block discounts back ~half a month.
    // So they differ (when the raw reserve is non-zero), and the discounted
    // one is smaller in magnitude.
    let a1 = *aligned[1]
        .total_reserves
        .get("statutory")
        .expect("aligned m1");
    let m1 = *mid[1].total_reserves.get("statutory").expect("mid m1");
    if a1.abs() > 1e-6 {
        assert!(
            (a1 - m1).abs() > 1e-10,
            "marched: issue day must shift the reserve via discount-back: {a1} vs {m1}"
        );
        assert!(
            m1.abs() < a1.abs(),
            "discount-back must shrink magnitude: {a1} vs {m1}"
        );
    }
}

#[test]
fn fractional_month_offset_same_date() {
    let date = NaiveDate::from_ymd_opt(2025, 3, 1).unwrap();
    assert_eq!(fractional_month_offset(date, 0, date), 0.0);
}

#[test]
fn fractional_month_offset_snap_ahead() {
    // Issue Jan 15, policy_month=2 → snap = Mar 15
    // Valuation = Mar 1 → snap is 14 days ahead
    let issue = NaiveDate::from_ymd_opt(2025, 1, 15).unwrap();
    let valuation = NaiveDate::from_ymd_opt(2025, 3, 1).unwrap();
    let offset = fractional_month_offset(issue, 2, valuation);
    // 14 days / 31 days in March ≈ 0.452
    assert!(offset > 0.0, "Snap ahead should be positive");
    assert!((offset - 14.0 / 31.0).abs() < 1e-10);
}

#[test]
fn fractional_month_offset_snap_behind() {
    // Issue Jan 5, policy_month=2 → snap = Mar 5
    // Valuation = Mar 20 → snap is 15 days behind
    let issue = NaiveDate::from_ymd_opt(2025, 1, 5).unwrap();
    let valuation = NaiveDate::from_ymd_opt(2025, 3, 20).unwrap();
    let offset = fractional_month_offset(issue, 2, valuation);
    // -15 days / 31 days in March ≈ -0.484
    assert!(offset < 0.0, "Snap behind should be negative");
    assert!((offset - (-15.0 / 31.0)).abs() < 1e-10);
}

#[test]
fn fractional_month_offset_clamps_feb29_per_dec8() {
    // DEC-8: February monthiversaries never land on Feb 29 (clamped to Feb 28) so
    // `fractional_month_offset` stays consistent with `next_monthiversary_index`.
    let issue_31 = NaiveDate::from_ymd_opt(2023, 1, 31).unwrap();
    let val_feb28_leap = NaiveDate::from_ymd_opt(2024, 2, 28).unwrap();
    let idx_31 = next_monthiversary_index(issue_31, val_feb28_leap);
    assert_eq!(idx_31, 13);
    assert_eq!(
        fractional_month_offset(issue_31, idx_31, val_feb28_leap),
        0.0
    );

    // Mid-Feb valuation in leap year 2024: snap is Feb 28 (14 days ahead) over a 28-day Feb (365-day year).
    let val_feb14_leap = NaiveDate::from_ymd_opt(2024, 2, 14).unwrap();
    assert!((fractional_month_offset(issue_31, 13, val_feb14_leap) - 14.0 / 28.0).abs() < 1e-12);

    // Leap-day issue date (2020-02-29) evaluated on 2024-02-28 (48 months later) also clamps to Feb 28.
    let issue_leap = NaiveDate::from_ymd_opt(2020, 2, 29).unwrap();
    let idx_leap = next_monthiversary_index(issue_leap, val_feb28_leap);
    assert_eq!(idx_leap, 48);
    assert_eq!(
        fractional_month_offset(issue_leap, idx_leap, val_feb28_leap),
        0.0
    );
}

#[test]
fn t312_inforce_reserve_discounts_monthiversary_back_to_valuation_date() {
    // T-312 convention (actuary): the clean reserve sits on the policy's next
    // monthiversary on/after the reporting date; discount it BACK to the exact
    // valuation date (simple interest). t=0 is the as-of-extract snapshot →
    // reported as-is (no adjustment).
    use flexible_engine::inner_loop::adjust_reserve_to_valuation_date;

    let issue = NaiveDate::from_ymd_opt(2023, 8, 14).unwrap();
    let monthly_rate = (1.0_f64 + 0.0425).powf(1.0 / 12.0) - 1.0;

    // t=0 (alm_month 0): no adjustment — the snapshot is the real
    // as-of-extract-date value. Golden m0 = 91 (CSV floor = AV 100 − 9% SC).
    assert_eq!(
        adjust_reserve_to_valuation_date(91.0, monthly_rate, 0.0),
        91.0
    );

    // Marched month (alm_month 1): valuation 2/1; next monthiversary on/after
    // is the 18th (2/14). Offset is positive (snap ahead) → discount back.
    let valuation = NaiveDate::from_ymd_opt(2025, 2, 1).unwrap();
    let snap_idx = next_monthiversary_index(issue, valuation);
    assert_eq!(
        snap_idx, 18,
        "next monthiversary on/after 2/1 is the 18th (2/14)"
    );
    let frac = fractional_month_offset(issue, snap_idx, valuation);
    assert!(
        (frac - (13.0 / 28.0)).abs() < 1e-12,
        "snap ahead 13 days into Feb"
    );

    // Golden m1 raw 273.6633 → discounted back to 273.2226 (matches the engine).
    let reported = adjust_reserve_to_valuation_date(273.6633, monthly_rate, frac);
    assert!(
        (reported - 273.2226).abs() < 1e-3,
        "discount-back: {reported}"
    );
    assert!(
        reported < 273.6633,
        "discount-back must reduce the raw value"
    );
}

// ====================================================================
// monthiversary / next_monthiversary_index (alm-time-zero P3a, T-310)
// ====================================================================

#[test]
fn monthiversary_keeps_issue_day() {
    let issue = NaiveDate::from_ymd_opt(2023, 8, 14).unwrap();
    assert_eq!(monthiversary(issue, 0), issue);
    assert_eq!(
        monthiversary(issue, 17),
        NaiveDate::from_ymd_opt(2025, 1, 14).unwrap()
    );
}

#[test]
fn monthiversary_february_clamps_to_28_ignoring_leap() {
    // Issue on the 31st: the February monthiversary must be the 28th, even
    // in a leap year (DEC-8 — leap year ignored). 2024 is a leap year.
    let issue = NaiveDate::from_ymd_opt(2023, 1, 31).unwrap();
    // +1 month = Feb 2023 (non-leap) → 28th.
    assert_eq!(
        monthiversary(issue, 1),
        NaiveDate::from_ymd_opt(2023, 2, 28).unwrap()
    );
    // +13 months = Feb 2024 (leap) → still 28th, not 29th.
    assert_eq!(
        monthiversary(issue, 13),
        NaiveDate::from_ymd_opt(2024, 2, 28).unwrap()
    );
    // Non-February over-long days still clamp to month-end (Apr → 30th).
    assert_eq!(
        monthiversary(issue, 3),
        NaiveDate::from_ymd_opt(2023, 4, 30).unwrap()
    );
}

#[test]
fn next_monthiversary_index_inforce_golden() {
    // Issue 2023-08-14, valuation 2025-01-01: the next monthiversary on/after
    // the valuation date is 2025-01-14 = index 17.
    let issue = NaiveDate::from_ymd_opt(2023, 8, 14).unwrap();
    let valuation = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
    let idx = next_monthiversary_index(issue, valuation);
    assert_eq!(idx, 17);
    assert_eq!(
        monthiversary(issue, idx),
        NaiveDate::from_ymd_opt(2025, 1, 14).unwrap()
    );
    // The snap is ahead → fractional offset is positive (discount back).
    assert!(fractional_month_offset(issue, idx, valuation) > 0.0);
}

#[test]
fn next_monthiversary_index_on_boundary_is_that_index_zero_offset() {
    // Valuation exactly on a monthiversary → that index, zero fractional.
    let issue = NaiveDate::from_ymd_opt(2023, 8, 14).unwrap();
    let on_boundary = NaiveDate::from_ymd_opt(2025, 1, 14).unwrap(); // index 17
    let idx = next_monthiversary_index(issue, on_boundary);
    assert_eq!(idx, 17);
    assert_eq!(fractional_month_offset(issue, idx, on_boundary), 0.0);
}

#[test]
fn next_monthiversary_index_new_business_is_zero() {
    // New business: issue == valuation → the boundary at the valuation date
    // is index 0 (the issue date itself).
    let issue = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
    assert_eq!(next_monthiversary_index(issue, issue), 0);
}

// ====================================================================
// validate_alm_run tests
// ====================================================================

#[expect(clippy::type_complexity)] // test helper returning a bundle of projection inputs
fn valid_validation_inputs(
    product_key: &str,
) -> (
    Vec<BlockState>,
    AlmRunConfig,
    HashMap<String, Box<dyn AssetModel>>,
    HashMap<String, Box<dyn CreditedRateStrategy>>,
    HashMap<String, Arc<BlockProduct>>,
) {
    let blocks = vec![test_block("block_0", product_key, 3)];
    let econ = EconomicScenario {
        months: (0..12)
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
        projection_months: 12,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut products = HashMap::new();
    products.insert(
        product_key.to_string(),
        Arc::new(BlockProduct::from(test_product(product_key))),
    );
    (blocks, config, asset_models, strategies, products)
}

#[test]
fn validate_valid_inputs() {
    let mortality = test_mortality();
    let pk = "UL_VAL_OK";
    let (blocks, config, asset_models, strategies, products) = valid_validation_inputs(pk);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(pk.to_string(), assumptions);

    let result = validate_alm_run(
        &blocks,
        &config,
        &asset_models,
        &strategies,
        &products,
        &assumptions_by_product,
        None,
        None,
    );
    assert!(
        result.is_ok(),
        "Valid inputs should pass: {:?}",
        result.err()
    );
    let v = result.unwrap();
    assert_eq!(v.total_inforce, 3);
    assert!(v.active_product_keys.contains(pk));
    assert!(!v.scenario_truncated);
    assert!(v.warnings.is_empty());
}

/// Acceptance 4 of `spec/generational-mortality-improvement`: a set with
/// an improvement scale on a policy with no issue year is refused at
/// setup, naming the scale and the policy.
#[test]
fn validate_refuses_improvement_scale_without_issue_year() {
    use actuarial_math::mortality::ImprovementScale;
    let scale = ImprovementScale::one_dimensional(
        "g2_like",
        2012,
        &(0..=120).map(|age| (age, 0.015)).collect::<Vec<_>>(),
    )
    .unwrap();
    let mortality = test_mortality().with_improvement(Arc::new(scale));
    let pk = "UL_VAL_GEN";
    let (mut blocks, config, asset_models, strategies, products) = valid_validation_inputs(pk);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut abp = HashMap::new();
    abp.insert(pk.to_string(), assumptions);

    // The test policies carry no issue year: refused, one error each.
    let result = validate_alm_run(
        &blocks,
        &config,
        &asset_models,
        &strategies,
        &products,
        &abp,
        None,
        None,
    );
    let errors = result.expect_err("a scale without an issue year is a setup error");
    assert_eq!(errors.len(), 3, "{errors:?}");
    let text = errors[0].to_string();
    assert!(text.contains("g2_like") && text.contains(pk), "{text}");

    // With the issue year set the same inputs pass.
    for block in &mut blocks {
        for entry in &mut block.policies {
            entry.state.issue_year = Some(2020);
        }
    }
    let result = validate_alm_run(
        &blocks,
        &config,
        &asset_models,
        &strategies,
        &products,
        &abp,
        None,
        None,
    );
    assert!(result.is_ok(), "{:?}", result.err());
}

/// A product maturing past the end of its mortality table is refused
/// before the first month (actuary, 2026-10-13). The test table runs
/// 100 policy years, so issue age 35 reaches 135 and no further.
#[test]
fn validate_refuses_maturity_past_the_mortality_table() {
    let mortality = test_mortality();
    let pk = "UL_VAL_PAST";
    let (blocks, config, asset_models, strategies, mut products) = valid_validation_inputs(pk);
    let mut abp = HashMap::new();
    abp.insert(pk.to_string(), FlexibleAssumptions::new(&mortality, 0.04));
    let validate = |products: &HashMap<String, Arc<BlockProduct>>| {
        validate_alm_run(
            &blocks,
            &config,
            &asset_models,
            &strategies,
            products,
            &abp,
            None,
            None,
        )
    };

    let at_end = test_product(pk).with_maturity_age(135);
    products.insert(pk.to_string(), Arc::new(BlockProduct::from(at_end)));
    assert!(validate(&products).is_ok());

    let past = test_product(pk).with_maturity_age(136);
    products.insert(pk.to_string(), Arc::new(BlockProduct::from(past)));
    let errors = validate(&products).expect_err("past the table is a setup error");
    assert_eq!(errors.len(), 1, "{errors:?}");
    let text = errors[0].to_string();
    assert!(
        text.contains(pk) && text.contains("outer") && text.contains("policy year 101"),
        "{text}"
    );
}

#[test]
fn validate_missing_asset_model() {
    let mortality = test_mortality();
    let pk = "UL_NO_AM";
    let (blocks, config, _asset_models, strategies, products) = valid_validation_inputs(pk);
    let empty_am: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut abp = HashMap::new();
    abp.insert(pk.to_string(), assumptions);

    let result = validate_alm_run(
        &blocks,
        &config,
        &empty_am,
        &strategies,
        &products,
        &abp,
        None,
        None,
    );
    assert!(result.is_err());
    let errors = result.unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, AlmValidationError::MissingAssetModel { .. }))
    );
}

#[test]
fn validate_missing_credited_rate_strategy() {
    let mortality = test_mortality();
    let pk = "UL_NO_CRS";
    let (blocks, config, asset_models, _strategies, products) = valid_validation_inputs(pk);
    let empty_strats: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut abp = HashMap::new();
    abp.insert(pk.to_string(), assumptions);

    let result = validate_alm_run(
        &blocks,
        &config,
        &asset_models,
        &empty_strats,
        &products,
        &abp,
        None,
        None,
    );
    assert!(result.is_err());
    let errors = result.unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, AlmValidationError::MissingCreditedRateStrategy { .. }))
    );
}

#[test]
fn validate_missing_product() {
    let mortality = test_mortality();
    let pk = "UL_NO_PROD";
    let (blocks, config, asset_models, strategies, _products) = valid_validation_inputs(pk);
    let empty_products: HashMap<String, Arc<BlockProduct>> = HashMap::new();
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut abp = HashMap::new();
    abp.insert(pk.to_string(), assumptions);

    let result = validate_alm_run(
        &blocks,
        &config,
        &asset_models,
        &strategies,
        &empty_products,
        &abp,
        None,
        None,
    );
    assert!(result.is_err());
    let errors = result.unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, AlmValidationError::MissingProduct { .. }))
    );
}

#[test]
fn validate_nan_seed_rate() {
    let mortality = test_mortality();
    let pk = "UL_NAN";
    let (blocks, mut config, asset_models, strategies, products) = valid_validation_inputs(pk);
    config.seed_credited_rate = f64::NAN;
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut abp = HashMap::new();
    abp.insert(pk.to_string(), assumptions);

    let result = validate_alm_run(
        &blocks,
        &config,
        &asset_models,
        &strategies,
        &products,
        &abp,
        None,
        None,
    );
    assert!(result.is_err());
    let errors = result.unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, AlmValidationError::InvalidSeedRate { .. }))
    );
}

#[test]
fn validate_short_scenario_warning() {
    let mortality = test_mortality();
    let pk = "UL_SHORT";
    let (blocks, mut config, asset_models, strategies, products) = valid_validation_inputs(pk);
    config.projection_months = 24; // scenario only has 12 months
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut abp = HashMap::new();
    abp.insert(pk.to_string(), assumptions);

    let result = validate_alm_run(
        &blocks,
        &config,
        &asset_models,
        &strategies,
        &products,
        &abp,
        None,
        None,
    );
    assert!(result.is_ok());
    let v = result.unwrap();
    assert!(v.scenario_truncated);
    assert!(
        v.warnings
            .iter()
            .any(|w| matches!(w, AlmValidationWarning::ScenarioShorterThanHorizon { .. }))
    );
}

#[test]
fn validate_missing_inner_loop_config_warning() {
    let mortality = test_mortality();
    let pk = "UL_NOILC";
    let (blocks, config, asset_models, strategies, products) = valid_validation_inputs(pk);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut abp = HashMap::new();
    abp.insert(pk.to_string(), assumptions);

    // Empty inner-loop configs (key exists but product key missing)
    let inner_configs: HashMap<String, InnerLoopConfig<'_>> = HashMap::new();

    let result = validate_alm_run(
        &blocks,
        &config,
        &asset_models,
        &strategies,
        &products,
        &abp,
        Some(&inner_configs),
        None,
    );
    assert!(result.is_ok());
    let v = result.unwrap();
    assert!(
        v.warnings
            .iter()
            .any(|w| matches!(w, AlmValidationWarning::MissingInnerLoopConfig { .. }))
    );
}

#[test]
fn run_with_missing_asset_model_returns_empty_results_no_panic() {
    let product_key = "UL_NOPANIC";
    let product = Arc::new(BlockProduct::from(test_product(product_key)));
    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product);

    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let mut blocks = vec![test_block("block_0", product_key, 3)];
    let econ = EconomicScenario {
        months: (0..12)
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
        projection_months: 12,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };

    // No asset models → validation should fail and return empty block_results
    let empty_am: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));

    let mortality = test_mortality();
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut abp = HashMap::new();
    abp.insert(product_key.to_string(), assumptions);

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &empty_am,
        &strategies,
        &abp,
        None,
        None,
    );

    // Should NOT panic, should return empty results with Critical diagnostics
    assert!(
        result.block_results.is_empty(),
        "Should have empty block results"
    );
    assert!(
        result.diagnostic_summary.critical_count > 0,
        "Should have critical diagnostics"
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| { d.category == crate::diagnostics::DiagnosticCategory::ValidationFailed })
    );
}

#[test]
fn run_with_valid_inputs_still_produces_correct_results() {
    // Regression: ensure validation doesn't break normal runs
    let mortality = test_mortality();
    let product_key = "UL_REGR";
    let product = Arc::new(BlockProduct::from(test_product(product_key)));
    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product);

    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let mut blocks = vec![test_block("block_0", product_key, 5)];
    let econ = EconomicScenario {
        months: (0..12)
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
        projection_months: 12,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut abp = HashMap::new();
    abp.insert(product_key.to_string(), assumptions);

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &abp,
        None,
        None,
    );

    assert_eq!(result.block_results.len(), 1);
    let block_results = &result.block_results["block_0"];
    // 12 marched months + the t=0 inception opening (alm-time-zero / H1).
    assert_eq!(block_results.len(), 13);
    assert!(result.diagnostic_summary.critical_count == 0);
    assert!(result.diagnostic_summary.error_count == 0);
}

/// reinvest-scenario-yields R3 integration gate (T-1.7, NFR-002):
/// drives the full ALM monthly loop with a moving public-credit series —
/// spliced purchase spreads move against the per-run baseline, the
/// purchase-time PHNY event drains into AlmRunResult.diagnostics exactly
/// once (first-crossing dedup + month-end drain clears the portfolio
/// vec), and a beta-0 twin is splice-free with no PHNY diagnostics.
#[test]
fn spliced_purchases_and_phny_drain_through_alm_run() {
    fn class_model(beta: f64) -> Box<dyn AssetModel> {
        let mut classes = std::collections::BTreeMap::new();
        classes.insert(
            "hot_private".to_string(),
            AssetClassSpec {
                rating: "3".to_string(),
                entry_spreads: vec![TenorSpread {
                    tenor_months: 60,
                    spread: 0.02,
                }],
                p_default: 0.0,
                recovery: 0.0,
                investment_expense: 0.0,
                equity_like: false,
                liquidity_tier: LiquidityTier::Restricted,
                spread_beta: beta,
                spread_floor: None,
                spread_cap: None,
                structure: CashFlowStructure::Bullet,
                pik: None,
            },
        );
        Box::new(
            BondPortfolioAssetModel::new()
                .with_strategy(ReinvestmentStrategy {
                    cash_target: CashTargetMethod::Fixed(0.0),
                    allocation: vec![AllocationBucket {
                        tenor_months: 60,
                        weight: 1.0,
                        label: None,
                        class: Some("hot_private".to_string()),
                    }],
                    purchase_rating: "1".to_string(),
                    purchase_asset_class: "Corporate".to_string(),
                    minimum_cash: 0.0,
                })
                .with_asset_classes(classes),
        )
    }

    fn run_once(beta: f64, base_spread: f64) -> (AlmRunResult, Vec<BlockState>) {
        let mortality = test_mortality();
        let product_key = "UL_R3";
        let product = Arc::new(BlockProduct::from(test_product(product_key)));
        let mut products = HashMap::new();
        products.insert(product_key.to_string(), product);
        let orchestrator =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

        let mut block = test_block("block_0", product_key, 2);
        block.asset_portfolio.cash = 100_000.0;
        let mut blocks = vec![block];

        // Public-credit series: flat for two months, then +0.02 wider.
        // delta at months 2..4 = 0.02 → spliced = 0.02 + beta × 0.02.
        let curve_nodes = vec![(3u32, 0.03), (60u32, 0.035), (120u32, 0.04)];
        let econ = EconomicScenario {
            months: (0..4)
                .map(|m| MonthlyEconomicData {
                    month: m,
                    risk_free_rate: 0.035,
                    credit_spread: if m < 2 {
                        base_spread
                    } else {
                        base_spread + 0.02
                    },
                    yield_curve: Some(YieldCurve::new(curve_nodes.clone())),
                    factor_values: None,
                    derived: Vec::new(),
                    equity_return: None,
                })
                .collect(),
        };
        let config = AlmRunConfig {
            projection_months: 4,
            seed_credited_rate: 0.04,
            economic_scenario: econ,
            projection_start_date: TEST_START_DATE(),
        };

        // Both maps are keyed by block_id at lookup time (step month).
        let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        asset_models.insert("block_0".to_string(), class_model(beta));
        let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
        strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
        let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
        let mut abp = HashMap::new();
        abp.insert(product_key.to_string(), assumptions);

        let result = orchestrator.run(
            &mut blocks,
            &config,
            &asset_models,
            &strategies,
            &abp,
            None,
            None,
        );
        (result, blocks)
    }

    // Beta 1.0: spliced net spread at months 2+ = 0.04 > 3% ⇒ PHNY.
    let (result, blocks) = run_once(1.0, 0.01);
    let phny: Vec<_> = result
        .diagnostics
        .iter()
        .filter(|d| d.category == crate::diagnostics::DiagnosticCategory::PhnyReviewThreshold)
        .collect();
    assert_eq!(
        phny.len(),
        1,
        "exactly one drained first-crossing PHNY diagnostic expected: {phny:?}"
    );
    assert!(phny[0].message.contains("hot_private@60mo"));
    assert!(phny[0].message.contains("net_spread 4% > 3%"));

    let portfolio = &blocks[0].asset_portfolio;
    assert_eq!(portfolio.spread_baseline, Some(0.01));
    assert_eq!(
        portfolio.phny_events.len(),
        1,
        "the event vec is the first-crossing dedup memory (one per class × tenor)"
    );
    // Month 0 is the no-asset t=0 inception (alm-time-zero); the first marched
    // month (1) is where premium cash first reinvests.
    let early = portfolio
        .bonds
        .iter()
        .find(|b| b.purchase_month == 1)
        .expect("month-1 purchase (first marched month)");
    assert!((early.purchase_spread - 0.02).abs() < 1e-12);
    let late = portfolio
        .bonds
        .iter()
        .find(|b| b.purchase_month >= 2)
        .expect("post-widening purchase (coupon cash reinvests monthly)");
    assert!((late.purchase_spread - 0.04).abs() < 1e-12);

    // Per-run baseline: a run whose series STARTS at 0.03 splices against
    // its own S_0 — same +0.02 widening, same spliced spread.
    let (_r2, blocks2) = run_once(1.0, 0.03);
    assert_eq!(blocks2[0].asset_portfolio.spread_baseline, Some(0.03));
    let late2 = blocks2[0]
        .asset_portfolio
        .bonds
        .iter()
        .find(|b| b.purchase_month >= 2)
        .unwrap();
    assert!((late2.purchase_spread - 0.04).abs() < 1e-12);

    // Beta-0 twin: splice-free, no PHNY.
    let (r0, blocks0) = run_once(0.0, 0.01);
    assert!(
        r0.diagnostics
            .iter()
            .all(|d| d.category != crate::diagnostics::DiagnosticCategory::PhnyReviewThreshold)
    );
    assert!(
        blocks0[0]
            .asset_portfolio
            .bonds
            .iter()
            .all(|b| (b.purchase_spread - 0.02).abs() < 1e-12)
    );
}

/// reinvest-cash-flow-structures R4 integration gate (T-1.8, NFR-002):
/// floating coupons step with the short rate, PIK grows the original
/// holding's par vs its cash-pay twin, and amortizing classes populate
/// portfolio.mbs, amortize, and write off CDR defaults — all through the
/// full ALM monthly loop.
#[test]
fn cash_flow_structures_through_alm_run() {
    fn spec_with(structure: CashFlowStructure, pik: Option<PikConfig>) -> AssetClassSpec {
        AssetClassSpec {
            rating: "3".to_string(),
            entry_spreads: vec![TenorSpread {
                tenor_months: 60,
                spread: 0.02,
            }],
            p_default: 0.02,
            recovery: 0.55,
            investment_expense: 0.0,
            equity_like: false,
            liquidity_tier: LiquidityTier::Restricted,
            spread_beta: 0.0,
            spread_floor: None,
            spread_cap: None,
            structure,
            pik,
        }
    }

    fn run_once(structure: CashFlowStructure, pik: Option<PikConfig>) -> Vec<BlockState> {
        let mortality = test_mortality();
        let product_key = "UL_R4";
        let product = Arc::new(BlockProduct::from(test_product(product_key)));
        let mut products = HashMap::new();
        products.insert(product_key.to_string(), product);
        let orchestrator =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

        let mut block = test_block("block_0", product_key, 2);
        block.asset_portfolio.cash = 100_000.0;
        let mut blocks = vec![block];

        let mut classes = std::collections::BTreeMap::new();
        classes.insert("pc".to_string(), spec_with(structure, pik));
        let model: Box<dyn AssetModel> = Box::new(
            BondPortfolioAssetModel::new()
                .with_strategy(ReinvestmentStrategy {
                    cash_target: CashTargetMethod::Fixed(0.0),
                    allocation: vec![AllocationBucket {
                        tenor_months: 60,
                        weight: 1.0,
                        label: None,
                        class: Some("pc".to_string()),
                    }],
                    purchase_rating: "1".to_string(),
                    purchase_asset_class: "Corporate".to_string(),
                    minimum_cash: 0.0,
                })
                .with_asset_classes(classes),
        );

        let curve_nodes = vec![(3u32, 0.03), (60u32, 0.035), (120u32, 0.04)];
        let econ = EconomicScenario {
            // Short rate steps 0.03 → 0.05 at month 2.
            months: (0..4)
                .map(|m| MonthlyEconomicData {
                    month: m,
                    risk_free_rate: if m < 2 { 0.03 } else { 0.05 },
                    credit_spread: 0.01,
                    yield_curve: Some(YieldCurve::new(curve_nodes.clone())),
                    factor_values: None,
                    derived: Vec::new(),
                    equity_return: None,
                })
                .collect(),
        };
        let config = AlmRunConfig {
            projection_months: 4,
            seed_credited_rate: 0.04,
            economic_scenario: econ,
            projection_start_date: TEST_START_DATE(),
        };

        let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        asset_models.insert("block_0".to_string(), model);
        let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
        strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
        let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
        let mut abp = HashMap::new();
        abp.insert(product_key.to_string(), assumptions);

        orchestrator.run(
            &mut blocks,
            &config,
            &asset_models,
            &strategies,
            &abp,
            None,
            None,
        );
        blocks
    }

    // Floating (reset monthly): the month-0 holding's coupon tracks the
    // stepped short rate: 0.05 + 0.02 margin at the end.
    let blocks = run_once(
        CashFlowStructure::Floating {
            reset_interval_months: 1,
        },
        None,
    );
    let float0 = blocks[0]
        .asset_portfolio
        .bonds
        .iter()
        .find(|b| b.purchase_month == 1)
        .expect("month-1 floating purchase (month 0 is the t=0 inception)");
    assert!(
        (float0.coupon_rate - (0.05 + 0.02)).abs() < 1e-12,
        "floating coupon must track the short rate: got {}",
        float0.coupon_rate
    );

    // PIK (always-on, full coupon): the month-0 holding's par grows vs
    // its cash-pay bullet twin's.
    let pik_blocks = run_once(
        CashFlowStructure::Bullet,
        Some(PikConfig {
            fraction: 1.0,
            rate_trigger: None,
        }),
    );
    let bullet_blocks = run_once(CashFlowStructure::Bullet, None);
    let par0 = |blocks: &Vec<BlockState>| {
        blocks[0]
            .asset_portfolio
            .bonds
            .iter()
            .find(|b| b.purchase_month == 1)
            .map(|b| b.par_value)
            .expect("month-1 purchase (month 0 is the t=0 inception)")
    };
    assert!(
        par0(&pik_blocks) > par0(&bullet_blocks),
        "PIK capitalization must grow the original holding's par"
    );

    // Amortizing: MBS populated, amortized, defaults written off.
    let amort_blocks = run_once(
        CashFlowStructure::Amortizing {
            prepayment: PrepaymentModel::default(),
            ramp_months: None,
            recovery_lag_months: None,
            max_cdr: None,
        },
        None,
    );
    let mbs = &amort_blocks[0].asset_portfolio.mbs;
    assert!(!mbs.is_empty(), "amortizing class must populate mbs");
    let m0 = mbs
        .iter()
        .find(|m| m.purchase_month == 1)
        .expect("month-1 amortizing purchase (month 0 is the t=0 inception)");
    assert!(
        m0.current_balance < m0.original_balance,
        "must amortize: {} vs {}",
        m0.current_balance,
        m0.original_balance
    );
    assert!(
        m0.cumulative_default_pct > 0.0,
        "AG 53-derived CDR must produce defaults"
    );
    assert!(
        amort_blocks[0].asset_portfolio.bonds.is_empty(),
        "amortizing class routes everything to mbs"
    );
}

/// reinvest-liquidation R5 integration gate (T-1.6, NFR-002): a
/// premium-less block bleeding death claims with zero-coupon bonds
/// forces monthly MV sales — realized losses land on
/// MonthlyBlockResult.realized_gains, ForcedSale diagnostics drain,
/// and the stress-unsellable holding survives every sale.
#[test]
fn forced_sales_through_alm_run() {
    let mortality = test_mortality();
    let product_key = "UL_R5";
    let product = Arc::new(BlockProduct::from(test_product(product_key)));
    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product);
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let mut block = test_block("block_0", product_key, 2);
    // Premium-less policies: monthly death claims drive negative net CF.
    for p in &mut block.policies {
        p.overrides.annual_premium = 0.0;
    }
    block.asset_portfolio.cash = 0.0;
    // Zero-coupon bonds: no coupon income, deep-discount MV.
    let mk = |id: &str, par: f64, tenor: u32, class: &str| {
        let mut b = BondHolding {
            holding_id: id.to_string(),
            par_value: par,
            coupon_rate: 0.0,
            remaining_months: tenor,
            purchase_yield: 0.0,
            rating: "3".to_string(),
            asset_class: class.to_string(),
            purchase_spread: 0.0,
            purchase_month: 0,
            default_charge: 0.0,
            expense_charge: 0.0,
            reset_interval_months: None,
            pik_fraction: 0.0,
            pik_rate_trigger: None,
        };
        b.par_value = par;
        b
    };
    block.asset_portfolio.bonds = vec![
        mk("SELLABLE", 50_000.0, 24, "liquid_pc"),
        mk("FROZEN", 50_000.0, 60, "frozen_pc"),
    ];
    block.asset_portfolio.book_value = 100_000.0;
    let mut blocks = vec![block];

    let mut classes = std::collections::BTreeMap::new();
    for (name, tier) in [
        ("liquid_pc", LiquidityTier::Liquid),
        ("frozen_pc", LiquidityTier::StressUnsellable),
    ] {
        classes.insert(
            name.to_string(),
            AssetClassSpec {
                rating: "3".to_string(),
                entry_spreads: vec![TenorSpread {
                    tenor_months: 60,
                    spread: 0.02,
                }],
                p_default: 0.0,
                recovery: 0.0,
                investment_expense: 0.0,
                equity_like: false,
                liquidity_tier: tier,
                spread_beta: 0.0,
                spread_floor: None,
                spread_cap: None,
                structure: CashFlowStructure::Bullet,
                pik: None,
            },
        );
    }
    let model: Box<dyn AssetModel> = Box::new(
        BondPortfolioAssetModel::new()
            .with_liquidation(LiquidationConfig::default())
            .with_asset_classes(classes),
    );

    let curve_nodes = vec![(3u32, 0.03), (60u32, 0.035), (120u32, 0.04)];
    let econ = EconomicScenario {
        months: (0..6)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.035,
                credit_spread: 0.01,
                yield_curve: Some(YieldCurve::new(curve_nodes.clone())),
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    };
    let config = AlmRunConfig {
        projection_months: 6,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), model);
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut abp = HashMap::new();
    abp.insert(product_key.to_string(), assumptions);

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &abp,
        None,
        None,
    );

    // MV sales happened: realized losses on the block-month surface…
    let monthly = &result.block_results["block_0"];
    let total_realized: f64 = monthly.iter().map(|r| r.realized_gains).sum();
    assert!(
        total_realized < 0.0,
        "zero-coupon forced sales must realize losses: {total_realized}"
    );
    // …ForcedSale diagnostics drained…
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.category == crate::diagnostics::DiagnosticCategory::ForcedSale),
        "expected ForcedSale diagnostics"
    );
    // …the audit record is retained on the portfolio…
    let portfolio = &blocks[0].asset_portfolio;
    assert!(!portfolio.sale_events.is_empty());
    assert!(
        portfolio
            .sale_events
            .iter()
            .all(|e| e.holding_id == "SELLABLE")
    );
    // …and the stress-unsellable holding survives untouched.
    assert!(
        portfolio
            .bonds
            .iter()
            .any(|b| b.holding_id == "FROZEN" && (b.par_value - 50_000.0).abs() < 1e-9)
    );
}

/// reinvest-dynamic-strategy R6 gate (T-1.5): a rate-level rule flips
/// the effective ladder exactly in threshold-crossing months (one
/// DynamicAllocationApplied diagnostic per change), and duration
/// targeting configured WITHOUT a best-estimate firing is bit-identical
/// to rules-only (the time-0 asset-duration proxy ⇒ no tilt).
#[test]
fn dynamic_allocation_through_alm_run() {
    fn run_once(with_duration_targeting: bool) -> (AlmRunResult, Vec<BlockState>) {
        let mortality = test_mortality();
        let product_key = "UL_R6";
        let product = Arc::new(BlockProduct::from(test_product(product_key)));
        let mut products = HashMap::new();
        products.insert(product_key.to_string(), product);
        let orchestrator =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

        let mut block = test_block("block_0", product_key, 2);
        block.asset_portfolio.cash = 100_000.0;
        let mut blocks = vec![block];

        let ladder = |tenor: u32| {
            vec![AllocationBucket {
                tenor_months: tenor,
                weight: 1.0,
                label: None,
                class: None,
            }]
        };
        let dynamic = DynamicStrategyConfig {
            rules: vec![AllocationRule {
                name: "rates_high".to_string(),
                when: Trigger {
                    metric: TriggerMetric::RateLevel,
                    op: TriggerOp::Gt,
                    threshold: 0.05,
                },
                allocation: ladder(24),
            }],
            duration_targeting: with_duration_targeting.then(|| DurationTargeting {
                statistic: Default::default(),
                band: 1.0,
                lengthen: ladder(360),
                shorten: ladder(12),
                stochastic: None,
            }),
            krd_immunization: None,
        };
        let model: Box<dyn AssetModel> = Box::new(
            BondPortfolioAssetModel::new()
                .with_strategy(ReinvestmentStrategy {
                    cash_target: CashTargetMethod::Fixed(0.0),
                    allocation: ladder(60),
                    purchase_rating: "1".to_string(),
                    purchase_asset_class: "Corporate".to_string(),
                    minimum_cash: 0.0,
                })
                .with_dynamic(dynamic),
        );

        let curve_nodes = vec![(12u32, 0.03), (60u32, 0.035), (120u32, 0.04)];
        // Rate path: low, low, HIGH, HIGH, low, low.
        let rates = [0.04, 0.04, 0.06, 0.06, 0.04, 0.04];
        let econ = EconomicScenario {
            months: rates
                .iter()
                .enumerate()
                .map(|(m, &r)| MonthlyEconomicData {
                    month: m as u32,
                    risk_free_rate: r,
                    credit_spread: 0.01,
                    yield_curve: Some(YieldCurve::new(curve_nodes.clone())),
                    factor_values: None,
                    derived: Vec::new(),
                    equity_return: None,
                })
                .collect(),
        };
        let config = AlmRunConfig {
            projection_months: 6,
            seed_credited_rate: 0.04,
            economic_scenario: econ,
            projection_start_date: TEST_START_DATE(),
        };

        let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        asset_models.insert("block_0".to_string(), model);
        let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
        strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
        let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
        let mut abp = HashMap::new();
        abp.insert(product_key.to_string(), assumptions);

        let result = orchestrator.run(
            &mut blocks,
            &config,
            &asset_models,
            &strategies,
            &abp,
            None,
            None,
        );
        (result, blocks)
    }

    let (result, blocks) = run_once(false);
    // Selection changes: month 0 (None→default), 2 (default→rule),
    // 4 (rule→default) — one diagnostic each.
    let changes: Vec<_> = result
        .diagnostics
        .iter()
        .filter(|d| d.category == crate::diagnostics::DiagnosticCategory::DynamicAllocationApplied)
        .collect();
    assert_eq!(changes.len(), 3, "{changes:?}");
    assert!(changes[1].message.contains("default → rule:rates_high"));
    assert!(changes[2].message.contains("rule:rates_high → default"));

    // Purchases prove the flip: months 2–3 bought the 24mo rule ladder,
    // low months bought 60mo.
    let bonds = &blocks[0].asset_portfolio.bonds;
    assert!(
        bonds
            .iter()
            .filter(|b| b.purchase_month == 2 || b.purchase_month == 3)
            .all(|b| b.remaining_months <= 24)
    );
    assert!(
        bonds
            .iter()
            .filter(|b| b.purchase_month == 0)
            .all(|b| b.remaining_months >= 55)
    );

    // Duration targeting configured but no best-estimate firing ⇒
    // liability_duration never set ⇒ bit-identical to rules-only
    // (REQ-522: the time-0 asset-duration proxy means no tilt).
    let (_, blocks_dt) = run_once(true);
    assert!(blocks_dt[0].asset_portfolio.liability_duration.is_none());
    let key = |bonds: &Vec<BondHolding>| -> Vec<(u32, u32, i64)> {
        let mut v: Vec<(u32, u32, i64)> = bonds
            .iter()
            .map(|b| {
                (
                    b.purchase_month,
                    b.remaining_months,
                    (b.par_value * 100.0).round() as i64,
                )
            })
            .collect();
        v.sort();
        v
    };
    assert_eq!(
        key(&blocks[0].asset_portfolio.bonds),
        key(&blocks_dt[0].asset_portfolio.bonds),
        "duration targeting without a firing must be inert"
    );
}

#[test]
fn run_with_diagnostics_captures_missing_inner_loop_config() {
    // Two product keys: UL_CONFIGURED has inner-loop config, UL_UNCONFIGURED does not.
    // Both products exist in the registry (so stepping works), but only one has
    // reserve config. Previously the missing config was silently skipped via `continue`;
    // now it should surface as a Warning diagnostic.
    let mortality = test_mortality();
    let configured_key = "UL_CONFIGURED";
    let unconfigured_key = "UL_UNCONFIGURED";
    let product_a = Arc::new(BlockProduct::from(test_product(configured_key)));
    let product_b = Arc::new(BlockProduct::from(test_product(unconfigured_key)));

    let mut products = HashMap::new();
    products.insert(configured_key.to_string(), product_a);
    products.insert(unconfigured_key.to_string(), product_b);

    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    // Block with mix of configured and unconfigured policies
    let mut block = test_block("block_0", configured_key, 2);
    // Add policies with the unconfigured product key
    for i in 0..2 {
        block.policies.push(PolicyStateEntry {
            policy_id: format!("UNCONF_{i}"),
            state: PolicyState::with_details(250.0, 250_000.0, 35),
            product_key: unconfigured_key.to_string(),
            product_id: unconfigured_key.to_string(),
            overrides: PolicyOverrides {
                face_amount: 250_000.0,
                annual_premium: 3_000.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            issue_date: TEST_START_DATE(),
            vul_returns: None,
            contract: ContractState::None,
        });
    }

    let mut blocks = vec![block];

    let econ = EconomicScenario {
        months: (0..3)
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
        projection_months: 3,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));

    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let reserve_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(60);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(configured_key.to_string(), assumptions.clone());
    assumptions_by_product.insert(unconfigured_key.to_string(), assumptions);

    // Only configure inner-loop for the configured key
    let inner_config = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "statutory".to_string(),
            assumptions: reserve_assumptions,
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::Monthly,
        stochastic: None,
    };
    let mut inner_loop_configs = HashMap::new();
    inner_loop_configs.insert(configured_key.to_string(), inner_config);
    // unconfigured_key intentionally NOT added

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

    // The run should complete without panicking
    assert_eq!(result.block_results.len(), 1);
    let block_results = &result.block_results["block_0"];
    // 3 marched months + the t=0 inception opening (alm-time-zero / H1).
    assert_eq!(block_results.len(), 4);

    // Diagnostics should capture MissingInnerLoopConfig warnings
    assert!(
        !result.diagnostics.is_empty(),
        "Should have captured diagnostics for missing inner-loop config"
    );
    assert!(
        result.diagnostic_summary.warning_count > 0,
        "Should have warning-level diagnostics"
    );

    let missing_config_count = result
        .diagnostics
        .iter()
        .filter(|d| d.category == crate::diagnostics::DiagnosticCategory::MissingInnerLoopConfig)
        .count();
    assert!(
        missing_config_count > 0,
        "Should have MissingInnerLoopConfig diagnostics"
    );

    // 2 unconfigured policies × (3 marched + 1 t=0 inception) months = 8 warnings
    // (the inception runs compute_block_reserves at month 0 too — alm-time-zero).
    assert_eq!(
        missing_config_count, 8,
        "Expected 8 MissingInnerLoopConfig warnings (2 policies × 4 months), got {}",
        missing_config_count,
    );

    // Configured policies should still have reserves
    for r in block_results {
        assert!(
            r.total_reserves.contains_key("statutory"),
            "Month {} should have statutory reserves from configured policies",
            r.month,
        );
    }
}

// ====================================================================
// Inner loop initializer integration tests
// ====================================================================

/// Helper to build a standard reserve test setup.
fn reserve_test_setup(
    product_key: &str,
) -> (MortalityAssumptionSet, HashMap<String, Arc<BlockProduct>>) {
    let mortality = test_mortality();
    let mut products = HashMap::new();
    products.insert(
        product_key.to_string(),
        Arc::new(BlockProduct::from(test_product(product_key))),
    );
    (mortality, products)
}

fn reserve_test_run(
    products: HashMap<String, Arc<BlockProduct>>,
    mortality: &MortalityAssumptionSet,
    product_key: &str,
    initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
    projection_months: u32,
) -> AlmRunResult {
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let mut blocks = vec![test_block("block_0", product_key, 3)];

    let econ = EconomicScenario {
        months: (0..projection_months)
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
        projection_months,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));

    let assumptions = FlexibleAssumptions::new(mortality, 0.04);
    let reserve_assumptions = FlexibleAssumptions::new(mortality, 0.04).with_max_months(120);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.to_string(), assumptions);

    let inner_config = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "statutory".to_string(),
            assumptions: reserve_assumptions,
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::Monthly,
        stochastic: None,
    };
    let mut inner_loop_configs = HashMap::new();
    inner_loop_configs.insert(product_key.to_string(), inner_config);

    orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_loop_configs),
        initializers,
    )
}

#[test]
fn pass_through_initializer_produces_identical_reserves() {
    let pk = "UL_INIT_PT";
    let (mortality, products) = reserve_test_setup(pk);

    // Run with None (no initializers)
    let result_none = reserve_test_run(products.clone(), &mortality, pk, None, 6);

    // Run with PassThroughInitializer registered for "statutory"
    let mut initializers: HashMap<String, Box<dyn InnerLoopInitializer>> = HashMap::new();
    initializers.insert("statutory".to_string(), Box::new(PassThroughInitializer));
    let result_pt = reserve_test_run(products, &mortality, pk, Some(&initializers), 6);

    let res_none = &result_none.block_results["block_0"];
    let res_pt = &result_pt.block_results["block_0"];

    for (i, (rn, rp)) in res_none.iter().zip(res_pt.iter()).enumerate() {
        let stat_none = rn.total_reserves.get("statutory");
        let stat_pt = rp.total_reserves.get("statutory");
        assert_eq!(
            stat_none, stat_pt,
            "Month {}: reserves should be identical with PassThrough vs None",
            i
        );
    }
}

#[test]
fn discount_rate_override_changes_reserves() {
    let pk = "UL_INIT_DR";
    let (mortality, products) = reserve_test_setup(pk);

    // Run with no initializer
    let result_base = reserve_test_run(products.clone(), &mortality, pk, None, 6);

    // Run with a discount rate override (0.08 instead of 0.04)
    struct HighDiscountInitializer;
    impl InnerLoopInitializer for HighDiscountInitializer {
        fn initialize(&self, _ctx: &InnerLoopInitContext<'_>) -> ScalarOverrides {
            ScalarOverrides {
                discount_rate: Some(0.08),
                credited_rate_monthly: None,
            }
        }
    }

    let mut initializers: HashMap<String, Box<dyn InnerLoopInitializer>> = HashMap::new();
    initializers.insert("statutory".to_string(), Box::new(HighDiscountInitializer));
    let result_high = reserve_test_run(products, &mortality, pk, Some(&initializers), 6);

    let res_base = &result_base.block_results["block_0"];
    let res_high = &result_high.block_results["block_0"];

    // At least one month should have different reserves
    let any_differ = res_base.iter().zip(res_high.iter()).any(|(rb, rh)| {
        let base = rb.total_reserves.get("statutory").copied().unwrap_or(0.0);
        let high = rh.total_reserves.get("statutory").copied().unwrap_or(0.0);
        (base - high).abs() > 1e-6
    });
    assert!(
        any_differ,
        "Discount rate override should produce different reserves"
    );
}

#[test]
fn credited_rate_override_changes_reserves() {
    let pk = "UL_INIT_CR";
    // Use IncreasingB (DB = face + AV) so the inner-loop reserve
    // pv_benefits − pv_premiums is credited-rate-sensitive: higher CR → larger AV
    // → larger death benefit → larger pv_benefits.  With the default LevelA and no
    // lapses the death benefit equals face (a constant), making the reserve formula
    // credited-rate-inert through the inner loop; the only distinction between base
    // and high came from adjust_reserve_to_valuation_date, which correctly becomes
    // identity once the snap fix makes fractional_months = 0.0 for aligned dates.
    let mortality = test_mortality();
    let product = test_product(pk).with_db_option(DeathBenefitOption::IncreasingB);
    let mut products = HashMap::new();
    products.insert(pk.to_string(), Arc::new(BlockProduct::from(product)));

    let result_base = reserve_test_run(products.clone(), &mortality, pk, None, 6);

    struct HighCreditedRateInitializer;
    impl InnerLoopInitializer for HighCreditedRateInitializer {
        fn initialize(&self, _ctx: &InnerLoopInitContext<'_>) -> ScalarOverrides {
            ScalarOverrides {
                discount_rate: None,
                credited_rate_monthly: Some(0.01), // much higher than the 0.003274 default
            }
        }
    }

    let mut initializers: HashMap<String, Box<dyn InnerLoopInitializer>> = HashMap::new();
    initializers.insert(
        "statutory".to_string(),
        Box::new(HighCreditedRateInitializer),
    );
    let result_high = reserve_test_run(products, &mortality, pk, Some(&initializers), 6);

    let res_base = &result_base.block_results["block_0"];
    let res_high = &result_high.block_results["block_0"];

    let any_differ = res_base.iter().zip(res_high.iter()).any(|(rb, rh)| {
        let base = rb.total_reserves.get("statutory").copied().unwrap_or(0.0);
        let high = rh.total_reserves.get("statutory").copied().unwrap_or(0.0);
        (base - high).abs() > 1e-6
    });
    assert!(
        any_differ,
        "Credited rate override should produce different reserves"
    );
}

#[test]
fn initializer_receives_correct_context_values() {
    use std::sync::Mutex;

    #[derive(Debug, Clone)]
    struct CapturedContext {
        alm_month: u32,
        basis_name: String,
        current_credited_rate: f64,
        cash: f64,
    }

    struct CapturingInitializer {
        captures: Mutex<Vec<CapturedContext>>,
    }

    impl InnerLoopInitializer for CapturingInitializer {
        fn initialize(&self, ctx: &InnerLoopInitContext<'_>) -> ScalarOverrides {
            self.captures.lock().unwrap().push(CapturedContext {
                alm_month: ctx.alm_month,
                basis_name: ctx.basis_name.to_string(),
                current_credited_rate: ctx.current_credited_rate,
                cash: ctx.asset_portfolio.cash,
            });
            ScalarOverrides::NONE
        }
    }

    let pk = "UL_INIT_CTX";
    let (mortality, products) = reserve_test_setup(pk);

    let init = CapturingInitializer {
        captures: Mutex::new(Vec::new()),
    };

    // We can't move init into the HashMap and also read from it,
    // so we share it via Arc
    let init = std::sync::Arc::new(init);

    // Need to wrap in a newtype to implement InnerLoopInitializer
    struct ArcInit(std::sync::Arc<CapturingInitializer>);
    impl InnerLoopInitializer for ArcInit {
        fn initialize(&self, ctx: &InnerLoopInitContext<'_>) -> ScalarOverrides {
            self.0.initialize(ctx)
        }
    }

    let arc_clone = init.clone();
    let mut initializers: HashMap<String, Box<dyn InnerLoopInitializer>> = HashMap::new();
    initializers.insert("statutory".to_string(), Box::new(ArcInit(arc_clone)));

    let _result = reserve_test_run(products, &mortality, pk, Some(&initializers), 3);

    let captures = init.captures.lock().unwrap();

    // 1 hoisted call per (product_key, basis_name) × (3 marched + 1 t=0 inception)
    // months = 4 calls. `InnerLoopInitContext` carries no per-policy fields, so
    // hoisting eliminates redundant calls across the 3 policies in the cohort.
    assert_eq!(
        captures.len(),
        4,
        "Expected 4 hoisted initializer calls (1 product × 4 months), got {}",
        captures.len()
    );

    // All should have basis_name = "statutory"
    assert!(
        captures.iter().all(|c| c.basis_name == "statutory"),
        "All captures should have basis_name 'statutory'"
    );

    // alm_month should cover the t=0 inception (0) + 3 marched months (1,2,3)
    // — alm-time-zero / H1 (horizon preserved, inception added).
    let months: std::collections::HashSet<u32> = captures.iter().map(|c| c.alm_month).collect();
    assert_eq!(
        months,
        [0, 1, 2, 3]
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<u32>>()
    );

    // Month 0 should have seed credited rate = 0.04
    let month_0_captures: Vec<_> = captures.iter().filter(|c| c.alm_month == 0).collect();
    assert!(
        month_0_captures
            .iter()
            .all(|c| (c.current_credited_rate - 0.04).abs() < 1e-10),
        "Month 0 should have seed credited rate 0.04"
    );

    // Cash should be positive (initial portfolio has cash)
    assert!(
        captures.iter().all(|c| c.cash > 0.0),
        "Asset portfolio cash should be positive"
    );
}

#[test]
fn parallel_and_sequential_with_initializer_match() {
    let pk = "UL_INIT_PAR";
    let mortality = test_mortality();

    struct DoubleDiscountInitializer;
    impl InnerLoopInitializer for DoubleDiscountInitializer {
        fn initialize(&self, ctx: &InnerLoopInitContext<'_>) -> ScalarOverrides {
            ScalarOverrides {
                discount_rate: Some(ctx.original_discount_rate * 2.0),
                credited_rate_monthly: None,
            }
        }
    }

    let mut initializers: HashMap<String, Box<dyn InnerLoopInitializer>> = HashMap::new();
    initializers.insert("statutory".to_string(), Box::new(DoubleDiscountInitializer));

    // Sequential run
    let mut products = HashMap::new();
    products.insert(
        pk.to_string(),
        Arc::new(BlockProduct::from(test_product(pk))),
    );
    let seq_orchestrator =
        AlmOrchestrator::with_parallel_config(products.clone(), AlmParallelConfig::sequential());

    let mut blocks_seq = vec![test_block("block_0", pk, 100)];

    let econ = EconomicScenario {
        months: (0..6)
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
        projection_months: 6,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let reserve_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(120);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(pk.to_string(), assumptions);

    let inner_config_seq = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "statutory".to_string(),
            assumptions: reserve_assumptions.clone(),
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::Monthly,
        stochastic: None,
    };
    let mut inner_configs_seq = HashMap::new();
    inner_configs_seq.insert(pk.to_string(), inner_config_seq);

    let result_seq = seq_orchestrator.run(
        &mut blocks_seq,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_configs_seq),
        Some(&initializers),
    );

    // Parallel run (threshold=1 so all 100 policies go parallel)
    let par_config = AlmParallelConfig {
        block_parallel_threshold: usize::MAX,
        policy_parallel_threshold: 1,
    };
    let par_orchestrator = AlmOrchestrator::with_parallel_config(products, par_config);

    let mut blocks_par = vec![test_block("block_0", pk, 100)];

    let econ_par = EconomicScenario {
        months: (0..6)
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
    let config_par = AlmRunConfig {
        projection_months: 6,
        seed_credited_rate: 0.04,
        economic_scenario: econ_par,
        projection_start_date: TEST_START_DATE(),
    };

    let inner_config_par = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "statutory".to_string(),
            assumptions: reserve_assumptions,
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::Monthly,
        stochastic: None,
    };
    let mut inner_configs_par = HashMap::new();
    inner_configs_par.insert(pk.to_string(), inner_config_par);

    let result_par = par_orchestrator.run(
        &mut blocks_par,
        &config_par,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_configs_par),
        Some(&initializers),
    );

    let res_seq = &result_seq.block_results["block_0"];
    let res_par = &result_par.block_results["block_0"];

    for (i, (rs, rp)) in res_seq.iter().zip(res_par.iter()).enumerate() {
        let seq_reserve = rs.total_reserves.get("statutory").copied().unwrap_or(0.0);
        let par_reserve = rp.total_reserves.get("statutory").copied().unwrap_or(0.0);
        assert!(
            (seq_reserve - par_reserve).abs() < 1e-6,
            "Month {}: sequential={}, parallel={} — should match",
            i,
            seq_reserve,
            par_reserve
        );
    }
}

// ---- reserve-horizon-grading (PR-3a): grade_reserve helper ----------

use flexible_engine::reserve_grading::{GradeShape, LoadingForm};

fn graded_orch(basis: &str, m: u32, n: u32) -> AlmOrchestrator {
    let mut orch = AlmOrchestrator::new(HashMap::new());
    let mut cfgs = HashMap::new();
    cfgs.insert(
        basis.to_string(),
        GradeBasisConfig {
            m_months: m,
            n_months: n,
            form: LoadingForm::Additive,
            shape: GradeShape::Linear,
        },
    );
    orch.set_grade_configs(cfgs);
    orch
}

#[test]
fn grade_reserve_identity_when_no_config() {
    // Empty grade_configs ⇒ byte-identical: returns the stochastic reserve.
    let orch = AlmOrchestrator::new(HashMap::new());
    let r = orch.grade_reserve("statutory", "P1", 72, 360, 130.0, 100.0);
    assert!((r - 130.0).abs() < 1e-9);
}

#[test]
fn grade_reserve_zone1_captures_anchor_and_returns_stoch() {
    let orch = graded_orch("statutory", 60, 24);
    // alm_month 60 ≤ M ⇒ zone 1: returns R_stoch, captures the anchor.
    let r = orch.grade_reserve("statutory", "P1", 60, 360, 130.0, 100.0);
    assert!((r - 130.0).abs() < 1e-9);
    let state = orch.scenario_state();
    let anchors = state.grade_anchors.lock().unwrap();
    let a = anchors
        .get(&("P1".to_string(), "statutory".to_string()))
        .copied()
        .expect("anchor captured");
    assert!((a.r_stoch_at_m - 130.0).abs() < 1e-9);
    assert!((a.r_det_at_m - 100.0).abs() < 1e-9);
}

#[test]
fn grade_reserve_zone2_grades_toward_deterministic() {
    let orch = graded_orch("statutory", 60, 24);
    // Capture a distinct anchor at M=60 (R_stoch=130, R_det=100).
    orch.grade_reserve("statutory", "P1", 60, 360, 130.0, 100.0);
    // alm_month 72: grade_end = 84, frac = 12/24 = 0.5, additive loading =
    // 0.5 * (130 - 100) = 15 on the spine r_det(72) = 90 ⇒ 105.
    let r = orch.grade_reserve("statutory", "P1", 72, 360, 0.0, 90.0);
    assert!((r - 105.0).abs() < 1e-9, "graded reserve was {r}");
}

#[test]
fn grade_reserve_zone3_returns_deterministic_spine() {
    let orch = graded_orch("statutory", 60, 24);
    orch.grade_reserve("statutory", "P1", 60, 360, 130.0, 100.0);
    // alm_month 200 is past the grade end (84) ⇒ pure deterministic.
    let r = orch.grade_reserve("statutory", "P1", 200, 360, 0.0, 70.0);
    assert!((r - 70.0).abs() < 1e-9);
}

#[test]
fn grade_reserve_zone2_without_anchor_falls_back_to_det() {
    let orch = graded_orch("statutory", 60, 24);
    // No zone-1 firing happened ⇒ no anchor ⇒ fall back to the spine.
    let r = orch.grade_reserve("statutory", "P1", 72, 360, 0.0, 88.0);
    assert!((r - 88.0).abs() < 1e-9);
}

#[test]
fn grade_reserve_unconfigured_basis_is_identity() {
    // A basis not in grade_configs is untouched even when others are graded.
    let orch = graded_orch("statutory", 60, 24);
    let r = orch.grade_reserve("gaap", "P1", 72, 360, 130.0, 100.0);
    assert!((r - 130.0).abs() < 1e-9);
}

// ---- reserve-horizon-grading (PR-3b1): emit_reserve_components -------

fn breakdown_with_components(npr: f64, dr: f64, sr: f64) -> ReserveBreakdown {
    use std::collections::BTreeMap;
    let mut comps = BTreeMap::new();
    comps.insert(ReserveComponent::Npr, npr);
    comps.insert(ReserveComponent::Dr, dr);
    comps.insert(ReserveComponent::Sr, sr);
    let mut bd = ReserveBreakdown::identity(sr, sr);
    bd.reported_reserve_components = Some(comps);
    bd.reported_reserve = Some(npr.max(dr).max(sr));
    bd
}

#[test]
fn emit_reserve_components_fans_out_npr_dr_sr() {
    let bd = breakdown_with_components(100.0, 110.0, 130.0);
    let mut reserves = HashMap::new();
    // monthly_rate 0 + fractional 0 ⇒ no valuation-date adjustment; inforce 1.
    emit_reserve_components(&mut reserves, "vm20", Some(&bd), 0.0, 0.0, 1.0);
    assert!((reserves["vm20_npr"] - 100.0).abs() < 1e-9);
    assert!((reserves["vm20_dr"] - 110.0).abs() < 1e-9);
    assert!((reserves["vm20_sr"] - 130.0).abs() < 1e-9);
    // The helper does NOT emit the parent basis key — that stays the caller's
    // per-policy max (byte-identical), proving the components are additive.
    assert!(!reserves.contains_key("vm20"));
}

#[test]
fn emit_reserve_components_scales_by_inforce() {
    let bd = breakdown_with_components(0.0, 0.0, 200.0);
    let mut reserves = HashMap::new();
    emit_reserve_components(&mut reserves, "vm20", Some(&bd), 0.0, 0.0, 0.5);
    assert!((reserves["vm20_sr"] - 100.0).abs() < 1e-9);
}

#[test]
fn emit_reserve_components_noop_without_components() {
    // A non-MaxOf breakdown (no components) ⇒ nothing emitted ⇒ byte-identical.
    let bd = ReserveBreakdown::identity(100.0, 100.0);
    let mut reserves = HashMap::new();
    emit_reserve_components(&mut reserves, "statutory", Some(&bd), 0.0, 0.0, 1.0);
    assert!(reserves.is_empty());
    // None breakdown is also a no-op.
    emit_reserve_components(&mut reserves, "statutory", None, 0.0, 0.0, 1.0);
    assert!(reserves.is_empty());
}

// ---- audit-perf P3: the at-issue solve cache actually engages on the
// production statutory recipe and reuses across firings (not silently
// bypassed — a bypass would still be byte-identical but yield no speedup).

#[test]
fn at_issue_solve_cache_populates_and_reuses_across_firings() {
    use flexible_engine::DeathBenefitOption;
    use flexible_engine::valuation_method::ValuationMethodLibrary;

    // Fails rather than skips when the recipe is missing: it looked up the
    // retired `ul_crvm_basic` and returned early, passing vacuously.
    let lib =
        ValuationMethodLibrary::from_directory(std::path::Path::new("../data/valuation-methods"))
            .expect("library loads");
    let recipe = lib
        .get("ul_crvm_model_reg")
        .expect("the production statutory recipe")
        .as_recipe();
    assert!(recipe.cacheable_at_issue_solve().is_some());

    let mort = test_mortality();
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("CACHE_E2E", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let valuation = InnerLoopValuation {
        basis_name: "statutory".to_string(),
        assumptions: assumptions.clone(),
        reserve_fn: Arc::new(|_| 0.0),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe.clone()),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let orch = AlmOrchestrator::new(HashMap::new());
    let engine = orch.inner_loop_engine();

    // First firing — cache miss, builds + stores.
    let s1 = orch.at_issue_solve_injection(
        &engine, "PK", &product, &valuation, 100.0, 1, 100_000.0, None, false,
    );
    assert!(s1.is_some(), "cacheable recipe must yield a solve");
    assert_eq!(
        orch.caches.at_issue_solve_cache.read().unwrap().len(),
        1,
        "first firing must populate the cache"
    );

    // Second firing, same key — must be a hit returning the SAME Arc (no
    // rebuild), proving the cross-firing reuse this optimization exists for.
    let s2 = orch.at_issue_solve_injection(
        &engine, "PK", &product, &valuation, 100.0, 1, 100_000.0, None, false,
    );
    assert!(
        Arc::ptr_eq(s1.as_ref().unwrap(), s2.as_ref().unwrap()),
        "second firing must hit the cache (same Arc), not rebuild"
    );
    assert_eq!(
        orch.caches.at_issue_solve_cache.read().unwrap().len(),
        1,
        "a cache hit must not add an entry"
    );

    // A GMP-funded recipe ignores billed `gross_annual_premium` in its
    // solve, so a different premium shares the same cached Arc (Item 1A).
    let s3 = orch.at_issue_solve_injection(
        &engine, "PK", &product, &valuation, 200.0, 1, 100_000.0, None, false,
    );
    assert!(
        Arc::ptr_eq(&s1.unwrap(), &s3.unwrap()),
        "GMP-funded solve must share the cached Arc across differing gross premiums"
    );
    assert_eq!(
        orch.caches.at_issue_solve_cache.read().unwrap().len(),
        1,
        "differing premiums must not duplicate a GMP-funded cache entry"
    );

    // On a hybrid-funded recipe (#142 corridor guard), billed premium affects
    // the at-issue solve, so different premiums key distinct cache entries.
    let hybrid_recipe = lib
        .get("ul_crvm_no_deficiency")
        .expect("ul_crvm_no_deficiency is in the library")
        .as_recipe();
    assert!(!hybrid_recipe.at_issue_solve_ignores_gross_premium());
    let hybrid_val = InnerLoopValuation {
        basis_name: "hybrid".to_string(),
        recipe: Some(hybrid_recipe),
        ..valuation
    };
    let h1 = orch
        .at_issue_solve_injection(
            &engine,
            "PK",
            &product,
            &hybrid_val,
            100.0,
            1,
            100_000.0,
            None,
            false,
        )
        .unwrap();
    let h2 = orch
        .at_issue_solve_injection(
            &engine,
            "PK",
            &product,
            &hybrid_val,
            200.0,
            1,
            100_000.0,
            None,
            false,
        )
        .unwrap();
    assert!(!Arc::ptr_eq(&h1, &h2));
    assert_eq!(
        orch.caches.at_issue_solve_cache.read().unwrap().len(),
        3,
        "hybrid-funded solve must key distinct premiums separately"
    );
}

/// Policies of one life that differ only in face share one copy of the
/// per-unit commutation functions (on each basis, the alt-min one too)
/// and keep their own benefit amounts.
#[test]
fn solves_of_one_life_share_unit_commutation_and_keep_their_own_benefits() {
    use flexible_engine::valuation_method::ValuationMethodLibrary;

    let lib =
        ValuationMethodLibrary::from_directory(std::path::Path::new("../data/valuation-methods"))
            .expect("library loads");
    let recipe = lib
        .get("ul_crvm_model_reg")
        .expect("ul_crvm_model_reg is in the library")
        .as_recipe();
    assert!(recipe.cacheable_at_issue_solve().is_some());

    let mort = test_mortality();
    let valuation = InnerLoopValuation {
        basis_name: "statutory".to_string(),
        assumptions: FlexibleAssumptions::new(&mort, 0.04).with_max_months(360),
        reserve_fn: Arc::new(|_| 0.0),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe.clone()),
        prescribed_assumptions: None,
        alt_min_assumptions: Some(FlexibleAssumptions::new(&mort, 0.03).with_max_months(360)),
        scenario_registry: None,
    };
    let product = UniversalLifeProduct::new("UNIT_SHARE", 35, 100_000.0, 1200.0);
    let orch = AlmOrchestrator::new(HashMap::new());
    let engine = orch.inner_loop_engine();

    let small = orch
        .at_issue_solve_injection(
            &engine, "PK", &product, &valuation, 100.0, 1, 100_000.0, None, false,
        )
        .expect("solve");
    let large = orch
        .at_issue_solve_injection(
            &engine, "PK", &product, &valuation, 250.0, 1, 250_000.0, None, false,
        )
        .expect("solve");
    assert_eq!(orch.caches.at_issue_solve_cache.read().unwrap().len(), 2);
    assert_eq!(
        orch.caches.unit_commutation_cache.lock().unwrap().len(),
        2,
        "one shared copy per basis: the primary and the alt-min"
    );

    let comm = |s: &AtIssueSolve| s.commutation.clone().expect("commutation");
    let alt = |s: &AtIssueSolve| comm(s.alt_min.as_deref().expect("alt-min solve"));
    let (small_p, large_p) = (comm(&small), comm(&large));
    let (small_a, large_a) = (alt(&small), alt(&large));
    assert!(Arc::ptr_eq(&small_p.unit, &large_p.unit));
    assert!(Arc::ptr_eq(&small_a.unit, &large_a.unit));
    assert!(!Arc::ptr_eq(&small_p.unit, &small_a.unit));
    assert_ne!(
        small_p.guaranteed_db_at_issue, large_p.guaranteed_db_at_issue,
        "each policy keeps its own death benefits"
    );
    assert_ne!(small_p.pv_db_suffix, large_p.pv_db_suffix);
}

/// The GMP is solved at the policy's premium mode, so the solve cache must
/// key on it: an annual 1,200 and a monthly 100 × 12 share face and gross
/// annual premium but not a GMP. Before the mode was in the key the second
/// policy was served the first one's solve.
#[test]
fn at_issue_solve_cache_keys_on_the_premium_mode() {
    use flexible_engine::DeathBenefitOption;
    use flexible_engine::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib = ValuationMethodLibrary::from_directory(lib_path).expect("library loads");
    let recipe = lib
        .get("ul_crvm_model_reg")
        .expect("the production statutory recipe")
        .as_recipe();
    let mort = test_mortality();
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("CACHE_MODE", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let valuation = InnerLoopValuation {
        basis_name: "statutory".to_string(),
        assumptions: assumptions.clone(),
        reserve_fn: Arc::new(|_| 0.0),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let orch = AlmOrchestrator::new(HashMap::new());
    let engine = orch.inner_loop_engine();
    let solve = |per_payment: f64, interval: u32| {
        orch.at_issue_solve_injection(
            &engine,
            "PK",
            &product,
            &valuation,
            per_payment,
            interval,
            100_000.0,
            None,
            false,
        )
        .expect("a GMP-funded recipe yields a solve")
    };
    let annual = solve(1200.0, 12);
    let monthly = solve(100.0, 1);
    assert_eq!(orch.caches.at_issue_solve_cache.read().unwrap().len(), 2);
    let (a, m) = (annual.gmp.as_ref().unwrap(), monthly.gmp.as_ref().unwrap());
    assert_eq!((a.premium_mode, m.premium_mode), (1, 12));
    assert_ne!(a.gmp_annualized.to_bits(), m.gmp_annualized.to_bits());
}

#[test]
fn vm20_npr_solve_caches_and_matches_uncached_across_firings() {
    use flexible_engine::DeathBenefitOption;
    use flexible_engine::valuation_method::ValuationMethodLibrary;

    let lib =
        ValuationMethodLibrary::from_directory(std::path::Path::new("../data/valuation-methods"))
            .expect("library loads");
    let recipe = lib
        .get("vm20_deterministic_reserve")
        .expect("vm20_deterministic_reserve is in the library")
        .as_recipe();
    assert!(recipe.has_npr_floor());
    assert!(!recipe.at_issue_solve_ignores_gross_premium());

    let mort = test_mortality();
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let prescribed = FlexibleAssumptions::new(&mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("VM20_NPR_CACHE", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let valuation = InnerLoopValuation {
        basis_name: "vm20_dr".to_string(),
        assumptions,
        reserve_fn: Arc::new(|_| 0.0),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe),
        prescribed_assumptions: Some(prescribed),
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let orch = AlmOrchestrator::new(HashMap::new());
    let engine = orch.inner_loop_engine();

    let s1 = orch
        .at_issue_solve_injection(
            &engine, "PK", &product, &valuation, 100.0, 1, 100_000.0, None, false,
        )
        .expect("VM-20 NPR recipe populates at-issue cache");
    assert!(s1.npr.is_some());
    assert!(s1.alpha_beta.is_none() && s1.commutation.is_none());
    assert_eq!(orch.caches.at_issue_solve_cache.read().unwrap().len(), 1);

    let s2 = orch
        .at_issue_solve_injection(
            &engine, "PK", &product, &valuation, 100.0, 1, 100_000.0, None, false,
        )
        .expect("second firing hits cache");
    assert!(Arc::ptr_eq(&s1, &s2));
    assert_eq!(orch.caches.at_issue_solve_cache.read().unwrap().len(), 1);

    // Different face shares UnitCommutation under UnitCommutationKind::Npr.
    let large = orch
        .at_issue_solve_injection(
            &engine, "PK", &product, &valuation, 250.0, 1, 250_000.0, None, false,
        )
        .expect("different face populates second entry");
    assert_eq!(orch.caches.at_issue_solve_cache.read().unwrap().len(), 2);
    assert_eq!(orch.caches.unit_commutation_cache.lock().unwrap().len(), 1);
    assert!(Arc::ptr_eq(
        &s1.npr.as_ref().unwrap().commutation.unit,
        &large.npr.as_ref().unwrap().commutation.unit
    ));

    // Cached NPR reserve equals uncached compute_npr bit-for-bit at every firing month.
    for vm in [1u32, 13, 61, 121] {
        let mut state = PolicyState::from_ul_product(&product, 1200.0);
        state.policy_month = vm;
        state.attained_age_months = product.issue_age * 12 + (vm - 1);
        let uncached = engine
            .project_inner_loop_with_face_amount_recipe_aware(
                &state, &product, &valuation, 100.0, 1, 100_000.0, None,
            )
            .unwrap();
        let cached = engine
            .project_inner_loop_with_face_amount_recipe_aware(
                &state,
                &product,
                &valuation,
                100.0,
                1,
                100_000.0,
                Some(&s1),
            )
            .unwrap();
        assert_eq!(
            cached.reserve.to_bits(),
            uncached.reserve.to_bits(),
            "month {vm}: cached VM-20 NPR reserve must be bit-identical to uncached"
        );
    }
}

// ---- reserve-horizon-grading (end-to-end): graded_recipe_reserve over a
// real gradeable VM-20 MaxOf recipe, proving the tail skips the SR fan-out.

#[test]
fn graded_recipe_reserve_e2e_tail_skips_fanout() {
    use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};
    use flexible_engine::DeathBenefitOption;
    use flexible_engine::reserve_grading::{GradeShape, LoadingForm};
    use flexible_engine::scenario_registry::ScenarioRegistry;
    use flexible_engine::valuation_method::ValuationMethodLibrary;

    // Production VM-20 MaxOf recipe lives in the workspace library.
    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib = ValuationMethodLibrary::from_directory(lib_path).expect("library loads");
    let recipe = lib
        .get("vm20_reported_max_npr_dr_sr")
        .expect("vm20_reported_max_npr_dr_sr in the library")
        .as_recipe();
    assert!(recipe.is_gradeable(), "vm20 MaxOf recipe must be gradeable");
    let set_name = recipe
        .requires_scenario_set_fanout()
        .expect("VM-20 SR fans out over a scenario set")
        .to_string();

    // 16-scenario registry with differentiated first-month rates.
    let mut registry = ScenarioRegistry::new();
    let scenarios: Vec<GeneratedScenario> = (1..=16)
        .map(|i| GeneratedScenario {
            scenario_index: i - 1,
            months: vec![GeneratedMonth {
                month: 0,
                risk_free_rate: 0.025 + 0.002 * (i as f64),
                credit_spread: 0.01,
                yield_curve: vec![(12, 0.04)],
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.0; 3],
                derived: Vec::new(),
            }],
        })
        .collect();
    registry
        .register_generated_set(&set_name, scenarios)
        .unwrap();

    let mort = test_mortality();
    let prescribed_mort = test_mortality();
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let prescribed = FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("VM20_E2E", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let val_reg = InnerLoopValuation {
        basis_name: "vm20".to_string(),
        assumptions: assumptions.clone(),
        reserve_fn: Arc::new(|_| 0.0),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe.clone()),
        prescribed_assumptions: Some(prescribed.clone()),
        alt_min_assumptions: None,
        scenario_registry: Some(&registry),
    };
    let val_noreg = InnerLoopValuation {
        basis_name: "vm20".to_string(),
        assumptions: assumptions.clone(),
        reserve_fn: Arc::new(|_| 0.0),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe.clone()),
        prescribed_assumptions: Some(prescribed.clone()),
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let mut orch = AlmOrchestrator::new(HashMap::new());
    let mut cfgs = HashMap::new();
    cfgs.insert(
        "vm20".to_string(),
        GradeBasisConfig {
            m_months: 12,
            n_months: 12,
            form: LoadingForm::Additive,
            shape: GradeShape::Linear,
        },
    );
    orch.set_grade_configs(cfgs);

    // Zone 1 (month 0 ≤ M=12) WITH registry: full fan-out computes; the
    // (SR, spine) anchor is captured.
    let z1 = orch
        .graded_recipe_reserve(
            &recipe,
            "GRADED_E2E",
            &val_reg,
            &state,
            &product,
            1200.0,
            12,
            100_000.0,
            "P1",
            0,
            360,
        )
        .expect("zone 1 full recipe computes with the registry");
    assert!(z1.reported.is_finite() && z1.reported > 0.0);
    {
        let state = orch.scenario_state();
        let anchors = state.grade_anchors.lock().unwrap();
        let a = anchors
            .get(&("P1".to_string(), "vm20".to_string()))
            .copied()
            .expect("zone 1 captures the (SR, spine) anchor");
        assert!(a.r_stoch_at_m.is_finite() && a.r_det_at_m.is_finite());
    }

    // The tail needs the deterministic scenario: WITHOUT a registry it errors
    // (one bound evaluation, not a fan-out — but bound).
    assert!(
        orch.graded_recipe_reserve(
            &recipe,
            "GRADED_E2E",
            &val_noreg,
            &state,
            &product,
            1200.0,
            12,
            100_000.0,
            "P1",
            200,
            360,
        )
        .is_err(),
        "the tail binds the set's deterministic scenario, so it needs the registry"
    );

    // Cost + binding proof, value-based: a POISONED registry whose first
    // (deterministic) scenario is identical to the clean one and whose other
    // 15 carry a deeply negative curve (-50%) that inflates SR above NPR/CSV.
    // Zone 1 fans out over all 16 ⇒ the poison shows. Zone 3 evaluates the
    // deterministic scenario alone ⇒ bit-identical to the clean registry —
    // it never touched scenarios 2..16, and it sits on the same binding the
    // zone-1 DR anchor came from.
    let mut poisoned = ScenarioRegistry::new();
    let poison: Vec<GeneratedScenario> = (1..=16)
        .map(|i| GeneratedScenario {
            scenario_index: i - 1,
            months: vec![GeneratedMonth {
                month: 0,
                risk_free_rate: if i == 1 { 0.027 } else { -0.50 },
                credit_spread: 0.01,
                yield_curve: if i == 1 {
                    vec![(12, 0.04)]
                } else {
                    vec![(12, -0.50)]
                },
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.0; 3],
                derived: Vec::new(),
            }],
        })
        .collect();
    poisoned.register_generated_set(&set_name, poison).unwrap();
    let val_poison = InnerLoopValuation {
        basis_name: "vm20".to_string(),
        assumptions: assumptions.clone(),
        reserve_fn: Arc::new(|_| 0.0),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe.clone()),
        prescribed_assumptions: Some(prescribed.clone()),
        alt_min_assumptions: None,
        scenario_registry: Some(&poisoned),
    };
    let orch_p = AlmOrchestrator::new(HashMap::new());
    {
        let mut cfgs = HashMap::new();
        cfgs.insert(
            "vm20".to_string(),
            GradeBasisConfig {
                m_months: 12,
                n_months: 12,
                form: LoadingForm::Additive,
                shape: GradeShape::Linear,
            },
        );
        let mut o = orch_p;
        o.set_grade_configs(cfgs);
        let z1p = o
            .graded_recipe_reserve(
                &recipe,
                "GRADED_E2E",
                &val_poison,
                &state,
                &product,
                1200.0,
                12,
                100_000.0,
                "P1",
                0,
                360,
            )
            .expect("zone 1 computes on the poisoned registry");
        assert_ne!(
            z1p.reported.to_bits(),
            z1.reported.to_bits(),
            "zone 1 fans out over the whole set, so the poison must show"
        );
        for month in [18u32, 200u32] {
            let clean = orch
                .graded_recipe_reserve(
                    &recipe,
                    "GRADED_E2E",
                    &val_reg,
                    &state,
                    &product,
                    1200.0,
                    12,
                    100_000.0,
                    "P1",
                    month,
                    360,
                )
                .unwrap();
            let tainted = o
                .graded_recipe_reserve(
                    &recipe,
                    "GRADED_E2E",
                    &val_poison,
                    &state,
                    &product,
                    1200.0,
                    12,
                    100_000.0,
                    "P1",
                    month,
                    360,
                )
                .unwrap();
            assert!(clean.reported.is_finite());
            // DR (the spine) is the deterministic scenario alone — identical.
            assert_eq!(
                clean.dr.map(f64::to_bits),
                tainted.dr.map(f64::to_bits),
                "month {month}: the tail spine must not see scenarios 2..16"
            );
        }
        // Zone 3 (loading decayed): reported identical too.
        let clean = orch
            .graded_recipe_reserve(
                &recipe,
                "GRADED_E2E",
                &val_reg,
                &state,
                &product,
                1200.0,
                12,
                100_000.0,
                "P1",
                200,
                360,
            )
            .unwrap();
        let tainted = o
            .graded_recipe_reserve(
                &recipe,
                "GRADED_E2E",
                &val_poison,
                &state,
                &product,
                1200.0,
                12,
                100_000.0,
                "P1",
                200,
                360,
            )
            .unwrap();
        assert_eq!(clean.reported.to_bits(), tainted.reported.to_bits());
    }
}

// ---- ALM maturity: the march endows and retires a contract at maturity_age

#[test]
fn alm_march_pays_the_maturity_benefit_and_retires_the_contract() {
    let mortality = test_mortality();
    let pk = "MAT_UL";
    // Matures at 95; the policy below is one month short of it.
    let product = Arc::new(BlockProduct::from(test_product(pk).with_maturity_age(95)));
    let mut products = HashMap::new();
    products.insert(pk.to_string(), product);
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let mut blocks = vec![test_block("block_0", pk, 1)];
    {
        let p = &mut blocks[0].policies[0];
        p.state = PolicyState::with_details(40_000.0, 250_000.0, 35);
        p.state.policy_month = (95 - 35) * 12; // month 720 = the maturity cycle
        p.state.attained_age_months = 95 * 12 - 1;
        p.overrides.annual_premium = 0.0;
    }
    let av_before = blocks[0].policies[0].state.account_value;

    let config = AlmRunConfig {
        projection_months: 3,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..=3)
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
        },
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(pk.to_string(), FlexibleAssumptions::new(&mortality, 0.04));

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
    );
    let months = &result.block_results["block_0"];

    // Month 1 is the maturity cycle: the endowment is paid — the account
    // value (no loan) scaled by the survivors of that month's decrements —
    // alongside the month's death claims and charges, and it nets out of
    // the block cash flow.
    let m1 = &months[1].cash_flows;
    assert!(
        m1.maturity_benefits_paid > 0.9 * av_before && m1.maturity_benefits_paid < 1.1 * av_before,
        "maturity benefit {} should be ≈ the account value {av_before}",
        m1.maturity_benefits_paid
    );
    assert!(
        (m1.net_cash_flow
            - (m1.premiums_received
                - m1.death_claims_paid
                - m1.surrender_benefits_paid
                - m1.maturity_benefits_paid
                - m1.expenses_paid))
            .abs()
            < 1e-9
    );
    // The contract is retired: out of force, no AV, and nothing paid after.
    assert!(!blocks[0].policies[0].state.is_inforce());
    assert_eq!(months[1].policy_count, 0);
    assert_eq!(months[1].total_account_value, 0.0);
    for m in &months[2..] {
        assert_eq!(m.cash_flows.maturity_benefits_paid, 0.0);
        assert_eq!(m.cash_flows.premiums_received, 0.0);
    }
    // Before maturity nothing is paid.
    assert_eq!(months[0].cash_flows.maturity_benefits_paid, 0.0);
}

#[test]
fn alm_march_books_per_maturity_expense_on_maturity_month() {
    use flexible_engine::assumption_bundle::ExpensesConfig;
    use flexible_engine::assumptions::components::ExpenseComponentConfig;
    use flexible_engine::assumptions::resolved::ResolvedExpenses;
    use flexible_engine::expense_category::{ColumnSpecs, DurationRow, ExpenseCategory};

    let mortality = test_mortality();
    let pk = "MAT_EXP_UL";
    let product = Arc::new(BlockProduct::from(test_product(pk).with_maturity_age(95)));
    let mut products = HashMap::new();
    products.insert(pk.to_string(), product);
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    let mut blocks = vec![test_block("block_0", pk, 1)];
    {
        let p = &mut blocks[0].policies[0];
        p.state = PolicyState::with_details(40_000.0, 250_000.0, 35);
        p.state.policy_month = (95 - 35) * 12;
        p.state.attained_age_months = 95 * 12 - 1;
        p.state.inforce = 0.5;
        p.overrides.annual_premium = 0.0;
    }

    let per_mat_rate = 200.0;
    let resolved_expenses = ResolvedExpenses::from(&ExpenseComponentConfig {
        name: "mat_exp".into(),
        body: ExpensesConfig {
            component: None,
            categories: vec![ExpenseCategory {
                name: "maturity_cost".into(),
                account: None,
                deferrable: false,
                columns: ColumnSpecs::default(),
                durations: vec![DurationRow {
                    from: 1,
                    per_maturity: per_mat_rate,
                    ..Default::default()
                }],
                adjustments: vec![],
            }],
        },
    });

    let config = AlmRunConfig {
        projection_months: 2,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..=2)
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
        },
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(
        pk.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04).with_expenses(&resolved_expenses),
    );

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
    );
    let months = &result.block_results["block_0"];
    let m1 = &months[1].cash_flows;

    // Month 1 matures with inforce = 0.5 * (1 - q_m) < 0.5, so per_maturity expense
    // must be strictly positive (≈ 0.5 * 200 = 100) in `maintenance_expense` and zero after.
    assert!(m1.maturity_benefits_paid > 0.0);
    assert!(
        m1.maintenance_expense > 0.4 * per_mat_rate && m1.maintenance_expense <= 0.5 * per_mat_rate,
        "ALM maturity month must book per_maturity expense scaled by surviving inforce; got {}",
        m1.maintenance_expense
    );
    assert!(!blocks[0].policies[0].state.is_inforce());
    assert_eq!(months[2].cash_flows.maintenance_expense, 0.0);
}

// ---- ALM negative-AV lapse: the march retires a contract whose charges
// exhausted the fund, exactly as the standalone loops do — unless an NLG
// keeps it in force.

#[test]
fn alm_march_lapses_on_negative_av_unless_nlg_active() {
    let mortality = test_mortality();
    let pk = "LAPSE_UL";
    let mut products = HashMap::new();
    products.insert(
        pk.to_string(),
        Arc::new(BlockProduct::from(test_product(pk))),
    );
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    // Two policies opening the month with a negative fund: P0 plain, P1
    // under an active no-lapse guarantee (the standard UL cycle never
    // touches the flag, so it stays set).
    let mut blocks = vec![test_block("block_0", pk, 2)];
    for p in &mut blocks[0].policies {
        p.state.account_value = -1.0;
    }
    blocks[0].policies[1].state.nlg_active = true;

    let config = AlmRunConfig {
        projection_months: 2,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..=2)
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
        },
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(pk.to_string(), FlexibleAssumptions::new(&mortality, 0.04));

    let collector = DiagnosticCollector::new();
    let result = orchestrator.run_with_diagnostics(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
        &collector,
    );
    let months = &result.block_results["block_0"];

    // P0 lapsed before its first cycle: out of force, never paid a premium.
    assert!(!blocks[0].policies[0].state.is_inforce());
    // P1 marched on under the guarantee: still in force, premium collected.
    assert!(blocks[0].policies[1].state.is_inforce());
    assert_eq!(months[1].policy_count, 1);
    assert!(
        (months[1].cash_flows.premiums_received - 3_000.0 / 12.0).abs() < 1e-9,
        "only the NLG policy's monthly premium should be collected, got {}",
        months[1].cash_flows.premiums_received
    );
    // A lapse is not a step failure — no error diagnostic.
    assert!(!collector.has_errors(), "{:?}", collector.snapshot());
}

#[test]
fn alm_march_keeps_a_policy_meeting_the_basic_guarantee() {
    use flexible_engine::{BasicNlgState, BasicNoLapseGuaranteeSpec};
    let mortality = test_mortality();
    let pk = "BASIC_NLG_UL";
    let mut products = HashMap::new();
    products.insert(
        pk.to_string(),
        Arc::new(BlockProduct::from(test_product(pk))),
    );
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    // Three policies open with a negative fund and pay $250 a month: P0
    // has no guarantee, P1's Minimum Monthly Premium is met, P2's ($300)
    // is not. The basic guarantee holds only while the test is met.
    let spec = BasicNoLapseGuaranteeSpec {
        period_months: 60,
        rate_table_name: None,
    };
    let mut blocks = vec![test_block("block_0", pk, 3)];
    // A deficit the premiums cannot repay, so only the guarantee
    // keeps a policy in force.
    for (i, p) in blocks[0].policies.iter_mut().enumerate() {
        p.state.account_value = -100_000.0;
        let mmp = [None, Some(250.0), Some(300.0)][i];
        p.state.basic_nlg = mmp.and_then(|m| {
            BasicNlgState::for_policy(Some(&spec), 35, 250_000.0, Some(m), None, 0.0, 1).unwrap()
        });
    }

    let config = AlmRunConfig {
        projection_months: 3,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..=3)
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
        },
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(pk.to_string(), FlexibleAssumptions::new(&mortality, 0.04));

    let collector = DiagnosticCollector::new();
    orchestrator.run_with_diagnostics(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
        &collector,
    );
    let inforce: Vec<bool> = blocks[0]
        .policies
        .iter()
        .map(|p| p.state.is_inforce())
        .collect();
    assert_eq!(inforce, [false, true, false]);
    assert!(
        blocks[0].policies.iter().all(|p| !p.state.nlg_active),
        "the basic guarantee never sets the enhanced flag"
    );
}

#[test]
fn alm_march_settles_an_overloan_in_the_month_even_under_nlg() {
    use flexible_engine::{CycleStep, LoanState, PolicyLoanSpec};
    let mortality = test_mortality();
    let pk = "OVERLOAN_UL";
    let mut product = test_product(pk);
    let credit = product
        .cycle_steps
        .iter()
        .position(|s| *s == CycleStep::CreditInterest)
        .unwrap();
    product
        .cycle_steps
        .insert(credit + 1, CycleStep::MaintainPolicyLoan);
    product.loan_spec = Some(PolicyLoanSpec {
        loan_interest_rate_monthly: 0.005,
        loan_credited_rate_monthly: 0.003,
        interest_convention: Default::default(),
        preferred_loan_after_year: 0,
        preferred_interest_rate_monthly: 0.0,
        preferred_credited_rate_monthly: 0.0,
    });
    let mut products = HashMap::new();
    products.insert(pk.to_string(), Arc::new(BlockProduct::from(product)));
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    // Two policies whose loan is far past their cash value; the second
    // sits under an active NLG, which does not cover an overloan
    // (`spec/ul-loans` D-3).
    let mut blocks = vec![test_block("block_0", pk, 2)];
    for p in &mut blocks[0].policies {
        p.state.loan_state = Some(LoanState {
            loan_balance: 30_000.0,
            ..Default::default()
        });
    }
    blocks[0].policies[1].state.nlg_active = true;

    let config = AlmRunConfig {
        projection_months: 2,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..=2)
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
        },
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(pk.to_string(), FlexibleAssumptions::new(&mortality, 0.04));

    let collector = DiagnosticCollector::new();
    let result = orchestrator.run_with_diagnostics(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
        &collector,
    );
    let months = &result.block_results["block_0"];

    // Both surrendered in their first cycle, NLG or not: the CSV is paid
    // and the loan leaves the asset with them.
    assert!(!blocks[0].policies[0].state.is_inforce());
    assert!(!blocks[0].policies[1].state.is_inforce());
    assert!(
        blocks[0]
            .policies
            .iter()
            .all(|p| p.state.loan_owed() == 0.0)
    );
    assert_eq!(months[1].policy_count, 0);
    assert_eq!(months[1].total_policy_loans, 0.0);
    assert!(
        months[1].cash_flows.surrender_benefits_paid > 0.0,
        "the CSV is paid"
    );
    assert_eq!(months[1].total_account_value, 0.0);
    assert!(!collector.has_errors(), "{:?}", collector.snapshot());
}

#[test]
fn ul_loans_in_force_open_the_loan_asset() {
    use flexible_engine::{CycleStep, LoanState, PolicyLoanSpec};
    let mortality = test_mortality();
    let pk = "OVERLOAN_UL";
    let mut product = test_product(pk);
    let credit = product
        .cycle_steps
        .iter()
        .position(|s| *s == CycleStep::CreditInterest)
        .unwrap();
    product
        .cycle_steps
        .insert(credit + 1, CycleStep::MaintainPolicyLoan);
    product.loan_spec = Some(PolicyLoanSpec {
        loan_interest_rate_monthly: 0.005,
        loan_credited_rate_monthly: 0.003,
        interest_convention: Default::default(),
        preferred_loan_after_year: 0,
        preferred_interest_rate_monthly: 0.0,
        preferred_credited_rate_monthly: 0.0,
    });
    let mut products = HashMap::new();
    products.insert(pk.to_string(), Arc::new(BlockProduct::from(product)));
    let orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    // `spec/ul-loans` REQ-505: two UL loans in force at the extract, one
    // with accrued interest, open the asset on the block's first row.
    let mut blocks = vec![test_block("block_0", pk, 2)];
    for (p, accrued) in blocks[0].policies.iter_mut().zip([0.0, 12.5]) {
        p.state.loan_state = Some(LoanState {
            loan_balance: 100.0,
            accrued_interest: accrued,
            ..Default::default()
        });
    }

    let config = AlmRunConfig {
        projection_months: 2,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..=2)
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
        },
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(pk.to_string(), FlexibleAssumptions::new(&mortality, 0.04));

    let collector = DiagnosticCollector::new();
    let result = orchestrator.run_with_diagnostics(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
        &collector,
    );
    let months = &result.block_results["block_0"];

    // 100 + (100 + 12.5), each policy wholly in force.
    assert_eq!(
        months[0].total_policy_loans, 212.5,
        "the opening row holds them"
    );
    assert!(!collector.has_errors(), "{:?}", collector.snapshot());
}

// ---- reserve-horizon-grading PR-3 residuals: NFR-1 / NFR-2 / FR-9 through
// the real orchestrator loop (`run_with_diagnostics`), not `graded_recipe_reserve`
// in isolation. One policy, EveryN(6) firings over 36 months, grade M=12 / N=12:
// zone 1 = {0, 6, 12}, zone 2 = {18, 24}, zone 3 = {30, 36}.

const GRADE_SET: &str = "grade_set";
const GRADE_BASIS: &str = "vm20";

/// A VM-20-shaped gradeable recipe: `MaxOf{Dr, Sr}` over a CFM at-valuation
/// path that fans out over `GRADE_SET`, `[Zero, CSV]` floors. The full recipe
/// needs the registry (SR fan-out); its `deterministic_tail_variant()` does not.
fn grade_recipe() -> ReserveRecipe {
    use flexible_engine::reserve_recipe::{
        AggregationSpec, FloorKind, FloorsSpec, ProjectionAnchor, ProjectionPathSpec,
        ProjectionsSpec, ReportedReserveRule, ValuationPremiumSpec,
    };
    ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "scenario_path".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: Some(GRADE_SET.into()),
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: false,
            naer_config: None,
        },
        floors: FloorsSpec {
            stack: vec![FloorKind::Zero, FloorKind::CashSurrenderValue],
        },
        aggregation: AggregationSpec::Cte { level: 0.7 },
        reported_reserve_rule: ReportedReserveRule::MaxOf {
            components: vec![ReserveComponent::Dr, ReserveComponent::Sr],
        },
        ..Default::default()
    }
}

/// Four scenarios; the first (the set's deterministic scenario, sorted-name
/// order) is always 3%. `poisoned` gives the other three an absurd 500% rate,
/// so any evaluation that touches them is visible in the value.
fn grade_registry(poisoned: bool) -> flexible_engine::scenario_registry::ScenarioRegistry {
    use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};
    let mut registry = flexible_engine::scenario_registry::ScenarioRegistry::new();
    let scenarios: Vec<GeneratedScenario> = (1..=4)
        .map(|i| GeneratedScenario {
            scenario_index: i - 1,
            months: vec![GeneratedMonth {
                month: 0,
                risk_free_rate: if poisoned && i > 1 {
                    5.0
                } else {
                    0.02 + 0.01 * (i as f64)
                },
                credit_spread: 0.01,
                yield_curve: vec![(12, 0.04)],
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.0; 3],
                derived: Vec::new(),
            }],
        })
        .collect();
    registry
        .register_generated_set(GRADE_SET, scenarios)
        .unwrap();
    registry
}

/// Run the one-policy graded fixture. `grade` = per-basis grade configs
/// (empty ⇒ grading off); `registry` = `None` to withhold the SR scenario set.
/// Returns the month results, the orchestrator (for its anchor store) and the
/// months at which a reserve firing FAILED.
fn run_grading_fixture(
    mortality: &MortalityAssumptionSet,
    registry: Option<&flexible_engine::scenario_registry::ScenarioRegistry>,
    grade: HashMap<String, GradeBasisConfig>,
    derived: Vec<DerivedReserve>,
) -> (Vec<MonthlyBlockResult>, AlmOrchestrator, Vec<u32>) {
    let pk = "GRADE_UL";
    let mut products = HashMap::new();
    products.insert(
        pk.to_string(),
        Arc::new(BlockProduct::from(test_product(pk))),
    );
    let mut orch = AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
    orch.set_grade_configs(grade);
    orch.set_derived_reserves(derived);

    let mut blocks = vec![test_block("block_0", pk, 1)];
    // Paid-up with a modest fund: zero future premium makes the CFM
    // prospective (PV claims) exceed the CSV floor, so the reserve is a live
    // PV rather than the floor — the grade has something to grade.
    {
        let p = &mut blocks[0].policies[0];
        p.state = PolicyState::with_details(5_000.0, 250_000.0, 35);
        p.overrides.annual_premium = 0.0;
        // A pre-cycle state carries no CSV yet; with no surrender charge and
        // no loan the contract's NSV is its AV, so seed it (month 0 only).
        p.state.surrender_value = p.state.account_value;
    }
    let config = AlmRunConfig {
        projection_months: 36,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..=36)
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
        },
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(pk.to_string(), FlexibleAssumptions::new(mortality, 0.04));

    let inner_config = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: GRADE_BASIS.to_string(),
            assumptions: FlexibleAssumptions::new(mortality, 0.04).with_max_months(360),
            reserve_fn: Arc::new(|_| 0.0),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe: Some(grade_recipe()),
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: registry,
        }],
        frequency: InnerLoopFrequency::EveryN(6),
        stochastic: None,
    };
    let mut inner_loop_configs = HashMap::new();
    inner_loop_configs.insert(pk.to_string(), inner_config);

    let collector = DiagnosticCollector::new();
    let mut result = orch.run_with_diagnostics(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_loop_configs),
        None,
        &collector,
    );
    let failed_months: Vec<u32> = collector
        .snapshot()
        .into_iter()
        .filter(|d| d.category == crate::diagnostics::DiagnosticCategory::ReserveCalculationFailed)
        .filter_map(|d| d.context.month)
        .collect();
    let months = result
        .block_results
        .remove("block_0")
        .expect("block_0 results");
    (months, orch, failed_months)
}

fn grade_cfg(m: u32) -> HashMap<String, GradeBasisConfig> {
    HashMap::from([(
        GRADE_BASIS.to_string(),
        GradeBasisConfig {
            m_months: m,
            n_months: 12,
            form: LoadingForm::Additive,
            shape: GradeShape::Linear,
        },
    )])
}

/// Bit-compare every reserve key at `month` across two runs.
fn assert_month_bit_identical(a: &[MonthlyBlockResult], b: &[MonthlyBlockResult], month: u32) {
    let ra = &a[month as usize].total_reserves;
    let rb = &b[month as usize].total_reserves;
    assert_eq!(ra.len(), rb.len(), "month {month}: reserve key sets differ");
    for (k, va) in ra {
        let vb = rb
            .get(k)
            .unwrap_or_else(|| panic!("month {month}: key {k} missing"));
        assert_eq!(
            va.to_bits(),
            vb.to_bits(),
            "month {month}: {k} differs: {va} vs {vb}"
        );
    }
}

/// **NFR-1 regression gate.** Grading off ⇒ the graded hook is never entered
/// (the `contains_key` guard) and every firing is the full recipe. Grading on
/// with `M` past the horizon ⇒ every firing is zone 1, which must report
/// `r_stoch` = the full recipe value bit-for-bit — proving zone 1 is a pure
/// pass-through of the pre-feature path, not a re-computation.
#[test]
fn grading_off_and_zone1_are_bit_identical_to_the_full_recipe() {
    let mortality = test_mortality();
    let registry = grade_registry(false);

    let (off, off_orch, off_failed) =
        run_grading_fixture(&mortality, Some(&registry), HashMap::new(), vec![]);
    assert!(
        off_failed.is_empty(),
        "grading off: no firing may fail: {off_failed:?}"
    );
    assert!(
        off_orch
            .scenario_state()
            .grade_anchors
            .lock()
            .unwrap()
            .is_empty()
    );
    // The fixture actually reserves (teeth for everything below).
    assert!(
        off[36]
            .total_reserves
            .get(GRADE_BASIS)
            .copied()
            .unwrap_or(0.0)
            > 0.0
    );

    let (z1, z1_orch, z1_failed) =
        run_grading_fixture(&mortality, Some(&registry), grade_cfg(36), vec![]);
    assert!(
        z1_failed.is_empty(),
        "all-zone-1: no firing may fail: {z1_failed:?}"
    );
    // The graded path WAS taken (anchor captured) — the identity is not vacuous.
    assert!(
        z1_orch
            .scenario_state()
            .grade_anchors
            .lock()
            .unwrap()
            .contains_key(&("P0".to_string(), GRADE_BASIS.to_string()))
    );
    for month in 0..=36 {
        assert_month_bit_identical(&off, &z1, month);
    }
}

/// **NFR-2 cost bound.** The SR fan-out runs at zone-1 firings and nowhere
/// else, and the tail spine sits on the zone-1 DR's binding. Value-based:
/// a poisoned registry (deterministic scenario identical, the other three
/// absurd) changes every zone-1 reserve — the fan-out saw them — but leaves
/// zone 3 bit-identical: the tail evaluated the deterministic scenario
/// alone. Withholding the registry entirely fails every firing, because the
/// tail is one *bound* evaluation, not an unbound one.
#[test]
fn graded_run_confines_the_sr_fanout_to_zone_1() {
    let mortality = test_mortality();
    let clean = grade_registry(false);
    let poisoned = grade_registry(true);

    let (a, _, a_failed) = run_grading_fixture(&mortality, Some(&clean), grade_cfg(12), vec![]);
    assert!(a_failed.is_empty(), "clean: {a_failed:?}");
    let (b, _, b_failed) = run_grading_fixture(&mortality, Some(&poisoned), grade_cfg(12), vec![]);
    assert!(b_failed.is_empty(), "poisoned: {b_failed:?}");

    // Zone 1 fans out over the whole set ⇒ the poison shows in the SR at
    // every firing (the reported max may still be the DR, so assert on SR).
    for month in [0u32, 6, 12] {
        let k = format!("{GRADE_BASIS}_sr");
        assert_ne!(
            a[month as usize].total_reserves[&k].to_bits(),
            b[month as usize].total_reserves[&k].to_bits(),
            "month {month}: zone 1 must see the poisoned scenarios"
        );
    }
    // Zone 2 differs too (the anchor came from a poisoned SR) but the SPINE
    // — the DR key — is the deterministic scenario alone, so it is identical.
    for month in [18u32, 24] {
        let k = format!("{GRADE_BASIS}_dr");
        assert_eq!(
            a[month as usize].total_reserves[&k].to_bits(),
            b[month as usize].total_reserves[&k].to_bits(),
            "month {month}: the tail spine must not see scenarios 2..4"
        );
    }
    // Zone 3 (loading decayed): everything identical.
    for month in [30u32, 36] {
        assert_month_bit_identical(&a, &b, month);
    }

    // No registry ⇒ every firing fails: zone 1 needs the set, the tail needs
    // its deterministic scenario. (Seven firings, one policy.)
    let (_, _, mut none_failed) = run_grading_fixture(&mortality, None, grade_cfg(12), vec![]);
    none_failed.sort_unstable();
    assert_eq!(none_failed, vec![0, 6, 12, 18, 24, 30, 36]);
}

/// **FR-9 residual.** A derived basis (tax = `min(src, max(0.9281·src, NSV))`)
/// is never graded itself — it is not an `InnerLoopValuation`, so a grade
/// config keyed on it is inert and it captures no anchor — and it rides the
/// source's already-graded reported value: at every firing the per-policy
/// formula holds against the GRADED source, exactly.
#[test]
fn derived_basis_is_not_graded_and_rides_the_graded_source() {
    let mortality = test_mortality();
    let registry = grade_registry(false);

    let mut grade = grade_cfg(12);
    grade.insert("tax".to_string(), grade[GRADE_BASIS]);
    let (months, orch, failed) = run_grading_fixture(
        &mortality,
        Some(&registry),
        grade,
        vec![us_tax_reserve(GRADE_BASIS)],
    );
    assert!(failed.is_empty(), "{failed:?}");

    // No anchor was ever captured for the derived basis, even with a config.
    let state = orch.scenario_state();
    let anchors = state.grade_anchors.lock().unwrap();
    assert!(anchors.contains_key(&("P0".to_string(), GRADE_BASIS.to_string())));
    assert!(!anchors.contains_key(&("P0".to_string(), "tax".to_string())));
    drop(anchors);

    // One policy, no surrender charge, no loan ⇒ NSV = the block's AV.
    for month in [0u32, 6, 12, 18, 24, 30, 36] {
        let r = &months[month as usize];
        let src = r.total_reserves[GRADE_BASIS];
        let tax = r.total_reserves["tax"];
        let expected = src.min((0.9281 * src).max(r.total_account_value));
        assert!(
            (tax - expected).abs() < 1e-6,
            "month {month}: tax {tax} != §807 formula on the graded source {expected} \
             (src {src}, NSV {})",
            r.total_account_value
        );
    }
}

// ---- per-policy tax reserve (vs block aggregate) --------------------

fn state_with(surrender_value: f64, inforce: f64) -> PolicyState {
    let product = test_product("TAX");
    let mut s = PolicyState::from_ul_product(&product, 0.0);
    s.surrender_value = surrender_value;
    s.account_value = surrender_value;
    s.death_benefit = surrender_value;
    s.inforce = inforce;
    s
}

#[test]
fn per_policy_tax_differs_from_block_aggregate_when_cap_binds() {
    let mut orch = AlmOrchestrator::new(HashMap::new());
    orch.set_derived_reserves(vec![us_tax_reserve("statutory")]);

    // Policy A: stat 1.0M, NSV 0.85M ⇒ tax = min(1.0M, max(928_100, 850_000)) = 928_100
    // (the §807 cap does not bind).
    let mut pr_a = HashMap::from([("statutory".to_string(), 1_000_000.0)]);
    orch.apply_per_policy_derived(&mut pr_a, &state_with(850_000.0, 1.0));
    let tax_a = pr_a["tax"];
    assert!((tax_a - 928_100.0).abs() < 1.0, "tax_a = {tax_a}");

    // Policy B: stat 0.8M, NSV 0.85M ⇒ tax = min(0.8M, max(742_480, 850_000)) = 800_000
    // (the cap BINDS — NSV exceeds stat).
    let mut pr_b = HashMap::from([("statutory".to_string(), 800_000.0)]);
    orch.apply_per_policy_derived(&mut pr_b, &state_with(850_000.0, 1.0));
    let tax_b = pr_b["tax"];
    assert!((tax_b - 800_000.0).abs() < 1.0, "tax_b = {tax_b}");

    let per_policy_total = tax_a + tax_b; // 1_728_100

    // Block aggregate would compute on the summed reserves + summed NSV:
    // min(1.8M, max(0.9281·1.8M = 1_670_580, 1.7M)) = 1_700_000 — the cap does
    // NOT bind at the aggregate (ΣNSV < Σstat), hiding policy B's cap.
    let mut agg = HashMap::from([("statutory".to_string(), 1_800_000.0)]);
    apply_derived_reserves(
        &mut agg,
        &orch.derived_reserves,
        &BlockAggregates {
            net_surrender_value: 1_700_000.0,
            account_value: 0.0,
            death_benefit: 0.0,
            policy_loans: 0.0,
        },
    );
    let aggregate_total = agg["tax"];
    assert!(
        (aggregate_total - 1_700_000.0).abs() < 1.0,
        "agg = {aggregate_total}"
    );

    // Per-policy is correct (1_728_100) and differs from the aggregate (1_700_000)
    // by exactly policy B's cap effect.
    assert!((per_policy_total - 1_728_100.0).abs() < 1.0);
    assert!(
        (per_policy_total - aggregate_total).abs() > 1.0,
        "per-policy tax must differ from the block aggregate when the cap binds for some \
         policies: per_policy={per_policy_total}, aggregate={aggregate_total}"
    );
}

#[test]
fn per_policy_tax_scales_by_inforce() {
    let mut orch = AlmOrchestrator::new(HashMap::new());
    orch.set_derived_reserves(vec![us_tax_reserve("statutory")]);
    // Inforce-scaled reserve in the map + inforce-scaled aggregates ⇒ the
    // homogeneous formula yields inforce·tax. stat 1.0M × 0.5 inforce, NSV 0.85M.
    let mut pr = HashMap::from([("statutory".to_string(), 500_000.0)]); // 1.0M × 0.5
    orch.apply_per_policy_derived(&mut pr, &state_with(850_000.0, 0.5));
    // 0.5 × min(1.0M, max(928_100, 850_000)) = 0.5 × 928_100 = 464_050
    assert!((pr["tax"] - 464_050.0).abs() < 1.0, "tax = {}", pr["tax"]);
}

// ── Block-level adjustments ───────────────────────────────────────────────

#[test]
fn block_expense_adjustment_flows_to_cash_flows() {
    use crate::alm::block_adjustments::{BlockAdjustments, ExpenseAdjustment};

    let product_key = "UL_EXP";
    let overhead = 50_000.0_f64;
    let months = 6u32;

    // Build two orchestrators: one baseline, one with overhead adjustment.
    let make_orch = |with_overhead: bool| {
        let mut products = HashMap::new();
        products.insert(
            product_key.to_string(),
            Arc::new(BlockProduct::from(test_product(product_key))),
        );
        let mut orch =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
        if with_overhead {
            let mut adj_map = HashMap::new();
            adj_map.insert(
                "block_0".to_string(),
                BlockAdjustments {
                    expense_adjustments: vec![ExpenseAdjustment {
                        name: "general_overhead".to_string(),
                        amount: overhead,
                        schedule: vec![],
                    }],
                    reserve_adjustments: vec![],
                },
            );
            orch.set_block_adjustments(adj_map);
        }
        orch
    };

    let mortality = test_mortality();
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut abp = HashMap::new();
    abp.insert(product_key.to_string(), assumptions);
    let make_econ = || EconomicScenario {
        months: (0..months)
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
        projection_months: months,
        seed_credited_rate: 0.04,
        economic_scenario: make_econ(),
        projection_start_date: TEST_START_DATE(),
    };
    let config_adj = AlmRunConfig {
        projection_months: months,
        seed_credited_rate: 0.04,
        economic_scenario: make_econ(),
        projection_start_date: TEST_START_DATE(),
    };

    let ref_result = make_orch(false).run(
        &mut [test_block("block_0", product_key, 3)],
        &config,
        &asset_models,
        &strategies,
        &abp,
        None,
        None,
    );
    let adj_result = make_orch(true).run(
        &mut [test_block("block_0", product_key, 3)],
        &config_adj,
        &asset_models,
        &strategies,
        &abp,
        None,
        None,
    );

    let ref_results = &ref_result.block_results["block_0"];
    let adj_results = &adj_result.block_results["block_0"];

    for (month, (r_ref, r_adj)) in ref_results.iter().zip(adj_results.iter()).enumerate() {
        let exp_diff = r_adj.cash_flows.expenses_paid - r_ref.cash_flows.expenses_paid;
        if month == 0 {
            // The t=0 inception is a no-flow opening (alm-time-zero / H1): no
            // march, so no expenses and no overhead. The overhead still applies
            // to every marched month 1..N (same N months — conservation holds).
            assert!(
                exp_diff.abs() < 1e-6,
                "month 0 inception should carry zero cash flows, got exp_diff {exp_diff}"
            );
            continue;
        }
        assert!(
            (exp_diff - overhead).abs() < 1e-6,
            "month {month}: expenses_paid diff should be {overhead}, got {exp_diff}"
        );
        let net_diff = r_adj.cash_flows.net_cash_flow - r_ref.cash_flows.net_cash_flow;
        assert!(
            (net_diff + overhead).abs() < 1e-6,
            "month {month}: net_cash_flow diff should be -{overhead}, got {net_diff}"
        );
    }
}

#[test]
fn block_reserve_adjustment_appears_as_named_basis() {
    use crate::alm::block_adjustments::{BlockAdjustments, ReserveAdjustment, ScheduleEntry};

    let product_key = "UL_AAT";
    let mortality = test_mortality();
    let product = Arc::new(BlockProduct::from(test_product(product_key)));
    let mut products = HashMap::new();
    products.insert(product_key.to_string(), product.clone());

    let mut orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

    // Asset adequacy: 5M at month 0, linear run-off to 0 at month 12.
    let mut adj_map = HashMap::new();
    adj_map.insert(
        "block_0".to_string(),
        BlockAdjustments {
            expense_adjustments: vec![],
            reserve_adjustments: vec![ReserveAdjustment {
                name: "asset_adequacy".to_string(),
                schedule: vec![
                    ScheduleEntry {
                        month: 0,
                        amount: 5_000_000.0,
                    },
                    ScheduleEntry {
                        month: 12,
                        amount: 0.0,
                    },
                ],
            }],
        },
    );
    orchestrator.set_block_adjustments(adj_map);

    let mut blocks = vec![test_block("block_0", product_key, 3)];
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));

    let reserve_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(120);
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
    let mut inner_configs = HashMap::new();
    inner_configs.insert(product_key.to_string(), inner_config);

    let outer_assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let mut abp = HashMap::new();
    abp.insert(product_key.to_string(), outer_assumptions);

    let econ = EconomicScenario {
        months: (0..13)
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
        projection_months: 13,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &abp,
        Some(&inner_configs),
        None,
    );

    let block_results = &result.block_results["block_0"];

    // Month 0 (first annual firing): asset_adequacy = 5M (start of schedule)
    let r0 = &block_results[0];
    assert!(
        r0.total_reserves.contains_key("asset_adequacy"),
        "month 0 should have asset_adequacy basis"
    );
    let aat0 = r0.total_reserves["asset_adequacy"];
    assert!(
        (aat0 - 5_000_000.0).abs() < 1.0,
        "month 0 asset_adequacy should be 5M, got {aat0}"
    );

    // Month 1 (no firing): the carried reserve is present, so the block
    // adjustment co-moves with it (spec/reserve-carry-path §3.3) and the
    // schedule's month-1 amount appears.
    let r1 = &block_results[1];
    assert!(
        r1.total_reserves.contains_key("statutory"),
        "month 1 carries the statutory reserve"
    );
    let aat1 = r1.total_reserves["asset_adequacy"];
    assert!(
        (aat1 - 5_000_000.0 * 11.0 / 12.0).abs() < 1.0,
        "month 1 asset_adequacy co-moves with the carried reserve at the schedule's \
         month-1 amount, got {aat1}"
    );

    // Month 12 (second annual firing): schedule interpolates to 0 → not inserted
    let r12 = &block_results[12];
    assert!(
        !r12.total_reserves.contains_key("asset_adequacy"),
        "month 12: schedule amount is 0.0 so asset_adequacy should not be inserted"
    );
}

// ── stochastic-liability-duration PR-2: the scenario-major duration pass ──

const SDUR_PK: &str = "UL_SDUR";

/// A hand-built inner scenario: flat short rate `rate` (the interest-path
/// credited rate), flat par curve `curve_rate`, optional monthly Equity
/// return. Hand-built so a test controls exactly what varies.
fn sdur_scenario(
    index: u32,
    rate: f64,
    curve_rate: f64,
    equity_monthly: Option<f64>,
) -> actuarial_math::scenario::generator::GeneratedScenario {
    use actuarial_math::scenario::generator::{GeneratedMonth, GeneratedScenario};
    use flexible_engine::AssetClass;
    GeneratedScenario {
        scenario_index: index,
        months: (0..240)
            .map(|m| GeneratedMonth {
                month: m,
                risk_free_rate: rate,
                credit_spread: 0.01,
                yield_curve: vec![
                    (12, curve_rate),
                    (60, curve_rate),
                    (120, curve_rate),
                    (360, curve_rate),
                ],
                equity_return: None,
                asset_class_returns: equity_monthly.map(|r| vec![(AssetClass::Equity, r)]),
                factor_values: [0.0; 3],
                derived: Vec::new(),
            })
            .collect(),
    }
}

/// Best-estimate basis on the cash-flow method (the only path that
/// yields a Macaulay duration), paid-up; `derive` switches the discount
/// spec to `derive_from_yield` with no spread.
fn sdur_best_estimate<'a>(
    mortality: &'a MortalityAssumptionSet,
    derive: bool,
) -> InnerLoopValuation<'a> {
    use flexible_engine::reserve_recipe::{
        ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec, ReserveRecipe, ValuationPremiumSpec,
    };
    let mut a = FlexibleAssumptions::new(mortality, 0.04).with_max_months(120);
    if derive {
        a.discount_derive = Some(DiscountDeriveParams {
            rating: "A".into(),
            asset_class: "corporate".into(),
            spread_bps: 0.0,
            coupon_frequency: 2,
        });
    }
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
    InnerLoopValuation {
        basis_name: BEST_ESTIMATE_BASIS.to_string(),
        assumptions: a,
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: Some(0.0),
        floor_at_zero: false,
        recipe: Some(recipe),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    }
}

fn sdur_stochastic() -> flexible_engine::StochasticInnerConfig {
    let mut template = actuarial_math::scenario::ScenarioConfig::goes_style_prescribed();
    template.projection_months = 24;
    flexible_engine::StochasticInnerConfig {
        num_scenarios: 8,
        seed: 7,
        cte_level: 0.7,
        scenario_template: template,
    }
}

fn sdur_configs<'a>(
    mortality: &'a MortalityAssumptionSet,
    derive: bool,
) -> HashMap<String, InnerLoopConfig<'a>> {
    HashMap::from([(
        SDUR_PK.to_string(),
        InnerLoopConfig {
            valuations: vec![sdur_best_estimate(mortality, derive)],
            frequency: InnerLoopFrequency::Annual,
            stochastic: Some(sdur_stochastic()),
        },
    )])
}

/// Paid-up policies (positive net liability ⇒ a defined duration), each
/// with its own opening account value so their durations differ and the
/// PV weighting is non-trivial. The values are large enough that the
/// fund does not deplete inside the horizon — a paid-up policy whose fund
/// runs out leaves only death-benefit cash flows, identical for every
/// policy and rate.
fn sdur_policies(n: usize) -> Vec<PolicyStateEntry> {
    let mut block = test_block("block_0", SDUR_PK, n);
    for (i, p) in block.policies.iter_mut().enumerate() {
        p.overrides.annual_premium = 0.0;
        let av = 80_000.0 + 60_000.0 * i as f64;
        p.state = PolicyState::with_details(av, 250_000.0, 35);
        p.state.cumulative_premiums = 0.0;
        p.state.tax_basis = 0.0;
    }
    block.policies
}

fn sdur_sets(
    scenarios: Vec<actuarial_math::scenario::generator::GeneratedScenario>,
) -> HashMap<String, ScenarioSet> {
    HashMap::from([(SDUR_PK.to_string(), Arc::new(scenarios))])
}

fn sdur_orchestrator() -> AlmOrchestrator {
    AlmOrchestrator::with_parallel_config(
        HashMap::from([(
            SDUR_PK.to_string(),
            Arc::new(BlockProduct::from(test_product(SDUR_PK))),
        )]),
        AlmParallelConfig::sequential(),
    )
}

fn sdur_rule(min: u32, max: u32, tol: f64) -> ConvergenceRule {
    ConvergenceRule {
        tolerance_years: tol,
        min_scenarios: min,
        max_scenarios: max,
    }
}

fn sdur_config(min: u32, max: u32, tol: f64, from_month: u32) -> StochasticDurationConfig {
    StochasticDurationConfig {
        tolerance_years: tol,
        min_scenarios: min,
        max_scenarios: max,
        from_month,
        effective: None,
        key_rate: None,
    }
}

/// The outer economy at a firing, with a par curve for the
/// `derive_from_yield` deterministic leg. Leaked: the inputs borrow it
/// and a test fixture is not worth a lifetime parameter.
fn sdur_econ() -> &'static MonthlyEconomicData {
    Box::leak(Box::new(MonthlyEconomicData {
        month: 0,
        risk_free_rate: 0.04,
        credit_spread: 0.01,
        yield_curve: Some(YieldCurve::new(vec![(12, 0.04), (120, 0.04), (360, 0.04)])),
        factor_values: Some([0.02, 0.01, 0.005]),
        derived: Vec::new(),
        equity_return: None,
    }))
}

fn sdur_inputs<'i, 'a>(
    policies: &'i [PolicyStateEntry],
    configs: &'i HashMap<String, InnerLoopConfig<'a>>,
    sets: &'i HashMap<String, ScenarioSet>,
    parallel: bool,
) -> DurationPassInputs<'i, 'a> {
    sdur_inputs_at(
        policies,
        configs,
        sets,
        parallel,
        0,
        Box::leak(Box::default()),
    )
}

fn sdur_inputs_at<'i, 'a>(
    policies: &'i [PolicyStateEntry],
    configs: &'i HashMap<String, InnerLoopConfig<'a>>,
    sets: &'i HashMap<String, ScenarioSet>,
    parallel: bool,
    alm_month: u32,
    collector: &'i DiagnosticCollector,
) -> DurationPassInputs<'i, 'a> {
    DurationPassInputs {
        policies,
        inner_loop_configs: configs,
        stochastic_scenarios: sets,
        alm_month,
        valuation_date: TEST_START_DATE(),
        parallel,
        econ: sdur_econ(),
        block_id: "block_0",
        collector,
    }
}

/// REQ-201 / REQ-202: the per-scenario block duration is exactly the
/// accumulator's `Σ pv·d / Σ pv` over the per-policy pairs, and the pass
/// mean over two scenarios is their average.
#[test]
fn sdur_block_duration_is_the_pv_weighted_policy_durations() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, false);
    let policies = sdur_policies(2);
    let sets = sdur_sets(vec![
        sdur_scenario(0, 0.03, 0.03, None),
        sdur_scenario(1, 0.05, 0.05, None),
    ]);
    let orch = sdur_orchestrator();
    let inputs = sdur_inputs(&policies, &configs, &sets, false);
    let pass = orch.duration_pass_policies(&inputs);
    assert_eq!(pass.len(), 2);

    let mut block_durations = Vec::new();
    for (s, scenario) in sets[SDUR_PK].iter().enumerate() {
        let pairs: Vec<(f64, f64)> = pass
            .iter()
            .map(|p| {
                orch.project_under_scenario(
                    p,
                    actuarial_math::scenario::ScenarioView::Base(scenario),
                    0,
                )
                .expect("pair")
            })
            .collect();
        assert!(pairs.iter().all(|(pv, d)| *pv > 0.0 && *d > 0.0));
        assert_ne!(
            pairs[0].1, pairs[1].1,
            "distinct policies, distinct durations"
        );

        // Oracle: the existing accumulator identity over the pairs.
        let mut acc = LiabilityDurationAccumulator::default();
        for (pv, d) in &pairs {
            acc.observe(BEST_ESTIMATE_BASIS, Some(*d), *pv);
        }
        let expected = acc.resolve().unwrap();
        let by_hand =
            (pairs[0].0 * pairs[0].1 + pairs[1].0 * pairs[1].1) / (pairs[0].0 + pairs[1].0);
        assert!((expected - by_hand).abs() < 1e-12 * by_hand);

        let block = orch
            .block_duration_under_scenario(&pass, s, 0, false)
            .unwrap();
        assert_eq!(block.to_bits(), expected.to_bits(), "scenario {s}");
        block_durations.push(block);
    }

    let out = orch
        .compute_stochastic_liability_duration(&inputs, &sdur_rule(2, 2, 1e-9), None)
        .map(|o| o.macaulay)
        .unwrap();
    assert_eq!(out.scenarios_used, 2);
    let avg = (block_durations[0] + block_durations[1]) / 2.0;
    assert!(
        (out.mean - avg).abs() < 1e-12 * avg,
        "{} vs {avg}",
        out.mean
    );
}

/// REQ-203: the pass consumes the hoisted set and nothing else — two runs
/// on the same set are bitwise equal, and a set shorter than
/// `max_scenarios` is never extended (the missing scenarios are simply
/// not observations, REQ-207 shape).
#[test]
fn sdur_pass_reuses_the_hoisted_prefix_and_is_reproducible() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, false);
    let policies = sdur_policies(2);
    let sets = sdur_sets(vec![
        sdur_scenario(0, 0.03, 0.03, None),
        sdur_scenario(1, 0.06, 0.06, None),
    ]);
    let orch = sdur_orchestrator();
    let inputs = sdur_inputs(&policies, &configs, &sets, false);
    let rule = sdur_rule(2, 5, 1e-12);

    let a = orch
        .compute_stochastic_liability_duration(&inputs, &rule, None)
        .map(|o| o.macaulay)
        .unwrap();
    let b = orch
        .compute_stochastic_liability_duration(&inputs, &rule, None)
        .map(|o| o.macaulay)
        .unwrap();
    assert_eq!(a.mean.to_bits(), b.mean.to_bits());
    assert_eq!(a.scenarios_used, b.scenarios_used);
    // Two scenarios hoisted, budget five: two observations, unconverged.
    assert_eq!(a.scenarios_used, 2);
    assert!(!a.converged);
    assert_eq!(sets[SDUR_PK].len(), 2, "the hoisted set is never extended");
}

/// REQ-204 / NFR-002: on a converging set the pass stops at
/// `min_scenarios` and evaluates no further scenario — six identical
/// scenarios, tolerance met at two.
#[test]
fn sdur_pass_stops_early_on_a_converging_set() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, false);
    let policies = sdur_policies(2);
    let sets = sdur_sets((0..6).map(|i| sdur_scenario(i, 0.04, 0.04, None)).collect());
    let orch = sdur_orchestrator();
    let inputs = sdur_inputs(&policies, &configs, &sets, false);
    let out = orch
        .compute_stochastic_liability_duration(&inputs, &sdur_rule(2, 6, 0.05), None)
        .map(|o| o.macaulay)
        .unwrap();
    assert!(out.converged);
    assert_eq!(out.scenarios_used, 2);
    assert!(out.scenarios_used < 6);
    assert_eq!(out.standard_error, Some(0.0));
}

/// `spec/inforce-threshold` FR-2: a policy leaving the books releases what
/// it still holds, so the account value stops simply ceasing to appear.
#[test]
fn a_departing_policy_releases_what_it_holds() {
    let mut state = PolicyState::with_details(0.0, 100_000.0, 45);
    state.account_value = 40_000.0;
    state.inforce = 0.3;
    state.policy_month = 97;

    let (held, period) = departure_period(&state, state.policy_month);
    assert!((held - 12_000.0).abs() < 1e-9, "40,000 × 0.3");
    assert_eq!(period.month, 97);
    assert!((period.av_released_at_lapse - 12_000.0).abs() < 1e-9);
    assert_eq!(period.bom_inforce, 0.3);
    // Nothing else is invented on the way out: no benefit, no charge, no
    // premium. The release is a movement between the company's own
    // accounts.
    assert_eq!(period.surrender_benefits, 0.0);
    assert_eq!(period.death_claims, 0.0);
    assert_eq!(period.premium, 0.0);
    assert_eq!(period.eom_inforce, 0.0);

    // A policy underwater on its charges holds nothing to release.
    state.account_value = -250.0;
    let (held, period) = departure_period(&state, 97);
    assert_eq!(held, 0.0);
    assert_eq!(period.av_released_at_lapse, 0.0);
}

/// `spec/ul-loans` REQ-404: a departing policy's loan leaves the asset
/// with it, and no benefit is paid to settle it, so the whole loan is a
/// loss. Owed 2,000 (1,900 plus 100 accrued) on 0.5 of a policy: 1,000.
#[test]
fn a_negative_av_departure_releases_its_loan_as_a_loss() {
    let mut state = PolicyState::with_details(0.0, 100_000.0, 45);
    state.account_value = -250.0;
    state.inforce = 0.5;
    state.loan_state = Some(flexible_engine::LoanState {
        loan_balance: 1_900.0,
        accrued_interest: 100.0,
        ..Default::default()
    });
    let (_, period) = departure_period(&state, 40);
    assert_eq!(
        period.loan_released_at_surrender, 1_000.0,
        "it leaves the asset"
    );
    assert_eq!(period.loan_loss, 1_000.0, "and nothing paid settles it");
    assert_eq!(period.surrender_benefits, 0.0);

    state.loan_state = None;
    let (_, period) = departure_period(&state, 40);
    assert_eq!(
        (period.loan_released_at_surrender, period.loan_loss),
        (0.0, 0.0)
    );
}

/// REQ-208: the weight is the inforce-scaled PV — scaling inforce scales
/// it — and a single-policy block's duration is unchanged by it. (0.8
/// rather than 0.5: `PolicyState::is_inforce` is `inforce > 0.5`.)
#[test]
fn sdur_scaling_inforce_scales_the_weight_not_the_duration() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, false);
    let sets = sdur_sets(vec![sdur_scenario(0, 0.04, 0.04, None)]);
    let orch = sdur_orchestrator();
    let full = sdur_policies(1);
    let mut half = sdur_policies(1);
    half[0].state.inforce = 0.8;

    let pair = |pols: &[PolicyStateEntry]| {
        let inputs = sdur_inputs(pols, &configs, &sets, false);
        let pass = orch.duration_pass_policies(&inputs);
        orch.project_under_scenario(
            &pass[0],
            actuarial_math::scenario::ScenarioView::Base(&sets[SDUR_PK][0]),
            0,
        )
        .unwrap()
    };
    let (pv_full, d_full) = pair(&full);
    let (pv_half, d_half) = pair(&half);
    assert!((pv_half - 0.8 * pv_full).abs() < 1e-12 * pv_full);
    assert_eq!(d_full.to_bits(), d_half.to_bits());

    let mean = |pols: &[PolicyStateEntry]| {
        let inputs = sdur_inputs(pols, &configs, &sets, false);
        orch.compute_stochastic_liability_duration(&inputs, &sdur_rule(2, 1, 1.0), None)
            .map(|o| o.macaulay)
            .unwrap()
            .mean
    };
    let (m_full, m_half) = (mean(&full), mean(&half));
    assert!((m_full - m_half).abs() < 1e-12 * m_full);
}

/// REQ-205: under a `derive_from_yield` basis each scenario is discounted
/// along its own curve — two scenarios with the same short rate (same
/// cash flows) but different par curves give different durations, higher
/// rates shorter. Under a flat basis the same pair is identical.
#[test]
fn sdur_derive_basis_discounts_each_scenario_along_its_own_curve() {
    let mortality = test_mortality();
    let policies = sdur_policies(2);
    let sets = sdur_sets(vec![
        sdur_scenario(0, 0.04, 0.02, None),
        sdur_scenario(1, 0.04, 0.08, None),
    ]);
    let orch = sdur_orchestrator();

    let derive_cfg = sdur_configs(&mortality, true);
    let inputs = sdur_inputs(&policies, &derive_cfg, &sets, false);
    let pass = orch.duration_pass_policies(&inputs);
    let d_low = orch
        .block_duration_under_scenario(&pass, 0, 0, false)
        .unwrap();
    let d_high = orch
        .block_duration_under_scenario(&pass, 1, 0, false)
        .unwrap();
    assert!(
        d_high < d_low,
        "higher rates ⇒ shorter duration: {d_high} vs {d_low}"
    );

    let flat_cfg = sdur_configs(&mortality, false);
    let inputs = sdur_inputs(&policies, &flat_cfg, &sets, false);
    let pass = orch.duration_pass_policies(&inputs);
    let f0 = orch
        .block_duration_under_scenario(&pass, 0, 0, false)
        .unwrap();
    let f1 = orch
        .block_duration_under_scenario(&pass, 1, 0, false)
        .unwrap();
    assert_eq!(
        f0.to_bits(),
        f1.to_bits(),
        "flat basis: the curve is not the scenario's"
    );
}

/// REQ-206: a VUL policy's duration responds to the scenario's asset-class
/// returns (credited through the shared scenario-assumption helper).
#[test]
fn sdur_vul_duration_responds_to_scenario_asset_class_returns() {
    use flexible_engine::{AssetClass, VulReturnAssumption};
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, false);
    let mut policies = sdur_policies(1);
    policies[0].vul_returns = Some(VulReturnAssumption::Deterministic {
        allocations: HashMap::from([(AssetClass::Equity, 1.0)]),
        returns: HashMap::from([(AssetClass::Equity, 0.04)]),
    });
    let sets = sdur_sets(vec![
        sdur_scenario(0, 0.04, 0.04, Some(0.012)),
        sdur_scenario(1, 0.04, 0.04, Some(-0.008)),
    ]);
    let orch = sdur_orchestrator();
    let inputs = sdur_inputs(&policies, &configs, &sets, false);
    let pass = orch.duration_pass_policies(&inputs);
    let up = orch
        .block_duration_under_scenario(&pass, 0, 0, false)
        .unwrap();
    let down = orch
        .block_duration_under_scenario(&pass, 1, 0, false)
        .unwrap();
    assert_ne!(
        up.to_bits(),
        down.to_bits(),
        "returns must move the duration"
    );
}

/// REQ-209 / NFR-003: the sequential and parallel inner walks agree
/// bitwise, and a repeat run does too.
#[test]
fn sdur_sequential_and_parallel_walks_agree_bitwise() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, false);
    let policies = sdur_policies(3);
    let sets = sdur_sets(vec![
        sdur_scenario(0, 0.03, 0.03, None),
        sdur_scenario(1, 0.05, 0.05, None),
        sdur_scenario(2, 0.04, 0.04, None),
    ]);
    let orch = sdur_orchestrator();
    let rule = sdur_rule(2, 3, 1e-12);
    let seq = orch
        .compute_stochastic_liability_duration(
            &sdur_inputs(&policies, &configs, &sets, false),
            &rule,
            None,
        )
        .map(|o| o.macaulay)
        .unwrap();
    let par = orch
        .compute_stochastic_liability_duration(
            &sdur_inputs(&policies, &configs, &sets, true),
            &rule,
            None,
        )
        .map(|o| o.macaulay)
        .unwrap();
    assert_eq!(seq.mean.to_bits(), par.mean.to_bits());
    assert_eq!(seq.scenarios_used, par.scenarios_used);
    assert_eq!(seq.scenarios_used, 3);
    let again = orch
        .compute_stochastic_liability_duration(
            &sdur_inputs(&policies, &configs, &sets, true),
            &rule,
            None,
        )
        .map(|o| o.macaulay)
        .unwrap();
    assert_eq!(par.mean.to_bits(), again.mean.to_bits());
}

/// NFR-001 shape: without a rule the seam writes the deterministic value
/// untouched; with a rule but nothing eligible it does the same.
#[test]
fn sdur_unconfigured_seam_writes_the_deterministic_value() {
    let mortality = test_mortality();
    let mut configs = sdur_configs(&mortality, false);
    let policies = sdur_policies(1);
    let sets = sdur_sets(vec![sdur_scenario(0, 0.04, 0.04, None)]);

    let plain = sdur_orchestrator();
    let inputs = sdur_inputs(&policies, &configs, &sets, false);
    assert_eq!(
        plain.resolve_block_liability_duration(&inputs, Some(7.5)).0,
        Some(7.5)
    );
    assert_eq!(
        plain.resolve_block_liability_duration(&inputs, None).0,
        None
    );

    // Configured, but the product is not stochastic ⇒ nothing eligible.
    configs.get_mut(SDUR_PK).unwrap().stochastic = None;
    let inputs = sdur_inputs(&policies, &configs, &sets, false);
    let configured = sdur_orchestrator().with_stochastic_duration(sdur_config(2, 4, 0.05, 0));
    assert_eq!(
        configured
            .resolve_block_liability_duration(&inputs, Some(7.5))
            .0,
        Some(7.5)
    );
}

/// End to end through the reserve seam: a stochastic run writes no
/// liability duration today (gap G-1); with the rule set, the firing
/// runs the pass over the hoisted CIR scenario set and writes its mean,
/// identically from the sequential and parallel seams.
#[test]
fn sdur_stochastic_run_writes_the_pass_mean_through_both_seams() {
    let mortality = test_mortality();
    let econ = EconomicScenario {
        months: (0..3)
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
        projection_months: 3,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(
        SDUR_PK.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04),
    );

    let run = |cfg: Option<StochasticDurationConfig>, parallel: bool| -> Option<f64> {
        let products = HashMap::from([(
            SDUR_PK.to_string(),
            Arc::new(BlockProduct::from(test_product(SDUR_PK))),
        )]);
        let parallel_cfg = if parallel {
            AlmParallelConfig {
                block_parallel_threshold: usize::MAX,
                policy_parallel_threshold: 1,
            }
        } else {
            AlmParallelConfig::sequential()
        };
        let mut orch = AlmOrchestrator::with_parallel_config(products, parallel_cfg);
        if let Some(c) = cfg {
            orch = orch.with_stochastic_duration(c);
        }
        let configs = sdur_configs(&mortality, false);
        let mut blocks = vec![test_block("block_0", SDUR_PK, 2)];
        blocks[0].policies = sdur_policies(2);
        let _ = orch.run(
            &mut blocks,
            &config,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            Some(&configs),
            None,
        );
        blocks[0].asset_portfolio.liability_duration
    };

    assert_eq!(
        run(None, false),
        None,
        "G-1: no duration on a stochastic run today"
    );
    let seq = run(Some(sdur_config(2, 8, 1e-12, 0)), false).expect("the pass writes its mean");
    let par = run(Some(sdur_config(2, 8, 1e-12, 0)), true).expect("parallel seam too");
    assert!(seq > 0.0 && seq.is_finite());
    assert_eq!(seq.to_bits(), par.to_bits());
}

// ── stochastic-liability-duration PR-3: handover, write-back, surfacing ──

/// A stochastic ALM run fixture: `months` months, CIR factor state on the
/// outer economy (so the reserve firing generates the inner scenario set),
/// the best-estimate basis on the cash-flow method with an Annual firing.
/// Returns the diagnostics and the final portfolio liability duration.
fn sdur_run(
    cfg: Option<StochasticDurationConfig>,
    months: u32,
    parallel: bool,
) -> (Vec<crate::diagnostics::Diagnostic>, Option<f64>) {
    sdur_run_with(cfg, months, parallel, false)
}

/// `derive` switches the best-estimate basis to `derive_from_yield`, which
/// the par-shift effective leg requires (REQ-419).
fn sdur_run_with(
    cfg: Option<StochasticDurationConfig>,
    months: u32,
    parallel: bool,
    derive: bool,
) -> (Vec<crate::diagnostics::Diagnostic>, Option<f64>) {
    let mortality = test_mortality();
    let econ = EconomicScenario {
        months: (0..months)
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
        projection_months: months,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(
        SDUR_PK.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04),
    );

    let products = HashMap::from([(
        SDUR_PK.to_string(),
        Arc::new(BlockProduct::from(test_product(SDUR_PK))),
    )]);
    let parallel_cfg = if parallel {
        AlmParallelConfig {
            block_parallel_threshold: usize::MAX,
            policy_parallel_threshold: 1,
        }
    } else {
        AlmParallelConfig::sequential()
    };
    let mut orch = AlmOrchestrator::with_parallel_config(products, parallel_cfg);
    orch.set_effective_duration(cfg.as_ref().and_then(|c| c.effective));
    orch.set_stochastic_duration(cfg);
    let configs = sdur_configs(&mortality, derive);
    let mut blocks = vec![test_block("block_0", SDUR_PK, 2)];
    blocks[0].policies = sdur_policies(2);
    let result = orch.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&configs),
        None,
    );
    (
        result.diagnostics,
        blocks[0].asset_portfolio.liability_duration,
    )
}

fn sdur_resolved(diags: &[crate::diagnostics::Diagnostic]) -> Vec<(u32, String)> {
    diags
        .iter()
        .filter(|d| {
            d.category == crate::diagnostics::DiagnosticCategory::StochasticDurationResolved
        })
        .map(|d| (d.context.month.unwrap(), d.message.clone()))
        .collect()
}

fn sdur_field(message: &str, key: &str) -> String {
    message
        .split_whitespace()
        .find_map(|kv| kv.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("no `{key}=` in {message}"))
        .to_string()
}

/// REQ-303 (gap G-1): a stochastic run with the block configured carries
/// a liability duration after its first firing — the deterministic value
/// when the handover has not happened (`from_month` past the run) —
/// where today it carries none. REQ-302: unconfigured, nothing is written
/// and no diagnostic is emitted.
#[test]
fn sdur_configured_stochastic_run_has_a_deterministic_duration_before_handover() {
    let (diags, none) = sdur_run(None, 2, false);
    assert_eq!(none, None, "G-1 today: no duration on a stochastic run");
    assert!(sdur_resolved(&diags).is_empty());

    let (diags, det) = sdur_run(Some(sdur_config(2, 8, 1e-12, 100)), 2, false);
    let det = det.expect("REQ-303: the deterministic value exists in a stochastic run");
    assert!(det > 0.0 && det.is_finite());
    let resolved = sdur_resolved(&diags);
    assert_eq!(
        resolved.len(),
        1,
        "one Annual firing at month 0: {resolved:?}"
    );
    let (month, msg) = &resolved[0];
    assert_eq!(*month, 0);
    assert_eq!(sdur_field(msg, "written"), "deterministic");
    assert_eq!(sdur_field(msg, "stochastic_mean"), "none");
    assert_eq!(
        sdur_field(msg, "deterministic").parse::<f64>().unwrap(),
        det
    );
}

/// REQ-304 / REQ-306 / REQ-307: with `from_month = 12` and Annual firings,
/// the month-0 firing writes the deterministic value and the month-12
/// firing the stochastic mean; the two differ on the fixture; each firing
/// emits one diagnostic carrying both values and every field; the value
/// written is exactly the one on the portfolio afterwards.
#[test]
fn sdur_handover_writes_deterministic_then_stochastic() {
    let (diags, final_value) = sdur_run(Some(sdur_config(2, 8, 1e-12, 12)), 13, false);
    let resolved = sdur_resolved(&diags);
    assert_eq!(
        resolved.len(),
        2,
        "firings at months 0 and 12: {resolved:?}"
    );

    let (m0, msg0) = &resolved[0];
    assert_eq!(*m0, 0);
    assert_eq!(sdur_field(msg0, "written"), "deterministic");
    assert_eq!(sdur_field(msg0, "stochastic_mean"), "none");

    let (m12, msg12) = &resolved[1];
    assert_eq!(*m12, 12);
    assert_eq!(sdur_field(msg12, "written"), "stochastic");
    let det12: f64 = sdur_field(msg12, "deterministic").parse().unwrap();
    let mean12: f64 = sdur_field(msg12, "stochastic_mean").parse().unwrap();
    let se12: f64 = sdur_field(msg12, "standard_error").parse().unwrap();
    let used12: u32 = sdur_field(msg12, "scenarios_used").parse().unwrap();
    assert_ne!(
        det12.to_bits(),
        mean12.to_bits(),
        "the pair must differ on the fixture"
    );
    assert!(se12 >= 0.0 && (2..=8).contains(&used12));
    assert!(matches!(
        sdur_field(msg12, "converged").as_str(),
        "true" | "false"
    ));

    // The portfolio carries the month-12 stochastic mean, exactly.
    assert_eq!(final_value.map(f64::to_bits), Some(mean12.to_bits()));
}

/// REQ-305 (D-4): an unattainable tolerance runs the pass to
/// `max_scenarios`, the mean is still written, and the diagnostic flags
/// `converged=false`.
#[test]
fn sdur_unconverged_pass_writes_the_mean_and_flags_it() {
    let (diags, value) = sdur_run(Some(sdur_config(2, 4, 1e-15, 0)), 1, false);
    let resolved = sdur_resolved(&diags);
    assert_eq!(resolved.len(), 1);
    let (_, msg) = &resolved[0];
    assert_eq!(sdur_field(msg, "written"), "stochastic");
    assert_eq!(sdur_field(msg, "converged"), "false");
    assert_eq!(sdur_field(msg, "scenarios_used"), "4");
    let mean: f64 = sdur_field(msg, "stochastic_mean").parse().unwrap();
    assert_eq!(value.map(f64::to_bits), Some(mean.to_bits()));
}

/// NFR-003 through the seams: the parallel run resolves the same value
/// and emits the same diagnostic text.
#[test]
fn sdur_handover_is_identical_across_seams() {
    let cfg = Some(sdur_config(2, 8, 1e-12, 0));
    let (d_seq, v_seq) = sdur_run(cfg.clone(), 1, false);
    let (d_par, v_par) = sdur_run(cfg, 1, true);
    assert_eq!(v_seq.map(f64::to_bits), v_par.map(f64::to_bits));
    assert_eq!(sdur_resolved(&d_seq), sdur_resolved(&d_par));
}

/// REQ-306 (T-3.7, assertion only — the R6 write-back position is
/// inherited): the firing month's purchases use the ladder chosen before
/// the firing wrote the stochastic duration; the tilt shows in the
/// following month's purchases. Default ladder 24mo (asset duration ≈ 2y)
/// against a liability duration of several years ⇒ `lengthen` (360mo)
/// from month 1.
#[test]
fn sdur_tilt_takes_effect_the_month_after_the_firing() {
    let mortality = test_mortality();
    let ladder = |tenor: u32| {
        vec![AllocationBucket {
            tenor_months: tenor,
            weight: 1.0,
            label: None,
            class: None,
        }]
    };
    let dynamic = DynamicStrategyConfig {
        rules: vec![],
        duration_targeting: Some(DurationTargeting {
            statistic: Default::default(),
            band: 0.5,
            lengthen: ladder(360),
            shorten: ladder(12),
            stochastic: Some(sdur_config(2, 8, 1e-12, 0)),
        }),
        krd_immunization: None,
    };
    let model: Box<dyn AssetModel> = Box::new(
        BondPortfolioAssetModel::new()
            .with_strategy(ReinvestmentStrategy {
                cash_target: CashTargetMethod::Fixed(0.0),
                allocation: ladder(24),
                purchase_rating: "1".to_string(),
                purchase_asset_class: "Corporate".to_string(),
                minimum_cash: 0.0,
            })
            .with_dynamic(dynamic),
    );
    let curve_nodes = vec![
        (12u32, 0.03),
        (60u32, 0.035),
        (120u32, 0.04),
        (360u32, 0.045),
    ];
    let econ = EconomicScenario {
        months: (0..3)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: Some(YieldCurve::new(curve_nodes.clone())),
                factor_values: Some([0.02, 0.01, 0.005]),
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    };
    let config = AlmRunConfig {
        projection_months: 3,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), model);
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut abp = HashMap::new();
    abp.insert(
        SDUR_PK.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04),
    );

    let products = HashMap::from([(
        SDUR_PK.to_string(),
        Arc::new(BlockProduct::from(test_product(SDUR_PK))),
    )]);
    let mut orch = AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
    orch.set_stochastic_duration(Some(sdur_config(2, 8, 1e-12, 0)));
    let configs = sdur_configs(&mortality, false);
    let mut blocks = vec![test_block("block_0", SDUR_PK, 3)];
    blocks[0].policies = sdur_policies(3);
    // Two paid-up policies carry the duration (a premium-paying policy's
    // reprojected net liability is negative, so the pass omits it); the
    // third pays premium so month 1 has cash to invest.
    blocks[0].policies[2].overrides.annual_premium = 12_000.0;
    blocks[0].asset_portfolio.cash = 100_000.0;
    let result = orch.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &abp,
        Some(&configs),
        None,
    );

    let written = blocks[0]
        .asset_portfolio
        .liability_duration
        .expect("the month-0 firing wrote the stochastic mean");
    assert!(
        written > 2.5,
        "fixture needs a gap beyond the band: {written}"
    );
    assert_eq!(sdur_resolved(&result.diagnostics).len(), 1);

    let bonds = &blocks[0].asset_portfolio.bonds;
    let month0: Vec<_> = bonds.iter().filter(|b| b.purchase_month == 0).collect();
    let month1: Vec<_> = bonds.iter().filter(|b| b.purchase_month == 1).collect();
    assert!(month0.is_empty(), "the inception month makes no purchases");
    assert!(!month1.is_empty(), "the first purchase follows the firing");
    assert!(
        month1.iter().all(|b| b.remaining_months >= 300),
        "month 1 buys the lengthen ladder: {:?}",
        month1
            .iter()
            .map(|b| b.remaining_months)
            .collect::<Vec<_>>()
    );
}
// ── stochastic-effective-duration PR-2: the par-shifted legs ──

/// REQ-412: the pair moves every par tenor of every month by exactly ±dy,
/// carries the shift into the short rate, and leaves the hoisted scenario
/// alone.
#[test]
fn edur_par_shift_moves_every_tenor_and_leaves_the_source_alone() {
    let base = sdur_scenario(0, 0.04, 0.04, None);
    let (down, up) = par_shifted_pair(&base, 10.0);
    let dy = 0.001;

    for (m, month) in base.months.iter().enumerate() {
        let dm = down.as_view().month(m).unwrap();
        let um = up.as_view().month(m).unwrap();
        for (i, &(tenor, rate)) in month.yield_curve.iter().enumerate() {
            let d_pt = dm.yield_curve_point(i).unwrap();
            let u_pt = um.yield_curve_point(i).unwrap();
            assert_eq!(d_pt.0, tenor, "tenor order");
            assert!((d_pt.1 - (rate - dy)).abs() < 1e-15);
            assert!((u_pt.1 - (rate + dy)).abs() < 1e-15);
        }
    }

    // Source untouched — `GeneratedScenario` has no `PartialEq`, so compare
    // the fields the shift would have moved.
    assert!(
        base.months
            .iter()
            .all(|m| m.risk_free_rate == 0.04 && m.yield_curve.iter().all(|&(_, r)| r == 0.04)),
        "the hoisted scenario must survive the shift unmutated"
    );
}

/// REQ-412, the trap: `TreasuryRateShock::apply` ends by *replacing* each
/// month's `risk_free_rate` with the shifted shortest tenor. In a generated
/// path the short rate and the shortest curve tenor are different
/// quantities, so that would hand both shifted legs a credited rate the
/// base leg never saw — a level shift in the denominator of a ratio whose
/// numerator is worth `2·dy`. `par_shifted_pair` restores `base ± dy`.
#[test]
fn edur_par_shift_shifts_the_short_rate_rather_than_re_deriving_it() {
    // Short rate 2%, curve 4% — deliberately unequal, as a CIR path's
    // instantaneous short rate and its shortest model yield are.
    let base = sdur_scenario(0, 0.02, 0.04, None);
    let (down, up) = par_shifted_pair(&base, 10.0);

    for m in 0..base.months.len() {
        let d_rf = down.as_view().month(m).unwrap().risk_free_rate();
        let u_rf = up.as_view().month(m).unwrap().risk_free_rate();
        assert!(
            (d_rf - 0.019).abs() < 1e-15,
            "month {m}: short rate must be base − dy, got {d_rf}"
        );
        assert!(
            (u_rf - 0.021).abs() < 1e-15,
            "month {m}: short rate must be base + dy, got {u_rf}"
        );
        // Not the shifted shortest tenor, which would be 0.039.
        assert!((d_rf - 0.039).abs() > 1e-6);
    }
}

/// REQ-412: the shifted tenor set is the union across months, so a curve
/// that gains a tenor part-way through the path has that tenor shifted too.
#[test]
fn edur_par_shift_covers_tenors_that_appear_only_in_later_months() {
    let mut base = sdur_scenario(0, 0.04, 0.04, None);
    // A tenor that exists only from month 100 on.
    for month in base.months.iter_mut().skip(100) {
        month.yield_curve.push((600, 0.05));
    }
    let (down, up) = par_shifted_pair(&base, 10.0);

    let late_down = down
        .as_view()
        .month(150)
        .unwrap()
        .yield_curve_iter()
        .last()
        .unwrap();
    let late_up = up
        .as_view()
        .month(150)
        .unwrap()
        .yield_curve_iter()
        .last()
        .unwrap();
    assert_eq!(late_down.0, 600);
    assert!((late_down.1 - 0.049).abs() < 1e-15, "{late_down:?}");
    assert!((late_up.1 - 0.051).abs() < 1e-15, "{late_up:?}");
}
/// REQ-413: the credit spread is a property of the basis and the run, not
/// of the scenario. Two scenarios identical but for their `credit_spread`
/// field discount identically, so the three legs cannot drift apart on
/// spread — the shift moves Treasury par rates and only those.
#[test]
fn edur_discount_spread_comes_from_config_not_from_the_path() {
    let mortality = test_mortality();
    let valuation = sdur_best_estimate(&mortality, true);
    let orch = sdur_orchestrator();

    let mut wide = sdur_scenario(0, 0.04, 0.04, None);
    for m in wide.months.iter_mut() {
        m.credit_spread = 0.05;
    }
    let narrow = sdur_scenario(0, 0.04, 0.04, None);
    assert_ne!(narrow.months[0].credit_spread, wide.months[0].credit_spread);

    let a = orch
        .per_scenario_discount(
            &valuation,
            actuarial_math::scenario::ScenarioView::Base(&narrow),
            0,
        )
        .unwrap()
        .expect("derive basis yields a curve");
    let b = orch
        .per_scenario_discount(
            &valuation,
            actuarial_math::scenario::ScenarioView::Base(&wide),
            0,
        )
        .unwrap()
        .expect("derive basis yields a curve");
    for offset in [0, 12, 60, 119] {
        assert_eq!(
            a.discount_factor_at_offset(offset).to_bits(),
            b.discount_factor_at_offset(offset).to_bits(),
            "offset {offset}"
        );
    }
}

/// REQ-413 companion: the par shift leaves `credit_spread` alone, so the
/// legs enter `resolve_derive_discount` with the same spread the base leg
/// used and differ only in the par rates.
#[test]
fn edur_par_shift_leaves_the_credit_spread_alone() {
    let base = sdur_scenario(0, 0.04, 0.04, None);
    let (down, up) = par_shifted_pair(&base, 10.0);
    for (m, month) in base.months.iter().enumerate() {
        assert_eq!(
            down.as_view().month(m).unwrap().credit_spread(),
            month.credit_spread
        );
        assert_eq!(
            up.as_view().month(m).unwrap().credit_spread(),
            month.credit_spread
        );
    }
}
fn edur_cfg(bp: f64) -> EffectiveDurationConfig {
    EffectiveDurationConfig { par_shift_bp: bp }
}

/// A scenario with no months: `per_scenario_discount` errors on it, so any
/// leg projected against it fails. Used to fail a *shifted* leg while the
/// base leg stands.
fn edur_broken_scenario() -> actuarial_math::scenario::generator::GeneratedScenario {
    actuarial_math::scenario::generator::GeneratedScenario {
        scenario_index: 0,
        months: Vec::new(),
    }
}

/// REQ-414: one shifted pair per product key per scenario index — `k`
/// policies on one key share it, so the cost is 2 clones and not `2k`.
#[test]
fn edur_shifted_pair_is_built_once_per_product_key() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(4);
    let sets = sdur_sets(vec![sdur_scenario(0, 0.04, 0.04, None)]);
    let orch = sdur_orchestrator();
    let inputs = sdur_inputs(&policies, &configs, &sets, false);
    let pass = orch.duration_pass_policies(&inputs);
    assert_eq!(pass.len(), 4);

    let sets = AlmOrchestrator::shifted_sets_for_scenario(&pass, 0, 10.0);
    assert_eq!(sets.len(), 1, "four policies, one product key, one pair");
    assert!(sets.contains_key(SDUR_PK));
}

/// REQ-417: the three legs differ in the scenario and in nothing else. At a
/// zero shift the two clones *are* the base scenario, so all three PVs must
/// come back bit-identical — which they can only do if the legs share the
/// valuation, the scenario assumptions and the valuation-date adjustment.
#[test]
fn edur_legs_differ_only_by_the_shift() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(2);
    let sets = sdur_sets(vec![sdur_scenario(0, 0.04, 0.04, None)]);
    let orch = sdur_orchestrator();
    let inputs = sdur_inputs(&policies, &configs, &sets, false);
    let pass = orch.duration_pass_policies(&inputs);

    let pair = par_shifted_pair(&sets[SDUR_PK][0], 0.0);
    for p in &pass {
        let stats = orch
            .policy_stats_under_scenario(p, 0, 0, Some(&pair))
            .expect("base leg projects");
        let (down, up) = stats.shifted.expect("both shifted legs project");
        assert_eq!(down.to_bits(), stats.pv_base.to_bits());
        assert_eq!(up.to_bits(), stats.pv_base.to_bits());
    }
}

/// REQ-411 / REQ-415: the block value is the central difference of the
/// three PV sums, and that is identically the `pv_base`-weighted mean of
/// the per-policy durations — the identity that lets the pass skip an
/// aggregate cash-flow carrier.
#[test]
fn edur_block_value_is_the_sums_and_the_pv_weighted_mean_alike() {
    use flexible_engine::duration_stats::central_difference_duration;

    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(3);
    let sets = sdur_sets(vec![sdur_scenario(0, 0.04, 0.04, None)]);
    let orch = sdur_orchestrator();
    let inputs = sdur_inputs(&policies, &configs, &sets, false);
    let pass = orch.duration_pass_policies(&inputs);
    let cfg = edur_cfg(10.0);
    let pair = par_shifted_pair(&sets[SDUR_PK][0], cfg.par_shift_bp);

    let legs: Vec<(f64, f64, f64)> = pass
        .iter()
        .map(|p| {
            let st = orch
                .policy_stats_under_scenario(p, 0, 0, Some(&pair))
                .expect("stats");
            let (d, u) = st.shifted.expect("shifted legs");
            (st.pv_base, d, u)
        })
        .collect();

    // Rates up, PV down: a paid-up block is net outgo.
    for (base, down, up) in &legs {
        assert!(down > base && base > up, "{down} > {base} > {up}");
    }

    let sum = |f: fn(&(f64, f64, f64)) -> f64| legs.iter().map(f).sum::<f64>();
    let by_sums =
        central_difference_duration(sum(|l| l.1), sum(|l| l.2), sum(|l| l.0), cfg.dy()).unwrap();

    // Same number the other way round: PV-weight the per-policy durations.
    let weighted: f64 = legs
        .iter()
        .map(|l| l.0 * central_difference_duration(l.1, l.2, l.0, cfg.dy()).unwrap())
        .sum::<f64>()
        / sum(|l| l.0);
    assert!(
        (by_sums - weighted).abs() <= 1e-12 * weighted.abs(),
        "{by_sums} vs {weighted}"
    );

    let block = orch.block_stats_under_scenario(&pass, 0, 0, false, Some(&cfg));
    assert_eq!(block.effective.unwrap().to_bits(), by_sums.to_bits());
    assert!(block.macaulay.is_some(), "the Macaulay leg is untouched");
    assert!(block.effective.unwrap() > 0.0);
}

/// REQ-416: a policy whose shifted legs fail keeps contributing to the
/// Macaulay statistic and drops out of the effective one — the scenario is
/// skipped for the effective mean alone. A diagnostic must never be able to
/// remove a policy from the value R6 consumes.
#[test]
fn edur_failed_shifted_leg_drops_the_effective_statistic_only() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(1);
    let sets = sdur_sets(vec![sdur_scenario(0, 0.04, 0.04, None)]);
    let orch = sdur_orchestrator();
    let inputs = sdur_inputs(&policies, &configs, &sets, false);
    let pass = orch.duration_pass_policies(&inputs);

    let empty = edur_broken_scenario();
    let noop = actuarial_math::scenario::TreasuryRateShock::default();
    let broken = (
        actuarial_math::scenario::ShockedScenario::new(&empty, &noop),
        actuarial_math::scenario::ShockedScenario::new(&empty, &noop),
    );
    let stats = orch
        .policy_stats_under_scenario(&pass[0], 0, 0, Some(&broken))
        .expect("the base leg still projects");
    assert!(stats.pv_base > 0.0);
    assert!(stats.macaulay > 0.0);
    assert!(stats.shifted.is_none(), "both shifted legs failed");

    // And a non-positive base is a no-op in the effective accumulator, the
    // same rule the Macaulay accumulator applies to its weights.
    let mut acc = EffectivePvAccumulator::default();
    acc.observe(0.0, 10.0, -10.0);
    acc.observe(-5.0, 10.0, -10.0);
    assert_eq!(acc, EffectivePvAccumulator::default());
    assert_eq!(acc.resolve(0.001), None);
}

/// NFR-401 / REQ-422 — the claim the whole feature rests on: turning the
/// effective leg on changes neither the written duration nor the scenarios
/// consumed. Bitwise, not "close".
#[test]
fn edur_leg_does_not_move_the_macaulay_answer() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(2);
    let sets = sdur_sets(vec![
        sdur_scenario(0, 0.03, 0.03, None),
        sdur_scenario(1, 0.05, 0.05, None),
        sdur_scenario(2, 0.04, 0.04, None),
    ]);
    let orch = sdur_orchestrator();
    let inputs = sdur_inputs(&policies, &configs, &sets, false);
    let rule = sdur_rule(2, 3, 1e-12);

    let without = orch
        .compute_stochastic_liability_duration(&inputs, &rule, None)
        .unwrap();
    let with = orch
        .compute_stochastic_liability_duration(&inputs, &rule, Some(&edur_cfg(10.0)))
        .unwrap();

    assert_eq!(
        without.macaulay.mean.to_bits(),
        with.macaulay.mean.to_bits(),
        "the written duration must not move"
    );
    assert_eq!(
        without.macaulay.scenarios_used,
        with.macaulay.scenarios_used
    );
    assert_eq!(without.macaulay.converged, with.macaulay.converged);
    assert!(without.effective.is_none());
    assert!(
        with.effective.is_some(),
        "and the new statistic is reported"
    );
}

/// REQ-418: the effective statistic carries its own count, standard error
/// and convergence flag, evaluated against the same rule at the stop the
/// Macaulay mean chose.
#[test]
fn edur_outcome_reports_its_own_convergence() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(2);
    let sets = sdur_sets(vec![
        sdur_scenario(0, 0.03, 0.03, None),
        sdur_scenario(1, 0.05, 0.05, None),
        sdur_scenario(2, 0.04, 0.04, None),
    ]);
    let orch = sdur_orchestrator();
    let inputs = sdur_inputs(&policies, &configs, &sets, false);

    // An unattainable tolerance: neither statistic converges, both run to
    // the budget, and both say so independently.
    let out = orch
        .compute_stochastic_liability_duration(
            &inputs,
            &sdur_rule(2, 3, 1e-15),
            Some(&edur_cfg(10.0)),
        )
        .unwrap();
    assert!(!out.macaulay.converged);
    assert_eq!(out.macaulay.scenarios_used, 3);
    let eff = out.effective.unwrap();
    assert!(!eff.converged);
    assert_eq!(eff.scenarios_used, 3);
    assert!(eff.standard_error.unwrap() > 0.0);
    assert!(eff.mean > 0.0);
}

/// REQ-419: a basis that does not discount `derive_from_yield` refuses the
/// leg with one Warning, and leaves the Macaulay pass alone.
#[test]
fn edur_non_derive_basis_refuses_the_leg() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, false); // flat discount
    let policies = sdur_policies(2);
    let sets = sdur_sets(vec![
        sdur_scenario(0, 0.03, 0.03, None),
        sdur_scenario(1, 0.05, 0.05, None),
    ]);
    let orch = sdur_orchestrator();
    let collector = DiagnosticCollector::default();
    let inputs = sdur_inputs_at(&policies, &configs, &sets, false, 0, &collector);
    let rule = sdur_rule(2, 2, 1e-12);

    let baseline = orch
        .compute_stochastic_liability_duration(&inputs, &rule, None)
        .unwrap();
    let guarded = orch
        .compute_stochastic_liability_duration(&inputs, &rule, Some(&edur_cfg(10.0)))
        .unwrap();

    assert!(guarded.effective.is_none(), "the leg refused");
    assert_eq!(
        baseline.macaulay.mean.to_bits(),
        guarded.macaulay.mean.to_bits()
    );
    let skipped = edur_skipped(&collector);
    assert_eq!(skipped.len(), 1, "one Warning per firing: {skipped:?}");
    assert!(skipped[0].contains("derive_from_yield"), "{}", skipped[0]);
}

/// REQ-420: a basis whose reserve is not linear in the cash flows — here a
/// `MaxOf` reported-reserve rule — refuses the leg for the same reason and
/// in the same shape.
#[test]
fn edur_non_linear_reserve_refuses_the_leg() {
    use flexible_engine::reserve_recipe::{ReportedReserveRule, ReserveComponent};

    let mortality = test_mortality();
    let mut configs = sdur_configs(&mortality, true);
    let valuation = &mut configs.get_mut(SDUR_PK).unwrap().valuations[0];
    let recipe = valuation.recipe.as_mut().unwrap();
    assert!(recipe.is_cash_flow_linear(), "the fixture starts linear");
    recipe.reported_reserve_rule = ReportedReserveRule::MaxOf {
        components: vec![ReserveComponent::Npr, ReserveComponent::Dr],
    };

    let policies = sdur_policies(2);
    let sets = sdur_sets(vec![
        sdur_scenario(0, 0.03, 0.03, None),
        sdur_scenario(1, 0.05, 0.05, None),
    ]);
    let orch = sdur_orchestrator();
    let collector = DiagnosticCollector::default();
    let inputs = sdur_inputs_at(&policies, &configs, &sets, false, 0, &collector);

    let rule = sdur_rule(2, 2, 1e-12);
    let guarded = orch.compute_stochastic_liability_duration(&inputs, &rule, Some(&edur_cfg(10.0)));
    assert!(
        guarded
            .as_ref()
            .and_then(|o| o.effective.as_ref())
            .is_none(),
        "the leg refused"
    );

    // Whatever the Macaulay pass makes of this basis — here the `MaxOf`
    // components need a prescribed basis the fixture does not supply, so it
    // produces nothing — the guard changes none of it.
    let baseline = orch.compute_stochastic_liability_duration(&inputs, &rule, None);
    assert_eq!(
        baseline.map(|o| o.macaulay.mean.to_bits()),
        guarded.map(|o| o.macaulay.mean.to_bits())
    );

    let skipped = edur_skipped(&collector);
    assert_eq!(skipped.len(), 1, "one Warning per firing: {skipped:?}");
    assert!(skipped[0].contains("not a derivative"), "{}", skipped[0]);
}

/// REQ-421 / NFR-403: the effective statistic is identical from the
/// sequential and parallel seams, and stable across repeat runs.
#[test]
fn edur_is_identical_across_seams_and_repeat_runs() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(3);
    let sets = sdur_sets(vec![
        sdur_scenario(0, 0.03, 0.03, None),
        sdur_scenario(1, 0.05, 0.05, None),
        sdur_scenario(2, 0.045, 0.045, None),
    ]);
    let orch = sdur_orchestrator();
    let rule = sdur_rule(2, 3, 1e-12);
    let cfg = edur_cfg(10.0);

    let run = |parallel: bool| {
        orch.compute_stochastic_liability_duration(
            &sdur_inputs(&policies, &configs, &sets, parallel),
            &rule,
            Some(&cfg),
        )
        .unwrap()
        .effective
        .unwrap()
    };
    let seq = run(false);
    let par = run(true);
    let again = run(true);
    assert_eq!(seq.mean.to_bits(), par.mean.to_bits());
    assert_eq!(par.mean.to_bits(), again.mean.to_bits());
    assert_eq!(seq.scenarios_used, par.scenarios_used);
    assert_eq!(seq.scenarios_used, 3);
}

/// The `EffectiveDurationSkipped` messages a collector holds, in order.
fn edur_skipped(collector: &DiagnosticCollector) -> Vec<String> {
    collector
        .snapshot()
        .iter()
        .filter(|d| d.category == crate::diagnostics::DiagnosticCategory::EffectiveDurationSkipped)
        .map(|d| d.message.clone())
        .collect()
}
fn sdur_config_with_shift(
    min: u32,
    max: u32,
    tol: f64,
    from_month: u32,
    par_shift_bp: f64,
) -> StochasticDurationConfig {
    StochasticDurationConfig {
        effective: Some(EffectiveDurationConfig { par_shift_bp }),
        key_rate: None,
        ..sdur_config(min, max, tol, from_month)
    }
}

fn edur_resolved(diags: &[crate::diagnostics::Diagnostic]) -> Vec<(u32, String)> {
    diags
        .iter()
        .filter(|d| {
            d.category == crate::diagnostics::DiagnosticCategory::ParShiftEffectiveDurationResolved
        })
        .map(|d| (d.context.month.unwrap(), d.message.clone()))
        .collect()
}

/// REQ-434: one Info per firing where the leg ran, carrying both statistics
/// and the shift that produced one of them, with the metric named in full
/// so the stream is readable without the spec.
#[test]
fn edur_run_emits_one_resolved_event_per_firing() {
    let (diags, written) = sdur_run_with(
        Some(sdur_config_with_shift(2, 8, 1e-12, 0, 10.0)),
        1,
        false,
        true,
    );

    let events = edur_resolved(&diags);
    assert_eq!(events.len(), 1, "one per firing: {events:?}");
    let (month, msg) = &events[0];
    assert_eq!(*month, 0);
    assert!(
        msg.contains("par-shift effective duration (constant spread)"),
        "the metric must name itself: {msg}"
    );
    assert_eq!(sdur_field(msg, "par_shift_bp"), "10");
    for key in ["effective", "standard_error", "scenarios_used", "converged"] {
        assert!(!sdur_field(msg, key).is_empty(), "missing {key} in {msg}");
    }

    // Both statistics on one event, and the Macaulay one is the value the
    // run actually wrote back (REQ-438: comparable, not interchangeable).
    let macaulay: f64 = sdur_field(msg, "macaulay").parse().unwrap();
    assert_eq!(written.map(f64::to_bits), Some(macaulay.to_bits()));
    let effective: f64 = sdur_field(msg, "effective").parse().unwrap();
    assert!(effective > 0.0, "a net-outgo block has positive duration");
    assert_ne!(
        effective.to_bits(),
        macaulay.to_bits(),
        "a sensitivity in years is not the average time to payment"
    );
}

/// REQ-435 / REQ-433: with the sub-block absent, the run emits no new
/// event and the existing `StochasticDurationResolved` is unchanged —
/// byte for byte, including the value written back.
#[test]
fn edur_absent_block_leaves_the_run_untouched() {
    let plain = sdur_config(2, 8, 1e-12, 0);
    let with_leg = sdur_config_with_shift(2, 8, 1e-12, 0, 10.0);

    let (d_off, v_off) = sdur_run_with(Some(plain), 1, false, true);
    let (d_on, v_on) = sdur_run_with(Some(with_leg), 1, false, true);

    assert!(edur_resolved(&d_off).is_empty(), "no leg, no event");
    assert_eq!(edur_resolved(&d_on).len(), 1);

    // The pre-existing event and the written value are identical either way.
    assert_eq!(sdur_resolved(&d_off), sdur_resolved(&d_on));
    assert_eq!(v_off.map(f64::to_bits), v_on.map(f64::to_bits));
}

/// REQ-436: the manifest line grows only when the leg is configured.
#[test]
fn edur_manifest_summary_is_stable_without_the_block() {
    assert_eq!(
        sdur_config(2, 8, 0.05, 0).manifest_summary(),
        "tolerance_years=0.05; min_scenarios=2; max_scenarios=8; from_month=0"
    );
    assert!(
        sdur_config_with_shift(2, 8, 0.05, 0, 10.0)
            .manifest_summary()
            .ends_with("; par_shift_bp=10")
    );
}
// ── key-rate-duration PR-1 ──

/// The six standard RIPS curve tenors, in months.
const KRD_TENORS: [u32; 6] = [3, 12, 24, 60, 120, 360];

/// A scenario with the standard six-node curve, deliberately **sloped** (so a
/// tent is visible against its neighbours) and with a short rate that
/// deliberately differs from the shortest tenor — the condition under which
/// `TreasuryRateShock::apply`'s own `risk_free_rate` assignment goes wrong.
fn krd_scenario() -> actuarial_math::scenario::generator::GeneratedScenario {
    use actuarial_math::scenario::generator::{GeneratedMonth, GeneratedScenario};
    let curve: Vec<(u32, f64)> = KRD_TENORS
        .iter()
        .enumerate()
        .map(|(i, &t)| (t, 0.030 + 0.004 * i as f64))
        .collect();
    GeneratedScenario {
        scenario_index: 0,
        months: (0..24)
            .map(|m| GeneratedMonth {
                month: m,
                risk_free_rate: 0.021, // NOT the 3m node (0.030)
                credit_spread: 0.01,
                yield_curve: curve.clone(),
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.0; 3],
                derived: Vec::new(),
            })
            .collect(),
    }
}

/// REQ-501: one node moves, every other node is bit-identical, and the
/// hoisted scenario survives unmutated.
#[test]
fn krd_shift_moves_only_the_named_tenor() {
    let base = krd_scenario();
    let (down, up) = key_rate_shifted_pair(&base, 60, 10.0);
    let dy = 0.001;

    for (m, month) in base.months.iter().enumerate() {
        let dm = down.as_view().month(m).unwrap();
        let um = up.as_view().month(m).unwrap();
        for (i, &(tenor, rate)) in month.yield_curve.iter().enumerate() {
            let (d, u) = (
                dm.yield_curve_point(i).unwrap(),
                um.yield_curve_point(i).unwrap(),
            );
            assert_eq!(d.0, tenor);
            if tenor == 60 {
                assert!((d.1 - (rate - dy)).abs() < 1e-15, "60m down: {d:?}");
                assert!((u.1 - (rate + dy)).abs() < 1e-15, "60m up: {u:?}");
            } else {
                assert_eq!(d.1.to_bits(), rate.to_bits(), "tenor {tenor} must not move");
                assert_eq!(u.1.to_bits(), rate.to_bits(), "tenor {tenor} must not move");
            }
        }
    }
    // Source untouched.
    let fresh = krd_scenario();
    assert!(
        base.months
            .iter()
            .zip(&fresh.months)
            .all(|(a, b)| a.yield_curve == b.yield_curve && a.risk_free_rate == b.risk_free_rate)
    );
}

/// REQ-502 (D-3): the short rate moves only when the shocked node is the
/// shortest tenor — the shock's value extrapolated to tenor 0.
///
/// The fixture's short rate (2.1%) is deliberately not its 3m node (3.0%):
/// `TreasuryRateShock::apply` would assign the shortest tenor's rate here,
/// handing every shifted leg a credited rate the base leg never saw.
#[test]
fn krd_short_rate_moves_only_for_the_shortest_tenor() {
    let base = krd_scenario();
    let dy = 0.001;

    let (down, up) = key_rate_shifted_pair(&base, 3, 10.0);
    for m in 0..base.months.len() {
        let d_rf = down.as_view().month(m).unwrap().risk_free_rate();
        let u_rf = up.as_view().month(m).unwrap().risk_free_rate();
        assert!(
            (d_rf - (0.021 - dy)).abs() < 1e-15,
            "3m leg must move the short rate: {d_rf}"
        );
        assert!((u_rf - (0.021 + dy)).abs() < 1e-15);
    }

    for tenor in [12, 60, 120, 360] {
        let (down, up) = key_rate_shifted_pair(&base, tenor, 10.0);
        for m in 0..base.months.len() {
            let d_rf = down.as_view().month(m).unwrap().risk_free_rate();
            let u_rf = up.as_view().month(m).unwrap().risk_free_rate();
            assert_eq!(
                d_rf.to_bits(),
                0.021_f64.to_bits(),
                "{tenor}m leg must leave the short rate alone"
            );
            assert_eq!(u_rf.to_bits(), 0.021_f64.to_bits());
            // And emphatically not the shortest tenor's rate.
            assert!((d_rf - 0.030).abs() > 1e-6);
        }
    }
}

/// REQ-503: a tent between the shocked node's neighbours, and a **plateau**
/// past the end nodes. The plateau is the assertion that matters — a reader
/// assumes the ends are tents, and they are not.
#[test]
fn krd_shifted_curve_is_a_tent_inside_and_a_plateau_at_the_ends() {
    let base = krd_scenario();
    let dy = 0.001;
    let base_curve = &base.months[0].yield_curve;
    let delta_at = |shifted: &actuarial_math::scenario::ShockedScenario<'_>, tenor: u32| {
        let curve = shifted.as_view().first_month().unwrap().yield_curve_vec();
        actuarial_math::interest::interpolate_linear_months(&curve, tenor as f64).unwrap_or(0.0)
            - actuarial_math::interest::interpolate_linear_months(base_curve, tenor as f64)
                .unwrap_or(0.0)
    };

    // Interior node 60m: full at 60, zero at both neighbours, half at the midpoint.
    let (_, up) = key_rate_shifted_pair(&base, 60, 10.0);
    assert!(
        (delta_at(&up, 60) - dy).abs() < 1e-15,
        "full shift at the node"
    );
    assert!(
        delta_at(&up, 24).abs() < 1e-15,
        "zero at the lower neighbour"
    );
    assert!(
        delta_at(&up, 120).abs() < 1e-15,
        "zero at the upper neighbour"
    );
    assert!(
        (delta_at(&up, 42) - dy / 2.0).abs() < 1e-12,
        "half-way between 24 and 60 ⇒ half the shift"
    );

    // Shortest node 3m: plateau below, so everything shorter carries the shift.
    let (_, up) = key_rate_shifted_pair(&base, 3, 10.0);
    assert!((delta_at(&up, 3) - dy).abs() < 1e-15);
    assert!(
        (delta_at(&up, 1) - dy).abs() < 1e-15,
        "plateau below the first node"
    );
    assert!(
        (delta_at(&up, 0) - dy).abs() < 1e-15,
        "including at tenor 0 — this is D-3"
    );
    assert!(delta_at(&up, 12).abs() < 1e-15, "zero at the next node up");

    // Longest node 360m: plateau above — the 30y key rate is the whole long end.
    let (_, up) = key_rate_shifted_pair(&base, 360, 10.0);
    assert!((delta_at(&up, 360) - dy).abs() < 1e-15);
    assert!(
        (delta_at(&up, 720) - dy).abs() < 1e-15,
        "plateau above the last node: 60 years still carries the full shift"
    );
    assert!(
        delta_at(&up, 120).abs() < 1e-15,
        "zero at the next node down"
    );
}

/// REQ-504: the six single-node shocks, summed, are one parallel shock —
/// node for node and on the short rate.
///
/// **The decomposition rests on this.** Without it, `Σ Dur_k ≈ Dur_parallel`
/// in PR-2 is a coincidence rather than an identity.
#[test]
fn krd_six_key_rate_shocks_sum_to_one_parallel_shock() {
    let base = krd_scenario();
    let bp = 10.0;
    let dy = bp / 10_000.0;

    // Σ of the per-tenor deltas, node by node.
    let mut summed: Vec<f64> = vec![0.0; KRD_TENORS.len()];
    let mut summed_short = 0.0;
    for &tenor in &KRD_TENORS {
        let (_, up) = key_rate_shifted_pair(&base, tenor, bp);
        let m0 = up.as_view().first_month().unwrap();
        for (i, (_, r)) in m0.yield_curve_iter().enumerate() {
            summed[i] += r - base.months[0].yield_curve[i].1;
        }
        summed_short += m0.risk_free_rate() - base.months[0].risk_free_rate;
    }

    let (_, parallel_up) = par_shifted_pair(&base, bp);
    let par_m0 = parallel_up.as_view().first_month().unwrap();
    for (i, (tenor, r)) in par_m0.yield_curve_iter().enumerate() {
        let parallel_delta = r - base.months[0].yield_curve[i].1;
        assert!(
            (summed[i] - parallel_delta).abs() < 1e-15,
            "tenor {tenor}: Σ key-rate = {}, parallel = {parallel_delta}",
            summed[i]
        );
        assert!((parallel_delta - dy).abs() < 1e-15);
    }
    let parallel_short = par_m0.risk_free_rate() - base.months[0].risk_free_rate;
    assert!(
        (summed_short - parallel_short).abs() < 1e-15,
        "short rate: Σ key-rate = {summed_short}, parallel = {parallel_short}"
    );
    assert!(
        (parallel_short - dy).abs() < 1e-15,
        "and it is one Δy, not six"
    );
}
// ── key-rate-duration PR-2 ──

/// A scenario set whose curve carries the six standard tenors, so the
/// key-rate walk finds six nodes to shock.
fn krd_sets(n: usize) -> HashMap<String, ScenarioSet> {
    use actuarial_math::scenario::generator::{GeneratedMonth, GeneratedScenario};
    let scenarios = (0..n)
        .map(|i| {
            let curve: Vec<(u32, f64)> = KRD_TENORS
                .iter()
                .enumerate()
                .map(|(j, &t)| (t, 0.030 + 0.004 * j as f64 + 0.002 * i as f64))
                .collect();
            GeneratedScenario {
                scenario_index: i as u32,
                months: (0..240)
                    .map(|m| GeneratedMonth {
                        month: m,
                        risk_free_rate: 0.035 + 0.002 * i as f64,
                        credit_spread: 0.01,
                        yield_curve: curve.clone(),
                        equity_return: None,
                        asset_class_returns: None,
                        factor_values: [0.0; 3],
                        derived: Vec::new(),
                    })
                    .collect(),
            }
        })
        .collect();
    HashMap::from([(SDUR_PK.to_string(), Arc::new(scenarios))])
}

/// REQ-512 / NFR-503: `2K+1` projections per policy, not `3K` — and the
/// count does not scale with the scenario count, because the vector is
/// computed on one scenario per firing (D-1).
///
/// The wasteful form is what a per-tenor helper called in a loop produces
/// naturally, so this is pinned before the walk is trusted.
#[test]
fn krd_costs_two_k_plus_one_projections_per_policy() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(2);
    let orch = sdur_orchestrator();

    for scenario_count in [1, 5] {
        let sets = krd_sets(scenario_count);
        let inputs = sdur_inputs(&policies, &configs, &sets, false);
        let pass = orch.duration_pass_policies(&inputs);
        let out = orch
            .block_key_rate_durations(&pass, &inputs, 10.0)
            .expect("vector");

        let k = KRD_TENORS.len();
        let expected = pass.len() * (2 * k + 1);
        assert_eq!(
            out.projections,
            expected,
            "expected {expected} = {} policies x (2*{k}+1); a per-tenor base leg \
             would give {}",
            pass.len(),
            pass.len() * 3 * k
        );
        assert_eq!(out.tenors.len(), k);
    }
}

/// REQ-511: each tenor's value is the central difference of that tenor's
/// own three PV sums.
#[test]
fn krd_each_tenor_is_the_central_difference_of_its_own_sums() {
    use flexible_engine::duration_stats::central_difference_duration;
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(2);
    let sets = krd_sets(1);
    let orch = sdur_orchestrator();
    let inputs = sdur_inputs(&policies, &configs, &sets, false);
    let pass = orch.duration_pass_policies(&inputs);

    let out = orch
        .block_key_rate_durations(&pass, &inputs, 10.0)
        .expect("vector");
    let dy = 0.001;
    let resolved = out.resolve(dy);
    assert_eq!(resolved.len(), KRD_TENORS.len(), "every tenor resolves");

    for (tenor, acc) in &out.tenors {
        let expected =
            central_difference_duration(acc.pv_rates_down, acc.pv_rates_up, acc.pv_base, dy)
                .expect("tenor resolves");
        let got = resolved.iter().find(|(t, _)| t == tenor).unwrap().1;
        assert_eq!(got.to_bits(), expected.to_bits(), "tenor {tenor}");
        assert!(acc.pv_base > 0.0);
    }
}

/// REQ-513: a failed leg drops the policy from that tenor **and from that
/// tenor's base sum**, leaving every other tenor whole. Sharing one base
/// sum across tenors would bias exactly the tenors that failed.
#[test]
fn krd_failed_leg_drops_one_tenor_consistently() {
    let mut acc_ok = EffectivePvAccumulator::default();
    let mut acc_failed = EffectivePvAccumulator::default();
    // Two policies contribute everywhere; the second is missing from the
    // failed tenor, base included.
    acc_ok.observe(100.0, 101.0, 99.0);
    acc_ok.observe(50.0, 50.6, 49.4);
    acc_failed.observe(100.0, 101.0, 99.0);

    assert_eq!(acc_ok.pv_base, 150.0);
    assert_eq!(
        acc_failed.pv_base, 100.0,
        "the dropped policy leaves the base too"
    );

    // Both ratios stay well-formed: numerator and denominator describe the
    // same set of policies.
    let dy = 0.001;
    let d_ok = acc_ok.resolve(dy).unwrap();
    let d_failed = acc_failed.resolve(dy).unwrap();
    assert!(d_ok > 0.0 && d_failed > 0.0);

    // Had the base been shared (150.0) while the numerator lost a policy,
    // the failed tenor would read low by a third.
    let shared_base_bug =
        flexible_engine::duration_stats::central_difference_duration(101.0, 99.0, 150.0, dy)
            .unwrap();
    assert!(
        shared_base_bug < d_failed * 0.8,
        "the bug this guards against understates: {shared_base_bug} vs {d_failed}"
    );
}
/// REQ-514 — the check that validates the whole decomposition: the six
/// key-rate durations sum to the parallel-shift effective duration.
///
/// It is exact in the **par** curve (REQ-504) and inexact only because
/// `bootstrap_par_to_spot` is non-linear in the par nodes — each
/// coupon-grid node is solved against the discount factors already fixed by
/// the shorter ones, so the spot curve implied by six summed par shifts is
/// not the sum of the six implied spot curves.
///
/// The tolerance is **measured and printed**, not guessed. The parallel
/// spec's REQ-403 guessed 1e-5 against an actual 1.19e-5 and had to be
/// corrected; the gap is recorded here so a later reader who sees this fail
/// can tell a real regression from a bound that was always marginal.
#[test]
fn krd_sum_reconciles_with_the_parallel_duration() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(3);
    let sets = krd_sets(1);
    let orch = sdur_orchestrator();
    let inputs = sdur_inputs(&policies, &configs, &sets, false);
    let pass = orch.duration_pass_policies(&inputs);
    let bp = 10.0;
    let dy = bp / 10_000.0;

    let parallel = orch
        .block_stats_under_scenario(&pass, 0, 0, false, Some(&edur_cfg(bp)))
        .effective
        .expect("parallel effective duration");

    let krd = orch
        .block_key_rate_durations(&pass, &inputs, bp)
        .expect("vector");
    let resolved = krd.resolve(dy);
    assert_eq!(resolved.len(), KRD_TENORS.len());
    let sum: f64 = resolved.iter().map(|(_, d)| d).sum();

    let gap = (sum - parallel).abs();
    let rel = gap / parallel.abs();
    println!("REQ-514 reconciliation: Σ KRD = {sum}, parallel = {parallel}");
    println!("  absolute gap {gap:.3e}, relative {rel:.3e}");
    for (t, d) in &resolved {
        println!("    {t:>4}mo: {d:.6}");
    }

    // Both are durations of the same liability under the same shift, so a
    // sign or magnitude disagreement is a defect, not a tolerance question.
    assert!(parallel > 0.0, "net-outgo block ⇒ positive duration");
    assert!(sum > 0.0);
    assert!(
        rel < 1e-3,
        "Σ KRD and the parallel duration disagree by {rel:.3e} relative — that is \
         larger than the bootstrap's non-linearity explains. Suspect the D-3 \
         short-rate rule or a tenor that stopped being shocked before suspecting \
         this bound."
    );

    // The shape of the vector is the point of the metric, and two entries
    // look wrong until you know why. Both are asserted so a later change
    // that flattens them has to justify itself.
    let at = |t: u32| resolved.iter().find(|(x, _)| *x == t).unwrap().1;

    // The 3m entry is NEGATIVE and large. It is the only leg that moves the
    // short rate (D-3), so it is the only one carrying the crediting
    // response: a higher credited rate grows the account value, grows the
    // benefits, and RAISES the liability PV — the opposite sign to
    // discounting, and here the larger effect. A parallel duration nets
    // these against each other and reports neither.
    assert!(
        at(3) < -1.0,
        "3m entry should carry the crediting response and be strongly negative, got {}",
        at(3)
    );
    // The belly is positive: those legs move discount factors only.
    for t in [24, 60, 120] {
        assert!(
            at(t) > 0.0,
            "{t}m entry should be discount-driven and positive"
        );
    }
    // The 30y entry is EXACTLY zero, and correctly so: this fixture's basis
    // caps the projection at 120 months, so no cash flow is discounted at a
    // tenor the 360m node reaches. A block with no exposure past its horizon
    // reporting zero there is the metric working, not a missing leg — and it
    // is the kind of thing a parallel duration cannot tell you.
    assert_eq!(
        at(360),
        0.0,
        "no cash flow past the 120-month horizon ⇒ no 30y exposure"
    );
}
/// REQ-515: the vector reuses the parallel leg's eligibility guards rather
/// than reimplementing them — a `Flat` basis refuses for the same reason.
#[test]
fn krd_reuses_the_eligibility_guards() {
    let mortality = test_mortality();
    let flat = sdur_configs(&mortality, false); // not derive_from_yield
    let policies = sdur_policies(1);
    let sets = krd_sets(1);
    let orch = sdur_orchestrator();
    let collector = DiagnosticCollector::default();
    let inputs = sdur_inputs_at(&policies, &flat, &sets, false, 0, &collector);
    let pass = orch.duration_pass_policies(&inputs);

    assert!(
        !orch.effective_leg_eligible(&pass, &inputs),
        "the shared guard refuses a Flat basis"
    );
    let skipped = edur_skipped(&collector);
    assert_eq!(skipped.len(), 1);
    assert!(skipped[0].contains("derive_from_yield"), "{}", skipped[0]);
}

/// REQ-516 / NFR-502: computing the vector touches neither the written
/// liability duration nor the scenarios the convergence pass consumes.
#[test]
fn krd_does_not_move_the_written_duration() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(2);
    let sets = krd_sets(3);
    let orch = sdur_orchestrator();
    let inputs = sdur_inputs(&policies, &configs, &sets, false);
    let rule = sdur_rule(2, 3, 1e-12);

    let before = orch
        .compute_stochastic_liability_duration(&inputs, &rule, None)
        .unwrap();
    let pass = orch.duration_pass_policies(&inputs);
    let _vector = orch.block_key_rate_durations(&pass, &inputs, 10.0);
    let after = orch
        .compute_stochastic_liability_duration(&inputs, &rule, None)
        .unwrap();

    assert_eq!(
        before.macaulay.mean.to_bits(),
        after.macaulay.mean.to_bits(),
        "the vector is observational"
    );
    assert_eq!(
        before.macaulay.scenarios_used,
        after.macaulay.scenarios_used
    );
}

/// REQ-517: reproducible, and identical from the sequential and parallel
/// seams — the vector walks policies in a fixed order either way.
#[test]
fn krd_is_reproducible_and_seam_independent() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(3);
    let sets = krd_sets(2);
    let orch = sdur_orchestrator();
    let dy = 0.001;

    let run = |parallel: bool| {
        let inputs = sdur_inputs(&policies, &configs, &sets, parallel);
        let pass = orch.duration_pass_policies(&inputs);
        orch.block_key_rate_durations(&pass, &inputs, 10.0)
            .unwrap()
            .resolve(dy)
    };
    let seq = run(false);
    let par = run(true);
    let again = run(false);
    assert_eq!(seq.len(), KRD_TENORS.len());
    for i in 0..seq.len() {
        assert_eq!(seq[i].0, par[i].0);
        assert_eq!(seq[i].1.to_bits(), par[i].1.to_bits(), "tenor {}", seq[i].0);
        assert_eq!(seq[i].1.to_bits(), again[i].1.to_bits());
    }
}
// ── key-rate-duration PR-3 ──

fn krd_resolved(diags: &[crate::diagnostics::Diagnostic]) -> Vec<(u32, String)> {
    diags
        .iter()
        .filter(|d| d.category == crate::diagnostics::DiagnosticCategory::KeyRateDurationsResolved)
        .map(|d| (d.context.month.unwrap(), d.message.clone()))
        .collect()
}

/// REQ-523: one Info per firing where the vector was computed, carrying
/// every tenor, the sum, and the parallel mean beside it.
#[test]
fn krd_run_emits_one_vector_event_per_firing() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(2);
    let sets = krd_sets(2);
    let collector = DiagnosticCollector::default();
    let inputs = sdur_inputs_at(&policies, &configs, &sets, false, 0, &collector);

    let mut orch = sdur_orchestrator();
    orch.set_stochastic_duration(Some(sdur_config(2, 2, 1e-12, 0)));
    orch.set_effective_duration(Some(EffectiveDurationConfig { par_shift_bp: 10.0 }));
    orch.set_key_rate(Some(KeyRateConfig::bump_and_revalue(10.0)));

    let _ = orch.resolve_block_liability_duration(&inputs, None).0;

    let events = krd_resolved(&collector.snapshot());
    assert_eq!(events.len(), 1, "one per firing: {events:?}");
    let (month, msg) = &events[0];
    assert_eq!(*month, 0);
    assert!(msg.contains("key-rate durations"), "{msg}");
    assert_eq!(sdur_field(msg, "key_rate_shift_bp"), "10");
    for tenor in KRD_TENORS {
        assert!(
            msg.contains(&format!("{tenor}mo=")),
            "missing {tenor}mo in {msg}"
        );
    }
    // `sum` is the vector's own total; it is NOT expected to match
    // `parallel_mean`, which is the converged mean over the scenarios the
    // pass consumed while the vector is one scenario (D-1). The
    // same-scenario reconciliation is REQ-514's test. Here: the sum agrees
    // with the entries it is a sum of, and both numbers are present.
    let sum: f64 = sdur_field(msg, "sum").parse().unwrap();
    let entries: f64 = KRD_TENORS
        .iter()
        .map(|t| {
            msg.split_whitespace()
                .find_map(|kv| kv.strip_prefix(&format!("{t}mo=")))
                .unwrap()
                .parse::<f64>()
                .unwrap()
        })
        .sum();
    assert!(
        (sum - entries).abs() < 1e-12,
        "sum must total its own entries: {msg}"
    );
    assert!(sdur_field(msg, "parallel_mean").parse::<f64>().unwrap() > 0.0);
    assert!(
        msg.contains("different bases"),
        "the basis caveat must be on the event"
    );
}

/// REQ-522 / NFR-501: absent config ⇒ no event, and nothing else moves.
#[test]
fn krd_absent_block_emits_nothing() {
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(2);
    let sets = krd_sets(2);
    let collector = DiagnosticCollector::default();
    let inputs = sdur_inputs_at(&policies, &configs, &sets, false, 0, &collector);

    let mut orch = sdur_orchestrator();
    orch.set_stochastic_duration(Some(sdur_config(2, 2, 1e-12, 0)));
    let written = orch.resolve_block_liability_duration(&inputs, None).0;

    assert!(
        krd_resolved(&collector.snapshot()).is_empty(),
        "no config, no event"
    );

    // And the written duration matches the run that had the vector on.
    let collector2 = DiagnosticCollector::default();
    let inputs2 = sdur_inputs_at(&policies, &configs, &sets, false, 0, &collector2);
    let mut orch2 = sdur_orchestrator();
    orch2.set_stochastic_duration(Some(sdur_config(2, 2, 1e-12, 0)));
    orch2.set_key_rate(Some(KeyRateConfig::bump_and_revalue(10.0)));
    let written2 = orch2.resolve_block_liability_duration(&inputs2, None).0;
    assert_eq!(
        written.map(f64::to_bits),
        written2.map(f64::to_bits),
        "the vector is observational (NFR-502)"
    );
    assert_eq!(krd_resolved(&collector2.snapshot()).len(), 1);
}

/// REQ-521: the manifest line grows only when the block is configured.
#[test]
fn krd_manifest_summary_grows_only_when_configured() {
    let plain = sdur_config(2, 8, 0.05, 0);
    assert!(!plain.manifest_summary().contains("key_rate_shift_bp"));
    let with_krd = StochasticDurationConfig {
        key_rate: Some(KeyRateConfig::bump_and_revalue(10.0)),
        ..plain.clone()
    };
    assert!(
        with_krd
            .manifest_summary()
            .ends_with("; key_rate_shift_bp=10")
    );
}
// ── asset-effective-duration REQ-608a: the gap diagnostic ──

/// REQ-608a end to end: a run with a bond portfolio, a yield curve and the
/// liability effective block emits one gap event per firing carrying **both**
/// gaps — so an operator can see what the tilt would be under the other
/// measure without changing config and re-running.
#[test]
fn duration_gaps_event_carries_both_measures() {
    use crate::alm::bond_portfolio::BondPortfolioAssetModel;
    use flexible_engine::duration_stats::EffectiveDurationConfig;

    let mortality = test_mortality();
    // The gate needs a curve: without one there is no asset leg to report.
    let econ = EconomicScenario {
        months: (0..2)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: Some(YieldCurve::new(vec![
                    (12, 0.030),
                    (60, 0.038),
                    (120, 0.042),
                    (360, 0.046),
                ])),
                factor_values: Some([0.02, 0.01, 0.005]),
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    };
    let config = AlmRunConfig {
        projection_months: 2,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert(
        "block_0".to_string(),
        Box::new(BondPortfolioAssetModel::new()),
    );
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(
        SDUR_PK.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04),
    );

    let products = HashMap::from([(
        SDUR_PK.to_string(),
        Arc::new(BlockProduct::from(test_product(SDUR_PK))),
    )]);
    let mut orch = AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
    orch.set_stochastic_duration(Some(sdur_config(2, 4, 1e-12, 0)));
    orch.set_effective_duration(Some(EffectiveDurationConfig { par_shift_bp: 10.0 }));
    // With the key-rate block on, the event should also carry the per-tenor
    // hedge gap — the question the two vectors were built to answer.
    orch.set_key_rate(Some(KeyRateConfig::bump_and_revalue(10.0)));

    let configs = sdur_configs(&mortality, true);
    let mut blocks = vec![test_block("block_0", SDUR_PK, 2)];
    blocks[0].policies = sdur_policies(2);
    // Give the block assets, or every duration is zero and the gaps are
    // vacuous.
    blocks[0].asset_portfolio = AssetPortfolio::new(0.0);
    blocks[0]
        .asset_portfolio
        .bonds
        .push(crate::alm::bond_portfolio::BondHolding {
            holding_id: String::new(),
            par_value: 500_000.0,
            coupon_rate: 0.04,
            remaining_months: 120,
            purchase_yield: 0.04,
            rating: "1".to_string(),
            asset_class: "Corporate".to_string(),
            purchase_spread: 0.0,
            purchase_month: 0,
            default_charge: 0.0,
            expense_charge: 0.0,
            reset_interval_months: None,
            pik_fraction: 0.0,
            pik_rate_trigger: None,
        });

    let result = orch.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&configs),
        None,
    );

    let events = gaps_resolved(&result.diagnostics);
    assert_eq!(
        events.len(),
        1,
        "one event, on the firing that resolved a duration — not one per month"
    );
    let msg = &events[0];
    println!("{msg}");
    for key in [
        "macaulay_gap",
        "effective_gap",
        "liability_macaulay",
        "liability_effective",
        "asset_macaulay",
        "asset_effective",
        "written",
    ] {
        assert!(msg.contains(&format!("{key}=")), "missing {key} in {msg}");
    }
    // The asset legs are real numbers from a real portfolio, and the two
    // asset measures differ — effective is modified duration here.
    let lm: f64 = sdur_field(msg, "liability_macaulay").parse().unwrap();
    let mg: f64 = sdur_field(msg, "macaulay_gap").parse().unwrap();
    let am: f64 = sdur_field(msg, "asset_macaulay").parse().unwrap();
    assert!(lm > 0.0, "the liability leg must be populated, not `none`");
    assert!(
        (mg - (lm - am)).abs() < 1e-12,
        "the gap must be liability minus asset: {mg} vs {lm} - {am}"
    );
    let ae: f64 = sdur_field(msg, "asset_effective").parse().unwrap();
    assert!(am > 0.0 && ae > 0.0 && ae < am, "asset legs: {am} vs {ae}");
    assert_eq!(sdur_field(msg, "written"), "macaulay", "default statistic");
    assert!(msg.contains("asset_key_rate=["), "the vector rides along");

    // The two gaps differ substantially on the same block and portfolio —
    // which is the whole point of reporting both. Here the effective gap is
    // more than twice the Macaulay one, because the liability's effective
    // duration is far shorter than its Macaulay duration (the crediting
    // response) while the asset measures sit close together.
    let le: f64 = sdur_field(msg, "liability_effective").parse().unwrap();
    let eg: f64 = sdur_field(msg, "effective_gap").parse().unwrap();
    assert!(
        le < lm,
        "liability effective {le} should be shorter than Macaulay {lm}"
    );
    assert!(
        eg.abs() > 1.5 * mg.abs(),
        "the two gaps should differ materially: effective {eg} vs macaulay {mg}"
    );

    // The per-tenor hedge gap: which part of the curve is unhedged. Present
    // and non-empty, since both vectors were computed this firing.
    assert!(
        msg.contains("hedge_gap=["),
        "the per-tenor gap must be on the event"
    );
    let hedge = msg
        .split("hedge_gap=[")
        .nth(1)
        .and_then(|r| r.split(']').next())
        .expect("hedge_gap payload");
    assert!(!hedge.is_empty(), "hedge gap should not be empty: {msg}");
    // Every entry parses as tenor=value.
    for entry in hedge.split_whitespace() {
        let (t, v) = entry.split_once('=').expect("tenor=value");
        assert!(t.ends_with("mo"), "{entry}");
        v.parse::<f64>().expect("numeric gap");
    }

    // This fixture exercises the mismatch case, and it is not a corner: the
    // scenario curve carries [3, 12, 24, 60, 120, 360] while the portfolio
    // discount curve carries [12, 60, 120, 360], so 3mo and 24mo appear on
    // the liability side only.
    //
    // 3mo is where the liability's crediting response sits — the largest
    // entry in its vector. A silent intersection would have dropped exactly
    // the bucket that matters most and reported a tidy-looking profile with
    // no sign anything was missing.
    assert!(
        msg.contains("unmatched_tenors=["),
        "tenors present on one side only must be named: {msg}"
    );
    let unmatched = msg
        .split("unmatched_tenors=[")
        .nth(1)
        .and_then(|r| r.split(']').next())
        .expect("unmatched payload");
    assert!(
        unmatched.contains("3mo"),
        "the 3mo liability tenor must surface: {unmatched}"
    );
}

fn gaps_resolved(diags: &[crate::diagnostics::Diagnostic]) -> Vec<String> {
    diags
        .iter()
        .filter(|d| d.category == crate::diagnostics::DiagnosticCategory::DurationGapsResolved)
        .map(|d| d.message.clone())
        .collect()
}

/// REQ-608a: the default trait method means a model with no notion of
/// duration reports none, and the seam emits nothing — no implementor had
/// to change for this seam to exist.
#[test]
fn simple_asset_model_reports_no_durations() {
    use crate::alm::asset_model::{AssetModel, SimpleAssetModel};
    let curve = crate::alm::yield_curve::YieldCurve::new(vec![(12, 0.04), (120, 0.04)]);
    let portfolio = AssetPortfolio::new(1_000_000.0);
    assert!(
        SimpleAssetModel
            .duration_report(&portfolio, &curve, 0, 0.001)
            .is_none(),
        "a cash-only model has no duration to report, and the default says so"
    );
}
/// The per-tenor hedge gap pairs the two vectors, and names any tenor that
/// appears in only one of them rather than dropping it.
///
/// The vectors can genuinely disagree on tenors: the liability's comes from
/// the scenario curve, the asset's from the portfolio discount curve. A
/// silent intersection would report a hedge profile with holes and no sign
/// that anything was missing.
#[test]
fn hedge_gap_pairs_shared_tenors_and_names_the_rest() {
    let liability = vec![(12u32, 1.0), (60, 2.5), (120, 4.0)];
    let asset = vec![(12u32, 0.4), (60, 3.0), (360, 7.0)];

    let (gaps, unmatched) = pair_key_rate_gaps(&liability, &asset);
    assert_eq!(gaps, vec![(12, 0.6), (60, -0.5)]);
    assert_eq!(
        unmatched,
        vec![120, 360],
        "120mo is liability-only and 360mo asset-only; both must surface"
    );

    // The sign carries the meaning: positive ⇒ the liability is longer than
    // the assets at that tenor (under-hedged there), negative ⇒ over-hedged.
    assert!(gaps[0].1 > 0.0, "12mo: liability longer than assets");
    assert!(gaps[1].1 < 0.0, "60mo: assets longer than liability");

    // Identical vectors ⇒ a flat zero profile and nothing unmatched.
    let (same, none) = pair_key_rate_gaps(&liability, &liability);
    assert!(same.iter().all(|(_, g)| *g == 0.0));
    assert!(none.is_empty());

    // Empty liability vector (the key-rate block off) ⇒ no gaps, and every
    // asset tenor reported as unmatched rather than silently ignored.
    let (empty, all) = pair_key_rate_gaps(&[], &asset);
    assert!(empty.is_empty());
    assert_eq!(all, vec![12, 60, 360]);
}

/// T-504 (Fixed product): single-pass AD KRD matches 1 bp bump-and-revalue per
/// tenor within 1e-5 and sums to parallel effective duration within 1e-5.
#[test]
fn ad_krd_fixed_cash_flows_matches_bump_and_revalue_and_sums_to_parallel() {
    use actuarial_math::interest::bootstrap_par_to_spot;

    let par_curve = vec![
        (3, 0.032),
        (12, 0.036),
        (24, 0.039),
        (60, 0.043),
        (120, 0.047),
        (360, 0.051),
    ];
    let cfs: Vec<(u32, f64)> = (1..=300u32)
        .map(|m| {
            let cf = if m <= 60 {
                -250.0 + 180.0 * (m as f64 / 60.0)
            } else {
                950.0 * (-(m as f64 - 60.0) / 180.0).exp()
            };
            (m, cf)
        })
        .collect();

    let (pv_base, ad_krds) = fixed_cash_flows_key_rate_durations_ad(&cfs, &par_curve, 2)
        .expect("bootstrap")
        .expect("positive PV");
    assert_eq!(ad_krds.len(), par_curve.len());

    let dy = 1e-4; // 1 bp
    let pv_on = |curve: &[(u32, f64)]| -> f64 {
        let spot = bootstrap_par_to_spot(curve, 2);
        cfs.iter()
            .map(|&(t, cf)| cf * spot.discount_factor(t))
            .sum()
    };

    for (k, &(tenor, ad_krd)) in ad_krds.iter().enumerate() {
        let mut down = par_curve.clone();
        let mut up = par_curve.clone();
        down[k].1 -= dy;
        up[k].1 += dy;
        let fd_krd = (pv_on(&down) - pv_on(&up)) / (2.0 * dy * pv_base);
        assert!(
            (ad_krd - fd_krd).abs() < 1e-5,
            "fixed KRD tenor {tenor}mo: AD {ad_krd:.8} vs FD {fd_krd:.8}"
        );
    }

    let down_par: Vec<(u32, f64)> = par_curve.iter().map(|&(t, r)| (t, r - dy)).collect();
    let up_par: Vec<(u32, f64)> = par_curve.iter().map(|&(t, r)| (t, r + dy)).collect();
    let par_dur = (pv_on(&down_par) - pv_on(&up_par)) / (2.0 * dy * pv_base);
    let krd_sum: f64 = ad_krds.iter().map(|(_, d)| d).sum();
    assert!(
        (krd_sum - par_dur).abs() < 1e-5,
        "fixed Σ KRD {krd_sum:.8} vs parallel {par_dur:.8}"
    );
}

/// T-504 (Cash-flow-invariant UL): Guaranteed-basis UL and fixed-credited-rate-series
/// UL run `AdSinglePass` in 1 projection per policy (vs 2K+1 for bump-and-revalue),
/// match 1 bp bump-and-revalue within 1e-5 per tenor, sum to parallel duration within
/// 1e-5, and emit zero `KernelFallback` warnings.
#[test]
fn ad_krd_cash_flow_invariant_ul_matches_bump_with_one_projection_per_policy() {
    use crate::diagnostics::{DiagnosticCategory, Severity};
    use actuarial_math::ProjectionBasis;

    let mortality = test_mortality();
    let policies = sdur_policies(2);
    let sets = krd_sets(1);
    let orch = sdur_orchestrator();
    let bp = 1.0;

    for (label, use_guaranteed) in [("guaranteed_ul", true), ("fixed_credited_series_ul", false)] {
        let mut configs = sdur_configs(&mortality, true);
        let val = &mut configs.get_mut(SDUR_PK).unwrap().valuations[0];
        if use_guaranteed {
            val.assumptions.projection_basis = ProjectionBasis::Guaranteed;
        } else {
            val.assumptions.credited_rate_series = Some(Arc::new(vec![0.035; 240]));
        }

        let inputs_ad = sdur_inputs(&policies, &configs, &sets, false);
        let pass_ad = orch.duration_pass_policies(&inputs_ad);
        let ad_out = orch
            .block_key_rate_durations_with_method(
                &pass_ad,
                &inputs_ad,
                KeyRateConfig::ad_single_pass(bp),
            )
            .expect("AD KRD");

        let inputs_bump = sdur_inputs(&policies, &configs, &sets, false);
        let pass_bump = orch.duration_pass_policies(&inputs_bump);
        let bump_out = orch
            .block_key_rate_durations_with_method(
                &pass_bump,
                &inputs_bump,
                KeyRateConfig::bump_and_revalue(bp),
            )
            .expect("bump KRD");

        assert!(
            !ad_out.fell_back_to_bump,
            "{label}: invariant UL must not fall back to bump"
        );
        assert_eq!(
            ad_out.projections,
            pass_ad.len(),
            "{label}: AD KRD must take 1 projection per policy"
        );
        assert_eq!(
            bump_out.projections,
            pass_bump.len() * (2 * KRD_TENORS.len() + 1),
            "{label}: bump KRD must take 2K+1 projections per policy"
        );
        let ad_diags = inputs_ad.collector.snapshot();
        assert!(
            !ad_diags
                .iter()
                .any(|d| d.category == DiagnosticCategory::KernelFallback
                    && d.severity >= Severity::Warning),
            "{label}: unexpected KernelFallback warning: {ad_diags:?}"
        );

        assert_eq!(ad_out.key_rate.len(), bump_out.key_rate.len());
        for (&(t_ad, d_ad), &(t_b, d_b)) in ad_out.key_rate.iter().zip(&bump_out.key_rate) {
            assert_eq!(t_ad, t_b);
            assert!(
                (d_ad - d_b).abs() < 1e-5,
                "{label} tenor {t_ad}mo: AD {d_ad:.8} vs bump {d_b:.8}"
            );
        }

        let parallel = orch
            .block_stats_under_scenario(&pass_bump, 0, 0, false, Some(&edur_cfg(bp)))
            .effective
            .expect("parallel effective duration");
        let krd_sum: f64 = ad_out.key_rate.iter().map(|(_, d)| d).sum();
        assert!(
            (krd_sum - parallel).abs() < 1e-5,
            "{label}: Σ KRD {krd_sum:.8} vs parallel {parallel:.8}"
        );
    }
}

/// T-504 (Curve-coupled UL fallback): standard `Current`-basis UL whose credited
/// rate tracks scenario `risk_free_rate` falls back cleanly to `BumpAndRevalue`,
/// preserves the negative 3m crediting-response KRD bit-for-bit, emits a structured
/// `Severity::Warning` `KernelFallback` diagnostic, and increments
/// `degradation_counts["KernelFallback"]`.
#[test]
fn ad_krd_curve_coupled_ul_falls_back_with_warning_and_degradation_count() {
    use crate::alm::scenario_runner::ScenarioSummary;
    use crate::diagnostics::{DiagnosticCategory, Severity};

    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(2);
    let sets = krd_sets(1);
    let orch = sdur_orchestrator();

    let inputs_ad = sdur_inputs(&policies, &configs, &sets, false);
    let pass_ad = orch.duration_pass_policies(&inputs_ad);
    let ad_out = orch
        .block_key_rate_durations_with_method(
            &pass_ad,
            &inputs_ad,
            KeyRateConfig::ad_single_pass(10.0),
        )
        .expect("fallback KRD");

    let inputs_bump = sdur_inputs(&policies, &configs, &sets, false);
    let pass_bump = orch.duration_pass_policies(&inputs_bump);
    let bump_out = orch
        .block_key_rate_durations_with_method(
            &pass_bump,
            &inputs_bump,
            KeyRateConfig::bump_and_revalue(10.0),
        )
        .expect("bump KRD");

    assert!(
        ad_out.fell_back_to_bump,
        "curve-coupled UL must fall back to bump-and-revalue"
    );
    assert_eq!(ad_out.key_rate, bump_out.key_rate);
    assert!(
        ad_out.key_rate[0].1 < -1.0,
        "3m crediting response preserved on fallback: {:?}",
        ad_out.key_rate[0]
    );
    let diags = inputs_ad.collector.snapshot();
    assert!(
        diags
            .iter()
            .any(|d| d.category == DiagnosticCategory::KernelFallback
                && d.severity == Severity::Warning
                && d.message.contains("ad_krd_curve_coupled_fallback")),
        "expected ad_krd_curve_coupled_fallback warning, got {diags:?}"
    );

    // Full ALM run: verify manifest summary + ScenarioSummary.degradation_counts tracking.
    let mut dur_cfg = sdur_config(2, 4, 1e-12, 0);
    dur_cfg.key_rate = Some(KeyRateConfig::ad_single_pass(10.0));
    assert!(
        dur_cfg
            .manifest_summary()
            .contains("krd_method=ad_single_pass"),
        "manifest summary must record ad_single_pass: {}",
        dur_cfg.manifest_summary()
    );

    let mut alm_orch = sdur_orchestrator();
    alm_orch.set_stochastic_duration(Some(dur_cfg));
    alm_orch.set_key_rate(Some(KeyRateConfig::ad_single_pass(10.0)));
    let mut blocks = vec![test_block("block_0", SDUR_PK, 2)];
    blocks[0].policies = sdur_policies(2);
    let econ = EconomicScenario {
        months: (0..2)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: Some(YieldCurve::new(vec![
                    (12, 0.030),
                    (60, 0.038),
                    (120, 0.042),
                    (360, 0.046),
                ])),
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
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(
        SDUR_PK.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04),
    );
    let result = alm_orch.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&configs),
        None,
    );
    let summary = ScenarioSummary::from_alm_result(0, result);
    assert!(
        summary
            .degradation_counts
            .get("KernelFallback")
            .copied()
            .unwrap_or(0)
            >= 1,
        "degradation_counts must count KernelFallback: {:?}",
        summary.degradation_counts
    );
    assert_eq!(
        summary.executed_krd_method,
        Some(flexible_engine::duration_stats::KeyRateMethod::BumpAndRevalue),
        "fallback run must record BumpAndRevalue as executed krd_method, not configured AdSinglePass"
    );
}

/// T-208 (`spec/ad-chunking-and-ul-greeks`): curve-coupled `Current`-basis UL on
/// a `UlStandard`-eligible block with a reserve dispatcher computes all 6 key-rate
/// tenors in 2 chunked AD passes (vs. 13 bump-and-revalue passes) on both CPU
/// `Dual<f64, 3>` and GPU `KernelId::UlStandardGreeks`, matching 1 bp central-FD
/// `BumpAndRevalue` to `< 1e-5` (including negative 3m crediting-response KRD),
/// and falls back cleanly on `av == 0` jump discontinuities.
#[test]
fn ad_krd_curve_coupled_ul_chunked_gpu_and_cpu_parity_and_jump_fallback() {
    use crate::alm::reserve_dispatch::LocalDispatcher;
    use crate::diagnostics::{DiagnosticCategory, Severity};

    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let policies = sdur_policies(2);
    let sets = krd_sets(1);
    let bp = 0.01;

    let orch_base = sdur_orchestrator();
    let inputs_bump = sdur_inputs(&policies, &configs, &sets, false);
    let pass_bump = orch_base.duration_pass_policies(&inputs_bump);
    let bump_out = orch_base
        .block_key_rate_durations_with_method(
            &pass_bump,
            &inputs_bump,
            KeyRateConfig::bump_and_revalue(bp),
        )
        .expect("bump KRD");
    assert_eq!(
        bump_out.projections,
        pass_bump.len() * (2 * KRD_TENORS.len() + 1)
    );
    assert!(
        bump_out.key_rate[0].1 < -1.0,
        "reference 3m crediting response must be negative: {:?}",
        bump_out.key_rate[0]
    );

    for (label, use_gpu) in [("cpu", false), ("gpu", true)] {
        let orch = sdur_orchestrator()
            .with_reserve_dispatcher(Arc::new(LocalDispatcher::default().with_use_gpu(use_gpu)));
        let inputs_ad = sdur_inputs(&policies, &configs, &sets, false);
        let pass_ad = orch.duration_pass_policies(&inputs_ad);
        let ad_out = orch
            .block_key_rate_durations_with_method(
                &pass_ad,
                &inputs_ad,
                KeyRateConfig::ad_single_pass(bp),
            )
            .expect("chunked UL curve-coupled AD KRD");

        assert!(
            !ad_out.fell_back_to_bump,
            "{label}: UlStandard curve-coupled UL must run chunked AD, not bump"
        );
        assert_eq!(
            ad_out.projections,
            pass_ad.len() * 2,
            "{label}: 6 tenors must run in 2 3-lane chunks (vs. 13 bump passes)"
        );
        assert!(
            !inputs_ad
                .collector
                .snapshot()
                .iter()
                .any(|d| d.category == DiagnosticCategory::KernelFallback),
            "{label}: unexpected KernelFallback warning"
        );
        assert_eq!(ad_out.key_rate.len(), bump_out.key_rate.len());
        let tol = 1e-5;
        for (&(t_ad, d_ad), &(t_b, d_b)) in ad_out.key_rate.iter().zip(&bump_out.key_rate) {
            assert_eq!(t_ad, t_b);
            assert!(
                (d_ad - d_b).abs() < tol,
                "{label} tenor {t_ad}mo: AD {d_ad:.8} vs bump {d_b:.8} (diff={:.3e}, tol={tol:.1e})",
                (d_ad - d_b).abs()
            );
        }
        assert!(
            ad_out.key_rate[0].1 < -1.0,
            "{label}: negative 3m crediting-response KRD preserved: {:?}",
            ad_out.key_rate[0]
        );
        let parallel = orch_base
            .block_stats_under_scenario(&pass_bump, 0, 0, false, Some(&edur_cfg(bp)))
            .effective
            .expect("parallel effective duration");
        let krd_sum: f64 = ad_out.key_rate.iter().map(|(_, d)| d).sum();
        assert!(
            (krd_sum - parallel).abs() < tol,
            "{label}: Σ KRD {krd_sum:.8} vs parallel {parallel:.8}"
        );
    }

    // Discontinuity fallback: thinly-funded UL (`av = 20.0`, `prem = 0.0`) hits `av == 0`
    // jump -> emits `ul_ad_discontinuity_bump_fallback` Warning and falls back cleanly.
    let mut thin_policies = sdur_policies(1);
    thin_policies[0].state.account_value = 20.0;
    let orch_disp =
        sdur_orchestrator().with_reserve_dispatcher(Arc::new(LocalDispatcher::default()));
    let inputs_thin = sdur_inputs(&thin_policies, &configs, &sets, false);
    let pass_thin = orch_disp.duration_pass_policies(&inputs_thin);
    let thin_out = orch_disp
        .block_key_rate_durations_with_method(
            &pass_thin,
            &inputs_thin,
            KeyRateConfig::ad_single_pass(10.0),
        )
        .expect("thin UL jump fallback KRD");
    assert!(thin_out.fell_back_to_bump);
    assert!(
        inputs_thin.collector.snapshot().iter().any(|d| {
            d.category == DiagnosticCategory::KernelFallback
                && d.severity == Severity::Warning
                && d.message.contains("ul_ad_discontinuity_bump_fallback")
        }),
        "expected ul_ad_discontinuity_bump_fallback warning"
    );
}

/// Semantic parity guard for `KeyRateMethod::AdSinglePass`: when a valuation's
/// reserve diverges from prospective `PV(-ncf)` (custom `reserve_fn`, non-linear
/// recipe floor, or a zero floor that binds on a shifted leg), AD KRD must NOT
/// silently differentiate `PV(-ncf)`. It emits a tracked `KernelFallback`
/// warning and falls back to `BumpAndRevalue`, matching bump bit-for-bit.
#[test]
fn ad_krd_falls_back_on_non_linear_recipe_custom_reserve_fn_and_zero_floor() {
    use crate::alm::reserve_dispatch::LocalDispatcher;
    use crate::diagnostics::{DiagnosticCategory, Severity};
    use flexible_engine::reserve_recipe::FloorKind;
    use flexible_engine::types::ProjectionBasis;

    let mortality = test_mortality();
    let policies = sdur_policies(2);
    let sets = krd_sets(1);
    let orch = sdur_orchestrator();
    let bp = 10.0;

    // 1. Custom `reserve_fn` (`pv_benefits + 5000` instead of `pv_benefits - pv_premiums`)
    //    with `recipe: None` on cash-flow-invariant Guaranteed UL: pre-flight guard
    //    rejects AD and emits `ad_krd_reserve_mismatch_fallback` before falling back.
    {
        let mut configs = sdur_configs(&mortality, true);
        let val = &mut configs.get_mut(SDUR_PK).unwrap().valuations[0];
        val.assumptions.projection_basis = ProjectionBasis::Guaranteed;
        val.recipe = None;
        val.reserve_fn = Arc::new(|acc| acc.pv_benefits + 5_000.0);

        let inputs_ad = sdur_inputs(&policies, &configs, &sets, false);
        let pass_ad = orch.duration_pass_policies(&inputs_ad);
        let _ad_out = orch.block_key_rate_durations_with_method(
            &pass_ad,
            &inputs_ad,
            KeyRateConfig::ad_single_pass(bp),
        );
        assert!(
            inputs_ad.collector.snapshot().iter().any(|d| {
                d.category == DiagnosticCategory::KernelFallback
                    && d.severity == Severity::Warning
                    && d.message.contains("ad_krd_reserve_mismatch_fallback")
            }),
            "expected ad_krd_reserve_mismatch_fallback warning"
        );
    }

    // 2. Non-linear recipe (`FloorKind::Csv`) on cash-flow-invariant Guaranteed UL.
    {
        let mut configs = sdur_configs(&mortality, true);
        let val = &mut configs.get_mut(SDUR_PK).unwrap().valuations[0];
        val.assumptions.projection_basis = ProjectionBasis::Guaranteed;
        val.recipe
            .as_mut()
            .unwrap()
            .floors
            .stack
            .push(FloorKind::CashSurrenderValue);

        let inputs_ad = sdur_inputs(&policies, &configs, &sets, false);
        let pass_ad = orch.duration_pass_policies(&inputs_ad);
        let ad_out = orch
            .block_key_rate_durations_with_method(
                &pass_ad,
                &inputs_ad,
                KeyRateConfig::ad_single_pass(bp),
            )
            .expect("non-linear recipe fallback KRD");

        let inputs_bump = sdur_inputs(&policies, &configs, &sets, false);
        let pass_bump = orch.duration_pass_policies(&inputs_bump);
        let bump_out = orch
            .block_key_rate_durations_with_method(
                &pass_bump,
                &inputs_bump,
                KeyRateConfig::bump_and_revalue(bp),
            )
            .expect("non-linear recipe bump KRD");

        assert!(ad_out.fell_back_to_bump);
        assert_eq!(ad_out.key_rate, bump_out.key_rate);
        assert!(
            inputs_ad.collector.snapshot().iter().any(|d| {
                d.category == DiagnosticCategory::KernelFallback
                    && d.severity == Severity::Warning
                    && d.message.contains("ad_krd_reserve_mismatch_fallback")
            }),
            "expected ad_krd_reserve_mismatch_fallback warning for CSV floor recipe"
        );
    }

    // 3. Zero floor binding on a shifted leg: barely positive PV with `FloorKind::Zero`
    //    and a wide shift so one shifted leg crosses zero -> `ad_krd_zero_floor_fallback`.
    {
        let mut configs = sdur_configs(&mortality, true);
        let val = &mut configs.get_mut(SDUR_PK).unwrap().valuations[0];
        val.assumptions.projection_basis = ProjectionBasis::Guaranteed;
        val.premium_per_payment = None;
        val.recipe
            .as_mut()
            .unwrap()
            .floors
            .stack
            .push(FloorKind::Zero);

        // Tune annual premium on a single policy so base PV is small & positive,
        // meaning a ±200 bp rate shift pushes pv_up to 0 under the zero floor.
        let mut near_zero_policies = sdur_policies(1);
        near_zero_policies[0].state = PolicyState::with_details(50_000.0, 250_000.0, 35);
        // Find a premium that leaves a small positive base PV (> 0, < 200) so
        // a ±200 bp rate shift pushes a shifted leg across zero under the floor.
        let mut low = 0.0_f64;
        let mut high = 100_000.0_f64;
        for _ in 0..40 {
            let mid = 0.5 * (low + high);
            near_zero_policies[0].overrides.annual_premium = mid;
            let probe_inputs = sdur_inputs(&near_zero_policies, &configs, &sets, false);
            let probe_pass = orch.duration_pass_policies(&probe_inputs);
            let pv = orch
                .project_under_scenario(
                    &probe_pass[0],
                    actuarial_math::scenario::dirsa::ScenarioView::Base(
                        &sets[SDUR_PK].as_slice()[0],
                    ),
                    0,
                )
                .map_or(0.0, |(pv, _)| pv);
            if pv > 25.0 {
                low = mid;
            } else {
                high = mid;
            }
        }
        near_zero_policies[0].overrides.annual_premium = low;

        let inputs_ad = sdur_inputs(&near_zero_policies, &configs, &sets, false);
        let pass_ad = orch.duration_pass_policies(&inputs_ad);
        let ad_out = orch
            .block_key_rate_durations_with_method(
                &pass_ad,
                &inputs_ad,
                KeyRateConfig::ad_single_pass(200.0),
            )
            .expect("zero-floor binding fallback KRD");

        let inputs_bump = sdur_inputs(&near_zero_policies, &configs, &sets, false);
        let pass_bump = orch.duration_pass_policies(&inputs_bump);
        let bump_out = orch
            .block_key_rate_durations_with_method(
                &pass_bump,
                &inputs_bump,
                KeyRateConfig::bump_and_revalue(200.0),
            )
            .expect("zero-floor binding bump KRD");

        assert!(
            ad_out.fell_back_to_bump,
            "zero floor binding on shifted leg must fall back to bump (low={low}, pv_base={}, krd={:?})",
            ad_out.pv_base, ad_out.key_rate,
        );
        assert_eq!(ad_out.key_rate, bump_out.key_rate);
        assert!(
            inputs_ad.collector.snapshot().iter().any(|d| {
                d.category == DiagnosticCategory::KernelFallback
                    && d.severity == Severity::Warning
                    && d.message.contains("ad_krd_zero_floor_fallback")
            }),
            "expected ad_krd_zero_floor_fallback warning, got: {:?}",
            inputs_ad.collector.snapshot()
        );
    }

    // 4. Curve-coupled UL with `FloorKind::Zero` on a dispatched block must
    //    NOT bypass per-policy zero flooring via block-summed chunked UL AD KRD.
    {
        let mut configs = sdur_configs(&mortality, true);
        let val = &mut configs.get_mut(SDUR_PK).unwrap().valuations[0];
        val.recipe
            .as_mut()
            .unwrap()
            .floors
            .stack
            .push(FloorKind::Zero);

        let orch_disp =
            sdur_orchestrator().with_reserve_dispatcher(Arc::new(LocalDispatcher::default()));
        let inputs_ad = sdur_inputs(&policies, &configs, &sets, false);
        let pass_ad = orch_disp.duration_pass_policies(&inputs_ad);
        let ad_out = orch_disp
            .block_key_rate_durations_with_method(
                &pass_ad,
                &inputs_ad,
                KeyRateConfig::ad_single_pass(bp),
            )
            .expect("curve-coupled floor_at_zero fallback KRD");
        assert!(ad_out.fell_back_to_bump);
    }
}

/// Dropped policies in KRD (both `AdSinglePass` and `BumpAndRevalue`) must emit
/// a `Severity::Warning` `EffectiveDurationSkipped` (`krd_policies_dropped`)
/// diagnostic instead of silently dropping policies or silently returning `None`.
#[test]
fn krd_emits_diagnostic_when_policies_are_dropped_partial_and_total() {
    use crate::diagnostics::{DiagnosticCategory, Severity};
    use flexible_engine::types::ProjectionBasis;

    let mortality = test_mortality();
    let mut configs = sdur_configs(&mortality, true);
    configs.get_mut(SDUR_PK).unwrap().valuations[0]
        .assumptions
        .projection_basis = ProjectionBasis::Guaranteed;
    let sets = krd_sets(1);
    let orch = sdur_orchestrator();

    for (label, cfg) in [
        ("ad_single_pass", KeyRateConfig::ad_single_pass(10.0)),
        ("bump_and_revalue", KeyRateConfig::bump_and_revalue(10.0)),
    ] {
        // Partial drop: policy 0 has positive PV, policy 1 has huge recurring
        // premium (net asset ⇒ non-positive PV ⇒ dropped).
        let mut partial = sdur_policies(2);
        partial[1].overrides.annual_premium = 100_000.0;
        let inputs_partial = sdur_inputs(&partial, &configs, &sets, false);
        let pass_partial = orch.duration_pass_policies(&inputs_partial);
        let out_partial = orch
            .block_key_rate_durations_with_method(&pass_partial, &inputs_partial, cfg)
            .expect("partial drop must still resolve KRD for surviving policy");
        assert_eq!(out_partial.dropped_policies, 1, "{label}: dropped count");
        assert!(
            inputs_partial.collector.snapshot().iter().any(|d| {
                d.category == DiagnosticCategory::EffectiveDurationSkipped
                    && d.severity == Severity::Warning
                    && d.message.contains("krd_policies_dropped")
                    && d.message.contains("1/2")
            }),
            "{label}: expected krd_policies_dropped warning for 1/2 drop, got: {:?}",
            inputs_partial.collector.snapshot()
        );

        // Total drop: all policies are net assets ⇒ returns None WITH warning.
        let mut all_dropped = sdur_policies(2);
        all_dropped[0].overrides.annual_premium = 100_000.0;
        all_dropped[1].overrides.annual_premium = 100_000.0;
        let inputs_all = sdur_inputs(&all_dropped, &configs, &sets, false);
        let pass_all = orch.duration_pass_policies(&inputs_all);
        let out_all = orch.block_key_rate_durations_with_method(&pass_all, &inputs_all, cfg);
        assert!(out_all.is_none(), "{label}: all dropped must return None");
        assert!(
            inputs_all.collector.snapshot().iter().any(|d| {
                d.category == DiagnosticCategory::EffectiveDurationSkipped
                    && d.severity == Severity::Warning
                    && d.message.contains("krd_policies_dropped")
                    && d.message.contains("2/2")
            }),
            "{label}: expected krd_policies_dropped warning for 2/2 drop, got: {:?}",
            inputs_all.collector.snapshot()
        );
    }

    // Missing Jacobian on `AdSinglePass` (`discount_derive: None`): returns None WITH warning.
    let mut no_derive = sdur_configs(&mortality, false);
    no_derive.get_mut(SDUR_PK).unwrap().valuations[0]
        .assumptions
        .projection_basis = ProjectionBasis::Guaranteed;
    let policies = sdur_policies(1);
    let inputs_no_jac = sdur_inputs(&policies, &no_derive, &sets, false);
    let pass_no_jac = orch.duration_pass_policies(&inputs_no_jac);
    let out_no_jac = orch.block_key_rate_durations_with_method(
        &pass_no_jac,
        &inputs_no_jac,
        KeyRateConfig::ad_single_pass(10.0),
    );
    assert!(out_no_jac.is_none());
    assert!(
        inputs_no_jac.collector.snapshot().iter().any(|d| {
            d.category == DiagnosticCategory::EffectiveDurationSkipped
                && d.severity == Severity::Warning
                && d.message.contains("missing_jacobian=1")
        }),
        "expected missing_jacobian=1 warning, got: {:?}",
        inputs_no_jac.collector.snapshot()
    );
}

/// `AlmRunResult.executed_krd_method` and `resolve_executed_krd_method` record
/// the KRD method that actually executed (conservative worst-method across blocks
/// and scenarios), rather than blindly copying the configured method.
#[test]
fn executed_krd_method_tracks_actual_execution_and_conservative_merge() {
    use crate::alm::resolve_executed_krd_method;
    use crate::alm::scenario_runner::ScenarioSummary;
    use flexible_engine::duration_stats::KeyRateMethod;
    use flexible_engine::types::ProjectionBasis;

    // Conservative merge invariant: order-independent, BumpAndRevalue wins over AdSinglePass.
    assert_eq!(resolve_executed_krd_method([None, None]), None);
    assert_eq!(
        resolve_executed_krd_method([Some(KeyRateMethod::AdSinglePass), None]),
        Some(KeyRateMethod::AdSinglePass)
    );
    assert_eq!(
        resolve_executed_krd_method([
            Some(KeyRateMethod::AdSinglePass),
            Some(KeyRateMethod::BumpAndRevalue),
        ]),
        Some(KeyRateMethod::BumpAndRevalue)
    );
    assert_eq!(
        resolve_executed_krd_method([
            Some(KeyRateMethod::BumpAndRevalue),
            Some(KeyRateMethod::AdSinglePass),
        ]),
        Some(KeyRateMethod::BumpAndRevalue)
    );

    // End-to-end ALM run on cash-flow-invariant UL with `AdSinglePass` records `AdSinglePass`.
    let mortality = test_mortality();
    let mut configs = sdur_configs(&mortality, true);
    configs.get_mut(SDUR_PK).unwrap().valuations[0]
        .assumptions
        .projection_basis = ProjectionBasis::Guaranteed;
    let mut dur_cfg = sdur_config(2, 4, 1e-12, 0);
    dur_cfg.key_rate = Some(KeyRateConfig::ad_single_pass(10.0));

    let mut alm_orch = sdur_orchestrator();
    alm_orch.set_stochastic_duration(Some(dur_cfg));
    alm_orch.set_key_rate(Some(KeyRateConfig::ad_single_pass(10.0)));
    let mut blocks = vec![test_block("block_0", SDUR_PK, 2)];
    blocks[0].policies = sdur_policies(2);
    let econ = EconomicScenario {
        months: (0..2)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: Some(YieldCurve::new(vec![
                    (12, 0.030),
                    (60, 0.038),
                    (120, 0.042),
                    (360, 0.046),
                ])),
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
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(
        SDUR_PK.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04),
    );
    let result = alm_orch.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&configs),
        None,
    );
    assert_eq!(
        result.executed_krd_method,
        Some(KeyRateMethod::AdSinglePass)
    );
    let summary = ScenarioSummary::from_alm_result(0, result);
    assert_eq!(
        summary.executed_krd_method,
        Some(KeyRateMethod::AdSinglePass)
    );
}

/// T-504 (VA cash flows): single-pass AD KRD matches 1 bp central FD within 1e-5
/// per tenor and sums to parallel duration within 1e-5 for both mean PV
/// (`NetGuaranteeCostPv`) and `Ag43Gpvad` CTE70 (respecting Danskin `t*` truncation),
/// and pairs cleanly with asset KRDs via `pair_key_rate_gaps`.
#[test]
fn ad_krd_va_cash_flows_matches_bump_for_pv_and_gpvad_cte70() {
    use actuarial_math::gpu::VaValuationMetric;
    use actuarial_math::interest::bootstrap_par_to_spot;

    let par_curve = vec![
        (3, 0.030),
        (12, 0.034),
        (24, 0.038),
        (60, 0.042),
        (120, 0.046),
        (360, 0.050),
    ];
    // 20 scenarios × 120 months with distinct peaks (t*) and spread tail values so
    // CTE70 selects the top 6 scenarios without ties.
    let scenario_cfs: Vec<Vec<f64>> = (0..20usize)
        .map(|s| {
            let severity = (s as f64 + 1.0) / 20.0;
            let peak_m = 36 + (s % 5) * 18;
            (0..120usize)
                .map(|m| {
                    if m < peak_m {
                        let ramp = (m as f64 + 1.0) / peak_m as f64;
                        severity * 1_200.0 * ramp - 120.0
                    } else {
                        -220.0
                    }
                })
                .collect()
        })
        .collect();

    let eval_va_on = |curve: &[(u32, f64)], metric: VaValuationMetric, cte_level: f64| -> f64 {
        let spot = bootstrap_par_to_spot(curve, 2);
        let mut pvs: Vec<f64> = scenario_cfs
            .iter()
            .map(|cfs| {
                let mut cum = 0.0;
                let mut max_pv = 0.0;
                for (m, &cf) in cfs.iter().enumerate() {
                    cum += cf * spot.discount_factor((m + 1) as u32);
                    if cum > max_pv {
                        max_pv = cum;
                    }
                }
                match metric {
                    VaValuationMetric::Ag43Gpvad => max_pv,
                    _ => cum,
                }
            })
            .collect();
        if cte_level <= 0.0 {
            pvs.iter().sum::<f64>() / pvs.len() as f64
        } else {
            pvs.sort_by(|a, b| b.total_cmp(a));
            let tail_n = ((1.0 - cte_level) * pvs.len() as f64).round() as usize;
            pvs.iter().take(tail_n).sum::<f64>() / tail_n as f64
        }
    };

    let dy = 1e-4;
    for (label, metric, cte) in [
        ("mean_pv", VaValuationMetric::NetGuaranteeCostPv, 0.0),
        ("gpvad_cte70", VaValuationMetric::Ag43Gpvad, 0.70),
    ] {
        let (pv_base, ad_krds) =
            va_cash_flows_key_rate_durations_ad(&scenario_cfs, &par_curve, 2, metric, cte)
                .expect("bootstrap")
                .expect("positive PV");
        assert!((pv_base - eval_va_on(&par_curve, metric, cte)).abs() < 1e-8);
        for (k, &(tenor, ad_krd)) in ad_krds.iter().enumerate() {
            let mut down = par_curve.clone();
            let mut up = par_curve.clone();
            down[k].1 -= dy;
            up[k].1 += dy;
            let fd_krd = (eval_va_on(&down, metric, cte) - eval_va_on(&up, metric, cte))
                / (2.0 * dy * pv_base);
            assert!(
                (ad_krd - fd_krd).abs() < 1e-5,
                "VA {label} tenor {tenor}mo: AD {ad_krd:.8} vs FD {fd_krd:.8}"
            );
        }
        let down_par: Vec<(u32, f64)> = par_curve.iter().map(|&(t, r)| (t, r - dy)).collect();
        let up_par: Vec<(u32, f64)> = par_curve.iter().map(|&(t, r)| (t, r + dy)).collect();
        let par_dur = (eval_va_on(&down_par, metric, cte) - eval_va_on(&up_par, metric, cte))
            / (2.0 * dy * pv_base);
        let krd_sum: f64 = ad_krds.iter().map(|(_, d)| d).sum();
        assert!(
            (krd_sum - par_dur).abs() < 1e-5,
            "VA {label}: Σ KRD {krd_sum:.8} vs parallel {par_dur:.8}"
        );

        let asset_krd: Vec<(u32, f64)> = par_curve.iter().map(|&(t, _)| (t, 0.5)).collect();
        let (gaps, unmatched) = pair_key_rate_gaps(&ad_krds, &asset_krd);
        assert_eq!(gaps.len(), par_curve.len());
        assert!(unmatched.is_empty());
    }
}

/// Insurance in force is inforce-weighted, and this test exists to fail if
/// anyone ever "simplifies" it into a plain sum.
///
/// A plain sum of `death_benefit` is a perfectly reasonable-looking line of
/// code that reports a cohort which is 40% lapsed at full face. The numbers
/// below are chosen so the two answers cannot be confused: the naive sum is
/// 1,500,000 and the correct answer is 800,000.
#[test]
fn insurance_in_force_is_weighted_by_inforce() {
    let periods = vec![
        MonthlyPeriod {
            death_benefit: 1_000_000.0,
            surrender_value: 10_000.0,
            eom_inforce: 0.5,
            ..Default::default()
        },
        MonthlyPeriod {
            death_benefit: 500_000.0,
            surrender_value: 4_000.0,
            eom_inforce: 0.6,
            ..Default::default()
        },
    ];

    let (face, csv, gcv) = inforce_weighted_exposure(&periods);
    assert_eq!(gcv, 0.0, "no product here carries a guaranteed cash value");
    assert!((face - 800_000.0).abs() < 1e-6, "face was {face}");
    assert!((csv - 7_400.0).abs() < 1e-6, "csv was {csv}");
}

/// No periods is zero exposure, not a panic. Months where every policy has
/// already gone away are ordinary at the far end of a projection.
#[test]
fn no_periods_is_no_exposure() {
    assert_eq!(inforce_weighted_exposure(&[]), (0.0, 0.0, 0.0));
}

/// A policy whose month cannot be stepped departs, as before, but the
/// diagnostic now says why: the engine's own error, not a generic line.
/// The table has 100 policy years and the policy is in year 101, so the
/// cycle's context cannot be built.
#[test]
fn a_failed_step_reports_the_engines_error() {
    let pk = "UL_TEST";
    let mortality = test_mortality();
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let assumptions_by_product = HashMap::from([(pk.to_string(), assumptions.clone())]);
    let products = HashMap::from([(
        pk.to_string(),
        Arc::new(BlockProduct::from(test_product(pk))),
    )]);
    let credited = BTreeMap::from([(pk.to_string(), 0.04 / 12.0)]);
    let past_the_table = |block: &mut BlockState| {
        for p in block.policies.iter_mut() {
            p.state.policy_month = 100 * 12 + 1;
        }
    };

    let probe = {
        let mut block = test_block("block_0", pk, 1);
        past_the_table(&mut block);
        let entry = &mut block.policies[0];
        AlmOrchestrator::new(products.clone())
            .engine
            .run_cycle_with_overrides(
                &mut entry.state,
                &test_product(pk),
                &entry.overrides,
                &assumptions,
                0.0,
            )
            .expect_err("policy year 101 is past a 100-year table")
            .to_string()
    };

    for parallel in [false, true] {
        let orchestrator = AlmOrchestrator::new(products.clone());
        let mut block = test_block("block_0", pk, 2);
        past_the_table(&mut block);
        let collector = DiagnosticCollector::new();
        let product_idx_map: HashMap<&str, usize> = HashMap::from([(pk, 0)]);
        let mut patched = assumptions_by_product[pk].clone();
        patched.credited_rate_monthly = credited[pk];
        patched.alm_month = 1;
        let patched_ul: HashMap<(&str, usize), FlexibleAssumptions<'_>> =
            HashMap::from([((pk, 0), patched)]);
        let iswl_guar_monthly: HashMap<&str, f64> = HashMap::new();
        let cohort_flags = ReserveCohortFlags {
            fixed: false,
            iswl: false,
            par_wl: false,
        };
        let step = if parallel {
            AlmOrchestrator::step_policies_parallel
        } else {
            AlmOrchestrator::step_policies_sequential
        };
        let par_wl_inputs = BTreeMap::new();
        let scenario = orchestrator.scenario_state();
        let batch_ctx = liability_step::PolicyStepBatchCtx {
            scenario_id: 0,
            scenario: &scenario,
            product_idx_map: &product_idx_map,
            credited_rate_monthly: &credited,
            par_wl_inputs: &par_wl_inputs,
            patched_ul_assumptions: &patched_ul,
            iswl_guaranteed_rate_monthly: &iswl_guar_monthly,
            cohort_flags,
            assumptions_by_product: &assumptions_by_product,
            current_mvr: None,
            reinsurance_ctx: None,
            block_id: "block_0",
            month: 1,
            pop_mode: liability_step::PopulationCaptureMode::FullAudit,
            cv_mode: liability_step::ContractValueCaptureMode::FullAudit,
        };
        let liability_step::MergedStepChunks {
            periods,
            monthly_reinsurance: monthly_reins,
            ..
        } = step(
            &orchestrator,
            &mut block.policies,
            None,
            None,
            &batch_ctx,
            &collector,
        );
        assert!(monthly_reins.is_none());
        assert_eq!(periods.len(), 2, "both depart (parallel: {parallel})");
        assert!(block.policies.iter().all(|p| p.state.inforce == 0.0));
        let failed: Vec<_> = collector
            .snapshot()
            .into_iter()
            .filter(|d| d.category == crate::diagnostics::DiagnosticCategory::PolicyStepFailed)
            .collect();
        assert_eq!(failed.len(), 2, "parallel: {parallel}");
        for d in failed {
            assert!(
                d.message.contains(&probe),
                "parallel {parallel}: {:?} lacks the engine's error {probe:?}",
                d.message
            );
        }
    }
}

/// CORE-1 (#296): 60-policy parity between `compute_block_reserves_parallel`
/// (`policy_parallel_threshold = 50`) and `compute_block_reserves`
/// (`policy_parallel_threshold = usize::MAX`) when `discount_derive`,
/// `earned_rate_spec` (`Naer`), `InflationMode::Scenario`, and non-empty
/// `InnerLoopInitializer` overrides are active.
#[test]
fn core1_parallel_reserves_match_sequential_across_per_firing_series_and_overrides() {
    use crate::alm::bond_portfolio::BondPortfolioAssetModel;
    use crate::alm::credited_rate::DeclaredSchedule;
    use crate::alm::inner_loop_init::{
        InnerLoopInitContext, InnerLoopInitializer, ScalarOverrides,
    };
    use flexible_engine::assumption_bundle::{Frequency, InflationConfig, InflationMode};
    use flexible_engine::assumptions::resolved::ResolvedExpenses;
    use flexible_engine::discount_spec::DiscountDeriveParams;
    use flexible_engine::earned_rate_spec::{
        EarnedRateSpec, GrossYieldSource, NewMoneyParams, RunoffParams,
    };
    use flexible_engine::expense_category::{
        ColumnSpec, ColumnSpecs, DurationRow, ExpenseCategory,
    };
    use flexible_engine::reserve_recipe::{
        ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec, ReserveRecipe, ValuationPremiumSpec,
    };

    struct NonEmptyOverrideInit;
    impl InnerLoopInitializer for NonEmptyOverrideInit {
        fn initialize(&self, _ctx: &InnerLoopInitContext<'_>) -> ScalarOverrides {
            ScalarOverrides {
                discount_rate: Some(0.042),
                credited_rate_monthly: Some(0.0032),
            }
        }
    }

    let mort = test_mortality();
    let scen_expenses = ResolvedExpenses::new(
        "scen_exp".into(),
        InflationConfig {
            mode: InflationMode::Scenario,
            base_date: None,
            rate: None,
            vector: None,
            vector_frequency: Frequency::default(),
            scenario_index: None,
            real_rate: Some(0.01),
            margin: Some(0.002),
            rationale: String::new(),
        },
        vec![ExpenseCategory {
            name: "maintenance".into(),
            deferrable: false,
            columns: ColumnSpecs {
                per_policy: ColumnSpec {
                    inflate: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            durations: vec![DurationRow {
                from: 1,
                per_policy: 60.0,
                ..Default::default()
            }],
            ..Default::default()
        }],
    );

    let mut val_assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(60);
    val_assumptions.expenses = Some(&scen_expenses);
    val_assumptions.discount_derive = Some(DiscountDeriveParams {
        rating: "A".into(),
        asset_class: "Corporate".into(),
        spread_bps: 75.0,
        coupon_frequency: 2,
    });
    val_assumptions.earned_rate_spec = Some(EarnedRateSpec::Naer {
        gross_yield: GrossYieldSource::FromPortfolio,
        default_charge: 0.001,
        expense_charge: 0.001,
        new_money: NewMoneyParams {
            rating: "A".into(),
            tenor_months: 120,
            spread_bps: 90.0,
        },
        runoff: RunoffParams { horizon_months: 48 },
    });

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

    let make_val = |basis_name: &str| InnerLoopValuation {
        basis_name: basis_name.to_string(),
        assumptions: val_assumptions.clone(),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: Some(250.0),
        floor_at_zero: false,
        recipe: Some(recipe.clone()),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let inner_cfg = InnerLoopConfig {
        valuations: vec![make_val("no_override"), make_val("with_override")],
        frequency: InnerLoopFrequency::Monthly,
        stochastic: None,
    };
    let inner_configs = HashMap::from([("UL_CORE1".to_string(), inner_cfg)]);
    let mut init_map: HashMap<String, Box<dyn InnerLoopInitializer>> = HashMap::new();
    init_map.insert("with_override".to_string(), Box::new(NonEmptyOverrideInit));

    let econ = EconomicScenario {
        months: (0..12)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.032 + 0.001 * m as f64,
                credit_spread: 0.01,
                yield_curve: Some(YieldCurve::new(vec![
                    (12, 0.03 + 0.001 * m as f64),
                    (60, 0.035 + 0.001 * m as f64),
                    (120, 0.04 + 0.001 * m as f64),
                ])),
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    };
    let run_cfg = AlmRunConfig {
        projection_months: 3,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };

    let run_with_threshold = |threshold: usize| -> (
        AlmRunResult,
        HashMap<(String, u32, String), flexible_engine::breakdown::ReserveBreakdown>,
    ) {
        let mut products = HashMap::new();
        products.insert(
            "UL_CORE1".to_string(),
            Arc::new(BlockProduct::from(test_product("UL_CORE1"))),
        );
        let par_cfg = AlmParallelConfig {
            policy_parallel_threshold: threshold,
            ..AlmParallelConfig::default()
        };
        let mut orch = AlmOrchestrator::with_parallel_config(products, par_cfg);
        orch.set_audit_policies(HashSet::from(["P0".to_string()]));

        let mut blocks = vec![test_block("B_CORE1", "UL_CORE1", 60)];
        let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        asset_models.insert(
            "B_CORE1".to_string(),
            Box::new(BondPortfolioAssetModel::new()),
        );
        let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
        strategies.insert(
            "B_CORE1".to_string(),
            Box::new(DeclaredSchedule {
                rates: vec![0.04; 12],
            }),
        );
        let outer_assumptions = HashMap::from([(
            "UL_CORE1".to_string(),
            FlexibleAssumptions::new(&mort, 0.04),
        )]);

        let collector = DiagnosticCollector::new();
        let res = orch.run_with_diagnostics(
            &mut blocks,
            &run_cfg,
            &asset_models,
            &strategies,
            &outer_assumptions,
            Some(&inner_configs),
            Some(&init_map),
            &collector,
        );
        let breakdowns = orch.audit_reserve_breakdowns.lock().unwrap().clone();
        (res, breakdowns)
    };

    let (par_res, par_bd) = run_with_threshold(50);
    let (seq_res, seq_bd) = run_with_threshold(usize::MAX);

    assert!(
        !par_res.diagnostics.iter().any(|d| {
            d.category == crate::diagnostics::DiagnosticCategory::ReserveCalculationFailed
        }),
        "parallel reserve computation must not emit ReserveCalculationFailed: {:?}",
        par_res.diagnostics,
    );
    assert_eq!(
        par_res.block_results["B_CORE1"].len(),
        seq_res.block_results["B_CORE1"].len(),
    );

    for (m_par, m_seq) in par_res.block_results["B_CORE1"]
        .iter()
        .zip(seq_res.block_results["B_CORE1"].iter())
    {
        for basis in ["no_override", "with_override"] {
            let r_par = m_par.total_reserves[basis];
            let r_seq = m_seq.total_reserves[basis];
            assert!(
                (r_par - r_seq).abs() < 1e-6,
                "month {} basis {basis}: parallel ({r_par}) != sequential ({r_seq})",
                m_par.month,
            );
            assert!(r_par.is_finite() && r_par != 0.0);
        }
    }

    // Audit breakdowns on both bases carry the Scenario inflation series in parallel and sequential.
    for basis in ["no_override", "with_override"] {
        let key = ("P0".to_string(), 1, basis.to_string());
        let b_par = par_bd.get(&key).expect("parallel audit breakdown present");
        let b_seq = seq_bd
            .get(&key)
            .expect("sequential audit breakdown present");
        assert!(
            b_par.expense_inflation.is_some(),
            "basis {basis}: expense_inflation must be populated"
        );
        assert_eq!(b_par.expense_inflation, b_seq.expense_inflation);
    }
}

/// CORE-4 (#296): 2-scenario `ScenarioRunner` run clears `grade_anchors`,
/// all audit/provenance maps, `DirectionChangeDetector` baselines, and
/// overwrites `asset_portfolio.policy_loans` (`=` instead of `+=`), so
/// Scenario 2 matches a fresh `AlmOrchestrator` bit-for-bit.
#[test]
fn core4_scenario_runner_resets_grade_anchors_audits_detector_and_policy_loans() {
    use crate::alm::bond_portfolio::BondPortfolioAssetModel;
    use crate::alm::credited_rate::PriorMonthEarned;
    use crate::alm::direction_change::{
        DirectionChange, DirectionChangeDetector, DirectionChangeEmitter, DirectionChangeThresholds,
    };
    use crate::alm::scenario_runner::{ScenarioRunConfig, ScenarioRunner};
    use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};
    use flexible_engine::loans::{LoanState, PolicyLoanSpec};
    use flexible_engine::product_config::LoanInterestConvention;
    use flexible_engine::reserve_grading::{GradeShape, LoadingForm};
    use flexible_engine::scenario_registry::ScenarioRegistry;
    use flexible_engine::valuation_method::ValuationMethodLibrary;

    struct RecordingEmitter(Arc<Mutex<Vec<(u32, String)>>>);
    impl DirectionChangeEmitter for RecordingEmitter {
        fn emit(&self, change: &DirectionChange) {
            self.0
                .lock()
                .unwrap()
                .push((change.month(), change.kind().to_string()));
        }
    }

    let lib =
        ValuationMethodLibrary::from_directory(std::path::Path::new("../data/valuation-methods"))
            .expect("library loads");
    let recipe = lib
        .get("vm20_reported_max_npr_dr_sr")
        .expect("vm20_reported_max_npr_dr_sr present")
        .as_recipe();
    let set_name = recipe.requires_scenario_set_fanout().unwrap().to_string();

    let mut registry = ScenarioRegistry::new();
    let inner_scenarios: Vec<GeneratedScenario> = (1..=16)
        .map(|i| GeneratedScenario {
            scenario_index: i - 1,
            months: (0..24)
                .map(|m| GeneratedMonth {
                    month: m,
                    risk_free_rate: 0.025 + 0.002 * (i as f64),
                    credit_spread: 0.01,
                    yield_curve: vec![(12, 0.035), (120, 0.04)],
                    equity_return: None,
                    asset_class_returns: None,
                    factor_values: [0.0; 3],
                    derived: Vec::new(),
                })
                .collect(),
        })
        .collect();
    registry
        .register_generated_set(&set_name, inner_scenarios)
        .unwrap();

    let mort = test_mortality();
    let prescribed_mort = test_mortality();
    let val = InnerLoopValuation {
        basis_name: "vm20".to_string(),
        assumptions: FlexibleAssumptions::new(&mort, 0.04).with_max_months(120),
        reserve_fn: Arc::new(|_| 0.0),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe),
        prescribed_assumptions: Some(
            FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(120),
        ),
        alt_min_assumptions: None,
        scenario_registry: Some(&registry),
    };
    let inner_configs = HashMap::from([(
        "UL_CORE4".to_string(),
        InnerLoopConfig {
            valuations: vec![val],
            frequency: InnerLoopFrequency::Monthly,
            stochastic: None,
        },
    )]);

    let mut product = test_product("UL_CORE4").with_db_option(DeathBenefitOption::LevelA);
    product.loan_spec = Some(PolicyLoanSpec {
        loan_interest_rate_monthly: 0.005,
        loan_credited_rate_monthly: 0.003,
        interest_convention: LoanInterestConvention::Arrears,
        preferred_loan_after_year: 0,
        preferred_interest_rate_monthly: 0.0,
        preferred_credited_rate_monthly: 0.0,
    });

    let mut initial_block = test_block("B_CORE4", "UL_CORE4", 1);
    initial_block.policies[0].state.account_value = 25_000.0;
    initial_block.policies[0].state.loan_state = Some(LoanState {
        loan_balance: 5_000.0,
        loaned_av: 5_000.0,
        ..Default::default()
    });
    // Pre-seed stale non-zero policy_loans on the portfolio to verify `=` overwrites it.
    initial_block.asset_portfolio.policy_loans = 999.0;
    let initial_blocks = vec![initial_block];

    let outer_scen = |idx: u32, rfr: f64| GeneratedScenario {
        scenario_index: idx,
        months: (0..6)
            .map(|m| GeneratedMonth {
                month: m,
                risk_free_rate: rfr,
                credit_spread: 0.01,
                yield_curve: vec![(12, rfr), (60, rfr + 0.005), (120, rfr + 0.01)],
                equity_return: None,
                asset_class_returns: None,
                factor_values: [rfr, 0.0, 0.0],
                derived: Vec::new(),
            })
            .collect(),
    };
    let scen1 = outer_scen(0, 0.08);
    let scen2 = outer_scen(1, 0.02);

    let build_orch = |events: Arc<Mutex<Vec<(u32, String)>>>| {
        let mut products = HashMap::new();
        products.insert(
            "UL_CORE4".to_string(),
            Arc::new(BlockProduct::from(product.clone())),
        );
        let mut orch = AlmOrchestrator::new(products);
        orch.set_audit_policies(HashSet::from(["P0".to_string()]));
        orch.set_grade_configs(HashMap::from([(
            "vm20".to_string(),
            GradeBasisConfig {
                m_months: 1,
                n_months: 2,
                form: LoadingForm::Additive,
                shape: GradeShape::Linear,
            },
        )]));
        let det = DirectionChangeDetector::with_emitter(
            DirectionChangeThresholds {
                reserve_change: 0.01,
                account_value_drop: 0.01,
                earned_rate_swing: 0.001,
                premium_variance: 0.05,
            },
            DiagnosticCollector::new(),
            Arc::new(RecordingEmitter(events)),
        );
        orch.add_event_handler(Arc::new(det));
        orch
    };

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert(
        "B_CORE4".to_string(),
        Box::new(BondPortfolioAssetModel::new()),
    );
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("B_CORE4".to_string(), Box::new(PriorMonthEarned));
    let outer_assumptions = HashMap::from([(
        "UL_CORE4".to_string(),
        FlexibleAssumptions::new(&mort, 0.04),
    )]);
    let s_cfg = ScenarioRunConfig {
        projection_months: 4,
        seed_credited_rate: 0.04,
        projection_start_date: TEST_START_DATE(),
    };

    let shared_events = Arc::new(Mutex::new(Vec::new()));
    let shared_orch = build_orch(Arc::clone(&shared_events));
    let multi = ScenarioRunner::run(
        &[scen1, scen2.clone()],
        &s_cfg,
        &initial_blocks,
        &shared_orch,
        &asset_models,
        &strategies,
        &outer_assumptions,
        Some(&inner_configs),
        None,
    );

    let fresh_events = Arc::new(Mutex::new(Vec::new()));
    let fresh_orch = build_orch(Arc::clone(&fresh_events));
    let single = ScenarioRunner::run(
        &[scen2],
        &s_cfg,
        &initial_blocks,
        &fresh_orch,
        &asset_models,
        &strategies,
        &outer_assumptions,
        Some(&inner_configs),
        None,
    );

    let multi_s2 = &multi.scenario_results[1].1.block_results["B_CORE4"];
    let fresh_s2 = &single.scenario_results[0].1.block_results["B_CORE4"];
    assert_eq!(multi_s2.len(), fresh_s2.len());
    // Inception policy_loans overwrote the pre-seeded 999.0 with the exact 5,000.0 loan balance.
    assert!((multi_s2[0].total_policy_loans - 5_000.0).abs() < 1e-9);
    for (a, b) in multi_s2.iter().zip(fresh_s2.iter()) {
        assert_eq!(
            a.total_policy_loans.to_bits(),
            b.total_policy_loans.to_bits()
        );
        assert_eq!(
            a.ending_asset_portfolio.policy_loans.to_bits(),
            b.ending_asset_portfolio.policy_loans.to_bits()
        );
        assert_eq!(
            a.total_reserves["vm20"].to_bits(),
            b.total_reserves["vm20"].to_bits(),
            "month {} graded reserve must match fresh orchestrator",
            a.month,
        );
    }

    // Audit maps after Scenario 2 on the shared orchestrator contain only Scenario 2's records.
    assert_eq!(
        shared_orch.audit_periods.lock().unwrap()["P0"].len(),
        fresh_orch.audit_periods.lock().unwrap()["P0"].len(),
    );
    assert_eq!(
        shared_orch.audit_reserve_breakdowns.lock().unwrap().len(),
        fresh_orch.audit_reserve_breakdowns.lock().unwrap().len(),
    );
    assert_eq!(
        shared_orch.audit_reserve_provenance.lock().unwrap().len(),
        fresh_orch.audit_reserve_provenance.lock().unwrap().len(),
    );
    assert_eq!(
        shared_orch
            .scenario_state()
            .grade_anchors
            .lock()
            .unwrap()
            .clone(),
        fresh_orch
            .scenario_state()
            .grade_anchors
            .lock()
            .unwrap()
            .clone(),
    );

    // DirectionChangeDetector emitted no spurious month-0/month-1 cross-scenario jump on Scenario 2:
    // total events in 2-scenario run == Scenario 1 events + fresh Scenario 2 events.
    let s1_only_events = Arc::new(Mutex::new(Vec::new()));
    let s1_orch = build_orch(Arc::clone(&s1_only_events));
    let _ = ScenarioRunner::run(
        &[outer_scen(0, 0.08)],
        &s_cfg,
        &initial_blocks,
        &s1_orch,
        &asset_models,
        &strategies,
        &outer_assumptions,
        Some(&inner_configs),
        None,
    );
    let mut expected_events = s1_only_events.lock().unwrap().clone();
    expected_events.extend(fresh_events.lock().unwrap().clone());
    assert_eq!(*shared_events.lock().unwrap(), expected_events);
}

/// CORE-5 (#296): `CashTargetMethod::PctOfAccountValue(0.05)` sizes target
/// cash against the in-force block account value (`$10,000,000`), reinvesting
/// `$500,000` of a `$1,000,000` starting cash balance and leaving `$500,000` cash.
#[test]
fn core5_pct_of_account_value_reinvestment_uses_inforce_block_av() {
    use crate::alm::bond_portfolio::BondPortfolioAssetModel;
    use crate::alm::credited_rate::DeclaredSchedule;
    use crate::alm::reinvestment::{CashTargetMethod, ReinvestmentStrategy};

    let min_age = 20u32;
    let max_age = 120u32;
    let max_policy_year = 100u32;
    let zero_rates = vec![0.0; ((max_age - min_age + 1) * max_policy_year) as usize];
    let zero_table = MortalityTable::new(zero_rates, min_age, max_age, max_policy_year, 0);
    let zero_mort = MortalityAssumptionSet::new(
        PrecomputedMortalityTable::from_base_and_adjustments(&zero_table, &[]),
    );

    let mut product = UniversalLifeProduct::new("UL_CORE5", 40, 15_000_000.0, 0.0);
    product.guaranteed_interest_rate = 0.0;
    let mut state = PolicyState::with_details(10_000_000.0, 15_000_000.0, 40);
    state.account_value = 10_000_000.0;

    let block = BlockState {
        block_id: "B_CORE5".to_string(),
        asset_portfolio: AssetPortfolio::new(1_000_000.0),
        policies: vec![PolicyStateEntry {
            policy_id: "P_AV".to_string(),
            state,
            product_key: "UL_CORE5".to_string(),
            product_id: "UL_CORE5".to_string(),
            overrides: PolicyOverrides {
                face_amount: 15_000_000.0,
                annual_premium: 0.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            issue_date: TEST_START_DATE(),
            vul_returns: None,
            contract: ContractState::None,
        }],
        credited_rates: std::collections::BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: std::collections::BTreeMap::new(),
        dividend_scales: Default::default(),
        month_results: Vec::new(),
    };

    let mut strategy = ReinvestmentStrategy::standard();
    strategy.cash_target = CashTargetMethod::PctOfAccountValue(0.05);
    strategy.minimum_cash = 0.0;

    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert(
        "B_CORE5".to_string(),
        Box::new(BondPortfolioAssetModel::new().with_strategy(strategy)),
    );
    let mut rate_strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    rate_strategies.insert(
        "B_CORE5".to_string(),
        Box::new(DeclaredSchedule {
            rates: vec![0.0; 4],
        }),
    );

    let mut products = HashMap::new();
    products.insert(
        "UL_CORE5".to_string(),
        Arc::new(BlockProduct::from(product)),
    );
    let orch = AlmOrchestrator::new(products);

    let econ = EconomicScenario {
        months: vec![
            MonthlyEconomicData {
                month: 0,
                risk_free_rate: 0.04,
                credit_spread: 0.0,
                yield_curve: Some(YieldCurve::new(vec![(12, 0.04), (60, 0.045), (120, 0.05)])),
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            },
            MonthlyEconomicData {
                month: 1,
                risk_free_rate: 0.04,
                credit_spread: 0.0,
                yield_curve: Some(YieldCurve::new(vec![(12, 0.04), (60, 0.045), (120, 0.05)])),
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            },
        ],
    };
    let cfg = AlmRunConfig {
        projection_months: 1,
        seed_credited_rate: 0.0,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let assumptions = HashMap::from([(
        "UL_CORE5".to_string(),
        FlexibleAssumptions::new(&zero_mort, 0.0),
    )]);

    let mut blocks = vec![block];
    let res = orch.run(
        &mut blocks,
        &cfg,
        &asset_models,
        &rate_strategies,
        &assumptions,
        None,
        None,
    );
    let m1 = &res.block_results["B_CORE5"][1];
    assert!(
        (m1.total_account_value - 10_000_000.0).abs() < 1e-6,
        "expected $10M policy AV, got {}",
        m1.total_account_value,
    );
    assert!(
        (m1.ending_asset_portfolio.cash - 500_000.0).abs() < 1e-6,
        "expected post-reinvestment cash == $500,000 (5% of $10M AV), got {}",
        m1.ending_asset_portfolio.cash,
    );
    let total_reinvested_par: f64 = m1
        .ending_asset_portfolio
        .bonds
        .iter()
        .map(|b| b.par_value)
        .sum();
    assert!(
        (total_reinvested_par - 500_000.0).abs() < 1e-6,
        "expected $500,000 reinvested into bonds, got {total_reinvested_par}",
    );
}

// ---- WS-7 (#300 Stage 1B): Annual Group-Level SERT Caching in AlmOrchestrator ----

fn ws7_alm_sert_registry() -> flexible_engine::scenario_registry::ScenarioRegistry {
    use actuarial_math::scenario::prescribed_vm20::SertSetSource;
    use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};

    let mk_scen = |idx: u32, rate: f64| GeneratedScenario {
        scenario_index: idx,
        months: (0..48u32)
            .map(|m| GeneratedMonth {
                month: m,
                risk_free_rate: rate,
                credit_spread: 0.005,
                yield_curve: vec![(12, rate), (84, rate), (240, rate)],
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.0; 3],
                derived: Vec::new(),
            })
            .collect(),
    };

    let mut reg = flexible_engine::scenario_registry::ScenarioRegistry::new();
    reg.register("scenario_12", mk_scen(0, 0.04)).unwrap();
    // Tight rates around Scenario 9 (`vm20_set_16_009`, index 8) -> `(b - a) / c < 0.06` Pass!
    let set16: Vec<GeneratedScenario> = (0..16)
        .map(|i| {
            let r = if i == 8 { 0.040 } else { 0.0395 };
            mk_scen(i, r)
        })
        .collect();
    reg.register_generated_set("vm20_set_16", set16).unwrap();
    reg.register_sert_source(
        "vm20_set_16",
        SertSetSource::Published {
            as_of_date: "2025-12-31".into(),
        },
    );
    reg
}

fn ws7_alm_sert_recipe(threshold: f64) -> ReserveRecipe {
    use flexible_engine::naer::{NaerConfig, ReinvestmentStrategy};
    use flexible_engine::reserve_recipe::{
        AggregationSpec, ExclusionTest, FloorKind, FloorsSpec, ProjectionAnchor,
        ProjectionPathSpec, ProjectionsSpec, StochasticExclusionSpec, ValuationPremiumSpec,
    };
    ReserveRecipe {
        projection_basis: flexible_engine::product_config::InnerLoopBasis::Guaranteed,
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: Some("vm20_set_16".into()),
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(NaerConfig {
                gross_yield: 0.04,
                default_charge: 0.001,
                expense_charge: 0.001,
                reinvestment_strategy: ReinvestmentStrategy::PortfolioRollover {
                    spread_over_treasury: 0.0,
                },
            }),
        },
        floors: FloorsSpec {
            stack: vec![FloorKind::Zero],
        },
        aggregation: AggregationSpec::Cte { level: 0.7 },
        stochastic_exclusion: StochasticExclusionSpec::Test {
            test: ExclusionTest::Ratio {
                threshold,
                baseline_set: "vm20_set_16".into(),
                deterministic_scenario: "scenario_12".into(),
                baseline_scenario: Some("vm20_set_16_009".into()),
                sert_assumption_set: None,
                on_missing_published_set: Default::default(),
            },
        },
        ..Default::default()
    }
}

#[test]
fn ws7_alm_group_sert_annual_caching_24m_quarterly_and_reset_run_state() {
    let mortality = test_mortality();
    let registry = ws7_alm_sert_registry();

    for parallel in [false, true] {
        let pk_other = "WS7_UL_OTHER";
        let pk_ulsg = "WS7_UL_ULSG";
        let mut products = HashMap::new();
        products.insert(
            pk_other.to_string(),
            Arc::new(BlockProduct::from(
                test_product(pk_other)
                    .with_vm20_reserving_category(flexible_engine::Vm20ReservingCategory::AllOther),
            )),
        );
        products.insert(
            pk_ulsg.to_string(),
            Arc::new(BlockProduct::from(
                test_product(pk_ulsg)
                    .with_vm20_reserving_category(flexible_engine::Vm20ReservingCategory::Ulsg),
            )),
        );

        let parallel_cfg = if parallel {
            AlmParallelConfig {
                policy_parallel_threshold: 1,
                block_parallel_threshold: 1,
            }
        } else {
            AlmParallelConfig::sequential()
        };
        let mut orch = AlmOrchestrator::with_parallel_config(products, parallel_cfg);

        // Build one block with 3 AllOther policies + 2 Ulsg policies so TWO reserving
        // categories fire inside the same block across 24 months (`EveryN(3)` => fires at
        // `m = 0, 3, 6, 9, 12, 15, 18, 21`).
        let mut b_other = test_block("block_0", pk_other, 3);
        let b_ulsg = test_block("block_0", pk_ulsg, 2);
        for (i, mut p) in b_ulsg.policies.into_iter().enumerate() {
            p.policy_id = format!("ULSG_{i}");
            b_other.policies.push(p);
        }
        for p in &mut b_other.policies {
            p.state = PolicyState::with_details(5_000.0, 200_000.0, 40);
            p.overrides.annual_premium = 0.0;
        }
        let audit_pol = b_other.policies[0].policy_id.clone();
        orch.set_audit_policies(HashSet::from([audit_pol.clone()]));

        let start_date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let config = AlmRunConfig {
            projection_months: 23, // 24 valuation points: m = 0..=23 (quarterly: 0,3,6,9,12,15,18,21)
            seed_credited_rate: 0.04,
            economic_scenario: EconomicScenario {
                months: (0..=24)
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
            },
            projection_start_date: start_date,
        };

        let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
        let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
        strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
        let assumptions_by_product = HashMap::from([
            (
                pk_other.to_string(),
                FlexibleAssumptions::new(&mortality, 0.04),
            ),
            (
                pk_ulsg.to_string(),
                FlexibleAssumptions::new(&mortality, 0.04),
            ),
        ]);

        let mk_inner = || InnerLoopConfig {
            valuations: vec![InnerLoopValuation {
                basis_name: "vm20".to_string(),
                assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(48),
                reserve_fn: Arc::new(|_| 0.0),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: Some(ws7_alm_sert_recipe(0.06)),
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: Some(&registry),
            }],
            frequency: InnerLoopFrequency::EveryN(3),
            stochastic: None,
        };
        let inner_loop_configs = HashMap::from([
            (pk_other.to_string(), mk_inner()),
            (pk_ulsg.to_string(), mk_inner()),
        ]);

        let mut blocks_run1 = vec![b_other.clone()];
        let collector = DiagnosticCollector::new();
        let res = orch.run_with_diagnostics(
            &mut blocks_run1,
            &config,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            Some(&inner_loop_configs),
            None,
            &collector,
        );
        assert!(!collector.has_errors(), "{:?}", collector.snapshot());
        assert_eq!(res.block_results["block_0"].len(), 24);

        // 2 reserving-category groups (`AllOther` and `Ulsg`), each evaluated ONLY at
        // `m = 0` and `m = 12` (reused from cache at `m = 3, 6, 9` and `m = 15, 18, 21`)
        // => 2 * 2 = 4 total group SERT evaluations across all 8 quarterly firings * 5 policies!
        assert_eq!(
            orch.group_sert_evaluation_count(),
            4,
            "Expected exactly 2 annual evaluations (m=0, m=12) * 2 categories (parallel={parallel})"
        );

        // Verify cached `test_valuation_date` at m = 0, 3, 6, 9 matches m = 0's date,
        // and at m = 12, 15, 18, 21 matches m = 12's refreshed annual evaluation date!
        {
            let bds = orch.audit_reserve_breakdowns.lock().unwrap();
            let date_m0 = bds[&(audit_pol.clone(), 0, "vm20".to_string())]
                .sert_metadata
                .as_ref()
                .unwrap()
                .test_valuation_date
                .clone();
            for m in [3u32, 6, 9] {
                let dm = bds[&(audit_pol.clone(), m, "vm20".to_string())]
                    .sert_metadata
                    .as_ref()
                    .unwrap()
                    .test_valuation_date
                    .clone();
                assert_eq!(
                    dm, date_m0,
                    "Month {m} must reuse m=0 cached group SERT decision"
                );
            }
            let date_m12 = bds[&(audit_pol.clone(), 12, "vm20".to_string())]
                .sert_metadata
                .as_ref()
                .unwrap()
                .test_valuation_date
                .clone();
            assert_ne!(
                date_m12, date_m0,
                "Month 12 must refresh the annual group SERT cache"
            );
            for m in [15u32, 18, 21] {
                let dm = bds[&(audit_pol.clone(), m, "vm20".to_string())]
                    .sert_metadata
                    .as_ref()
                    .unwrap()
                    .test_valuation_date
                    .clone();
                assert_eq!(
                    dm, date_m12,
                    "Month {m} must reuse m=12 cached group SERT decision"
                );
            }
        }

        // Explicit `reset_run_state` clears the cache and evaluation counter; a second
        // reuse run starts clean with 0 stale entries.
        orch.reset_run_state();
        assert_eq!(orch.group_sert_evaluation_count(), 0);
        assert!(
            orch.scenario_state()
                .group_sert_cache
                .lock()
                .unwrap()
                .is_empty()
        );

        let mut blocks_run2 = vec![b_other];
        let _ = orch.run_with_diagnostics(
            &mut blocks_run2,
            &config,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            Some(&inner_loop_configs),
            None,
            &collector,
        );
        assert_eq!(orch.group_sert_evaluation_count(), 4);
    }
}

#[test]
fn ws7_alm_group_sert_pass_skips_block_gpvad_override() {
    let mortality = test_mortality();
    let registry = ws7_alm_sert_registry();
    let pk = "WS7_GPVAD_SKIP";
    let mut products = HashMap::new();
    products.insert(
        pk.to_string(),
        Arc::new(BlockProduct::from(test_product(pk))),
    );

    let mut orch = AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
    orch.gpvad = Some(GpvadReserveConfig::default());

    let mut block = test_block("block_0", pk, 2);
    for p in &mut block.policies {
        p.state = PolicyState::with_details(5_000.0, 200_000.0, 40);
        p.overrides.annual_premium = 0.0;
    }
    let pol0 = block.policies[0].policy_id.clone();
    orch.set_audit_policies(HashSet::from([pol0.clone()]));

    let config = AlmRunConfig {
        projection_months: 1,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..=2)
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
        },
        projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let assumptions_by_product =
        HashMap::from([(pk.to_string(), FlexibleAssumptions::new(&mortality, 0.04))]);
    let inner_loop_configs = HashMap::from([(
        pk.to_string(),
        InnerLoopConfig {
            valuations: vec![InnerLoopValuation {
                basis_name: "vm20".to_string(),
                assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(48),
                reserve_fn: Arc::new(|_| 0.0),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: Some(ws7_alm_sert_recipe(0.06)),
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: Some(&registry),
            }],
            frequency: InnerLoopFrequency::Monthly,
            stochastic: None,
        },
    )]);

    let mut blocks = vec![block];
    let collector = DiagnosticCollector::new();
    let _ = orch.run_with_diagnostics(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        Some(&inner_loop_configs),
        None,
        &collector,
    );
    assert!(!collector.has_errors(), "{:?}", collector.snapshot());
    // Group SERT passed => block GPVAD must NOT have populated `stochastic_reserve_provenance`
    // or overridden the policy's `SkippedTestPassed` DR breakdown!
    assert!(
        orch.stochastic_reserve_provenance()
            .expect("provenance lock")
            .is_empty()
    );
    let bds = orch.audit_reserve_breakdowns.lock().unwrap();
    let bd = &bds[&(pol0, 0, "vm20".to_string())];
    assert!(matches!(
        bd.sr_status,
        Some(flexible_engine::breakdown::SrStatus::SkippedTestPassed { .. })
    ));
    assert!(bd.sert_metadata.is_some());
}

#[test]
fn gpu_recipe_gate_routes_nlg_with_guaranteed_policy_premium_to_full_engine() {
    use flexible_engine::nlg::BasicNlgState;
    use flexible_engine::product_config::ProductConfigFile;
    use flexible_engine::valuation_method::ValuationMethodLibrary;

    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let lib =
        ValuationMethodLibrary::from_directory(manifest_dir.join("../data/valuation-methods"))
            .expect("library loads");
    let kif_recipe = lib
        .get("vm20_stochastic_reserve")
        .expect("vm20_stochastic_reserve")
        .as_recipe();
    let mut gmp_recipe = kif_recipe.clone();
    gmp_recipe.guaranteed_policy_premium =
        Some(flexible_engine::reserve_recipe::GuaranteedPolicyPremium::Gmp);
    let mut planned_recipe = kif_recipe.clone();
    planned_recipe.guaranteed_policy_premium = None;

    let mort = test_mortality();
    let cfg_with = |recipe: flexible_engine::reserve_recipe::ReserveRecipe| InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "stat".to_string(),
            assumptions: FlexibleAssumptions::new(&mort, 0.04),
            reserve_fn: Arc::new(|_| 0.0),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe: Some(recipe),
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::Annual,
        stochastic: None,
    };

    let cfg_kif = cfg_with(kif_recipe);
    let cfg_gmp = cfg_with(gmp_recipe);
    let cfg_planned = cfg_with(planned_recipe);

    // Enhanced NLG products (`gul_lifetime`, `ulsg_reserve_demo`) must be gated when
    // paired with keep_in_force or gmp, but allowed when guaranteed_policy_premium is None.
    for file in ["gul_lifetime.toml", "ulsg_reserve_demo.toml"] {
        let mut pcfg =
            ProductConfigFile::from_file(super::test_fixtures::products_dir().join(file))
                .expect("product loads");
        pcfg.hydrate_with_library(&lib).expect("hydrate");
        let ul = pcfg
            .build(flexible_engine::product_config::PolicyInputs {
                issue_age: 45,
                face_amount: 250_000.0,
                target_premium: 3_600.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .expect("build");
        let state = PolicyState::from_ul_product(&ul, 10_000.0);
        assert!(
            super::inner_loop::gpu_recipe_unsupported_reason(&ul, &state, &cfg_kif).is_some(),
            "{file} with keep_in_force must route to FullEngine"
        );
        assert!(
            super::inner_loop::gpu_recipe_unsupported_reason(&ul, &state, &cfg_gmp).is_some(),
            "{file} with gmp must route to FullEngine"
        );
        assert!(
            super::inner_loop::gpu_recipe_unsupported_reason(&ul, &state, &cfg_planned).is_none(),
            "{file} without guaranteed_policy_premium should not be blocked by recipe gate"
        );
    }

    // Non-NLG product passes even with keep_in_force, unless policy carries BasicNlgState.
    let plain_ul = UniversalLifeProduct::new("PLAIN", 40, 100_000.0, 2_400.0);
    let plain_state = PolicyState::from_ul_product(&plain_ul, 10_000.0);
    assert!(
        super::inner_loop::gpu_recipe_unsupported_reason(&plain_ul, &plain_state, &cfg_kif)
            .is_none()
    );
    let mut basic_nlg_state = plain_state.clone();
    basic_nlg_state.basic_nlg = Some(BasicNlgState {
        period_months: 60,
        minimum_monthly_premium: 150.0,
        credited: 0.0,
        required: 0.0,
        loan_at_start: 0.0,
        in_period: true,
    });
    assert!(
        super::inner_loop::gpu_recipe_unsupported_reason(&plain_ul, &basic_nlg_state, &cfg_kif)
            .is_some()
    );
}

#[test]
fn gpu_recipe_gate_checks_non_first_valuations_and_shipped_demo_ordering() {
    use flexible_engine::nlg::BasicNlgState;
    use flexible_engine::product_config::ProductConfigFile;
    use flexible_engine::valuation_method::ValuationMethodLibrary;

    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let lib =
        ValuationMethodLibrary::from_directory(manifest_dir.join("../data/valuation-methods"))
            .expect("library loads");
    let be_recipe = lib
        .get("best_estimate_pv_continue_current")
        .expect("best_estimate_pv_continue_current")
        .as_recipe();
    let kif_recipe = lib
        .get("vm20_stochastic_reserve")
        .expect("vm20_stochastic_reserve")
        .as_recipe();
    let mut gmp_recipe = kif_recipe.clone();
    gmp_recipe.guaranteed_policy_premium =
        Some(flexible_engine::reserve_recipe::GuaranteedPolicyPremium::Gmp);
    assert!(be_recipe.guaranteed_policy_premium.is_none());

    let mort = test_mortality();
    let mk_val = |name: &str, recipe: Option<flexible_engine::reserve_recipe::ReserveRecipe>| {
        InnerLoopValuation {
            basis_name: name.to_string(),
            assumptions: FlexibleAssumptions::new(&mort, 0.04),
            reserve_fn: Arc::new(|_| 0.0),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }
    };

    // Multi-valuation configs with a planned-premium basis first and a
    // guaranteed_policy_premium basis second must still gate NLG policies.
    let cfg_be_then_kif = InnerLoopConfig {
        valuations: vec![
            mk_val("best_estimate", Some(be_recipe.clone())),
            mk_val("vm20_sr", Some(kif_recipe)),
        ],
        frequency: InnerLoopFrequency::Annual,
        stochastic: None,
    };
    let cfg_be_then_gmp = InnerLoopConfig {
        valuations: vec![
            mk_val("best_estimate", Some(be_recipe.clone())),
            mk_val("vm20_gmp", Some(gmp_recipe)),
        ],
        frequency: InnerLoopFrequency::Annual,
        stochastic: None,
    };
    let cfg_all_planned = InnerLoopConfig {
        valuations: vec![
            mk_val("best_estimate", Some(be_recipe.clone())),
            mk_val("statutory", Some(be_recipe)),
        ],
        frequency: InnerLoopFrequency::Annual,
        stochastic: None,
    };

    let mut gul_cfg = ProductConfigFile::from_file(
        super::test_fixtures::products_dir().join("gul_lifetime.toml"),
    )
    .expect("gul_lifetime loads");
    gul_cfg.hydrate_with_library(&lib).expect("hydrate");
    let gul = gul_cfg
        .build(flexible_engine::product_config::PolicyInputs {
            issue_age: 45,
            face_amount: 250_000.0,
            target_premium: 3_600.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::new(),
        })
        .expect("build");
    let gul_state = PolicyState::from_ul_product(&gul, 10_000.0);
    assert!(
        super::inner_loop::gpu_recipe_unsupported_reason(&gul, &gul_state, &cfg_be_then_kif)
            .is_some(),
        "non-first keep_in_force valuation must still gate enhanced NLG"
    );
    assert!(
        super::inner_loop::gpu_recipe_unsupported_reason(&gul, &gul_state, &cfg_be_then_gmp)
            .is_some(),
        "non-first gmp valuation must still gate enhanced NLG"
    );
    assert!(
        super::inner_loop::gpu_recipe_unsupported_reason(&gul, &gul_state, &cfg_all_planned)
            .is_none(),
        "multi-valuation config without guaranteed_policy_premium should pass gate"
    );

    // Shipped products (`ul_reserve_demo`, `ul_maturity_demo`) list `best_estimate`
    // first in `inner_loop_bases()` and VM-20 `keep_in_force` bases later.
    for file in ["ul_reserve_demo.toml", "ul_maturity_demo.toml"] {
        let mut pcfg =
            ProductConfigFile::from_file(super::test_fixtures::products_dir().join(file))
                .expect("product loads");
        pcfg.hydrate_with_library(&lib).expect("hydrate");
        let ul = pcfg
            .build(flexible_engine::product_config::PolicyInputs {
                issue_age: 45,
                face_amount: 250_000.0,
                target_premium: 3_600.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .expect("build");
        let valuations: Vec<InnerLoopValuation<'_>> = pcfg
            .inner_loop_bases()
            .map(|b| mk_val(&b.name, b.recipe.clone()))
            .collect();
        assert_eq!(
            valuations[0].basis_name, "best_estimate",
            "{file} is expected to declare best_estimate first"
        );
        assert!(
            valuations[0]
                .recipe
                .as_ref()
                .is_none_or(|r| r.guaranteed_policy_premium.is_none())
        );
        let cfg = InnerLoopConfig {
            valuations,
            frequency: InnerLoopFrequency::Annual,
            stochastic: None,
        };
        let mut state = PolicyState::from_ul_product(&ul, 10_000.0);
        state.basic_nlg = Some(BasicNlgState {
            period_months: 60,
            minimum_monthly_premium: 150.0,
            credited: 0.0,
            required: 0.0,
            loan_at_start: 0.0,
            in_period: true,
        });
        assert!(
            super::inner_loop::gpu_recipe_unsupported_reason(&ul, &state, &cfg).is_some(),
            "{file} carries basic NLG and later VM-20 keep_in_force bases; must route to FullEngine"
        );
    }
}

#[test]
fn at_issue_cache_guards_mutated_assumptions_and_keys_prescribed_assumptions() {
    use flexible_engine::DeathBenefitOption;
    use flexible_engine::valuation_method::ValuationMethodLibrary;

    let lib =
        ValuationMethodLibrary::from_directory(std::path::Path::new("../data/valuation-methods"))
            .expect("library loads");
    let crvm_recipe = lib
        .get("ul_crvm_model_reg")
        .expect("ul_crvm_model_reg")
        .as_recipe();
    let vm20_recipe = lib
        .get("vm20_deterministic_reserve")
        .expect("vm20_deterministic_reserve")
        .as_recipe();

    let mort = test_mortality();
    let product = UniversalLifeProduct::new("GUARD_TEST", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let crvm_val = InnerLoopValuation {
        basis_name: "statutory".to_string(),
        assumptions: FlexibleAssumptions::new(&mort, 0.04).with_max_months(360),
        reserve_fn: Arc::new(|_| 0.0),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(crvm_recipe),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let orch = AlmOrchestrator::new(HashMap::new());
    let engine = orch.inner_loop_engine();

    // Mutated assumptions on CRVM/GMP recipe must bypass cache completely (never hit or store).
    assert!(
        orch.at_issue_solve_injection(
            &engine, "PK", &product, &crvm_val, 100.0, 1, 100_000.0, None, true,
        )
        .is_none()
    );
    assert!(orch.caches.at_issue_solve_cache.read().unwrap().is_empty());

    // Pure VM-20 NPR recipe with different prescribed discount rates must get distinct cache entries,
    // and can still hit cache safely even when firing assumptions are mutated.
    let npr_val_a = InnerLoopValuation {
        basis_name: "vm20".to_string(),
        assumptions: FlexibleAssumptions::new(&mort, 0.04).with_max_months(360),
        reserve_fn: Arc::new(|_| 0.0),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(vm20_recipe.clone()),
        prescribed_assumptions: Some(FlexibleAssumptions::new(&mort, 0.035).with_max_months(360)),
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let npr_val_b = InnerLoopValuation {
        basis_name: "vm20".to_string(),
        assumptions: FlexibleAssumptions::new(&mort, 0.04).with_max_months(360),
        reserve_fn: Arc::new(|_| 0.0),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(vm20_recipe),
        prescribed_assumptions: Some(FlexibleAssumptions::new(&mort, 0.050).with_max_months(360)),
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let s_a = orch
        .at_issue_solve_injection(
            &engine, "PK", &product, &npr_val_a, 100.0, 1, 100_000.0, None, true,
        )
        .expect("pure NPR caches under mutated firing assumptions");
    let s_b = orch
        .at_issue_solve_injection(
            &engine, "PK", &product, &npr_val_b, 100.0, 1, 100_000.0, None, true,
        )
        .expect("different prescribed rate gets separate entry");
    assert!(!Arc::ptr_eq(&s_a, &s_b));
    assert_eq!(orch.caches.at_issue_solve_cache.read().unwrap().len(), 2);
}

#[test]
fn gpu_cell_table_cache_keys_on_basis_and_mortality_tables() {
    let mort_a = test_mortality();
    let mort_b_table =
        actuarial_math::mortality::MortalityTable::new(vec![0.005; 66 * 50], 20, 85, 50, 0);
    let mort_b = actuarial_math::mortality::MortalityAssumptionSet::new(
        actuarial_math::mortality::PrecomputedMortalityTable::from_base_and_adjustments(
            &mort_b_table,
            &[],
        ),
    );
    let product = UniversalLifeProduct::new("CELL_KEY", 40, 100_000.0, 2_400.0);
    let products = HashMap::from([(
        "PK".to_string(),
        Arc::new(super::BlockProduct::UniversalLife(product.clone())),
    )]);
    let orch = AlmOrchestrator::new(products);
    let state = PolicyState::from_ul_product(&product, 10_000.0);
    let rep = super::PolicyStateEntry {
        policy_id: "P1".to_string(),
        product_id: "CELL_KEY".to_string(),
        product_key: "PK".to_string(),
        issue_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        state,
        overrides: flexible_engine::PolicyOverrides {
            face_amount: 100_000.0,
            annual_premium: 2_400.0,
            premium_mode: None,
            minimum_monthly_premium: None,
        },
        vul_returns: None,
        contract: Default::default(),
    };
    fn cfg_with<'a>(
        basis: &str,
        mort: &'a actuarial_math::mortality::MortalityAssumptionSet,
    ) -> HashMap<String, InnerLoopConfig<'a>> {
        HashMap::from([(
            "PK".to_string(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: basis.to_string(),
                    assumptions: FlexibleAssumptions::new(mort, 0.04),
                    reserve_fn: Arc::new(|_| 0.0),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Annual,
                stochastic: None,
            },
        )])
    }

    let cfg_a = cfg_with("basis_a", &mort_a);
    let cfg_b = cfg_with("basis_b", &mort_b);

    let (cell_a1, _) = orch.get_or_build_gpu_cell(&rep, &cfg_a, "basis_a").unwrap();
    let (cell_a2, _) = orch.get_or_build_gpu_cell(&rep, &cfg_a, "basis_a").unwrap();
    let (cell_b, _) = orch.get_or_build_gpu_cell(&rep, &cfg_b, "basis_b").unwrap();

    assert!(Arc::ptr_eq(&cell_a1, &cell_a2));
    assert!(
        !Arc::ptr_eq(&cell_a1, &cell_b),
        "distinct basis/mortality under same product_key must not hit stale cell cache"
    );
}

#[test]
fn parallel_chunk_local_audit_periods_match_sequential_across_chunks() {
    let mortality = test_mortality();
    let pk = "UL_AUDIT_CHUNK_PARITY";
    let product = UniversalLifeProduct::new(pk, 40, 100_000.0, 2_400.0);
    let products = HashMap::from([(
        pk.to_string(),
        Arc::new(super::BlockProduct::UniversalLife(product)),
    )]);

    // Pick audit policies spread across 3 Rayon chunks (POLICY_CHUNK = 64).
    let mut block_seq = test_block("block_0", pk, 150);
    let audit_indices = [0usize, 63, 64, 127, 128, 149];
    let audit_ids: std::collections::HashSet<String> = audit_indices
        .iter()
        .map(|&i| block_seq.policies[i].policy_id.clone())
        .collect();
    let mut block_par = block_seq.clone();

    let mut seq_orch = AlmOrchestrator::with_parallel_config(
        products.clone(),
        AlmParallelConfig {
            block_parallel_threshold: usize::MAX,
            policy_parallel_threshold: usize::MAX,
        },
    );
    seq_orch.set_audit_policies(audit_ids.clone());
    let mut par_orch = AlmOrchestrator::with_parallel_config(
        products,
        AlmParallelConfig {
            block_parallel_threshold: usize::MAX,
            policy_parallel_threshold: 1,
        },
    );
    par_orch.set_audit_policies(audit_ids.clone());

    let econ = EconomicScenario {
        months: (0..=6)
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
        projection_months: 6,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let assumptions = HashMap::from([(pk.to_string(), FlexibleAssumptions::new(&mortality, 0.04))]);

    seq_orch.run(
        std::slice::from_mut(&mut block_seq),
        &config,
        &asset_models,
        &strategies,
        &assumptions,
        None,
        None,
    );
    par_orch.run(
        std::slice::from_mut(&mut block_par),
        &config,
        &asset_models,
        &strategies,
        &assumptions,
        None,
        None,
    );

    let seq_audit = seq_orch.audit_periods.lock().unwrap();
    let par_audit = par_orch.audit_periods.lock().unwrap();
    assert_eq!(seq_audit.len(), audit_ids.len());
    assert_eq!(par_audit.len(), audit_ids.len());
    for pid in &audit_ids {
        let seq_periods = &seq_audit[pid];
        let par_periods = &par_audit[pid];
        assert_eq!(seq_periods.len(), 6);
        assert_eq!(par_periods.len(), 6);
        for (m, (sp, pp)) in seq_periods.iter().zip(par_periods.iter()).enumerate() {
            assert_eq!(sp.month, (m + 1) as u32);
            assert_eq!(pp.month, sp.month);
            assert_eq!(pp.eom_account_value, sp.eom_account_value);
            assert_eq!(pp.eom_inforce, sp.eom_inforce);
            assert_eq!(pp.death_benefit, sp.death_benefit);
        }
    }
}

#[test]
fn run_with_diagnostics_consuming_matches_borrowing_run() {
    let mortality = test_mortality();
    let pk = "UL_CONSUMING_PARITY";
    let product = UniversalLifeProduct::new(pk, 40, 100_000.0, 2_400.0);
    let products = HashMap::from([(
        pk.to_string(),
        Arc::new(super::BlockProduct::UniversalLife(product)),
    )]);

    let mut blocks_borrow = vec![test_block("block_0", pk, 10)];
    let blocks_owned = blocks_borrow.clone();

    let econ = EconomicScenario {
        months: (0..=4)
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
        projection_months: 4,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
    asset_models.insert("block_0".to_string(), Box::new(SimpleAssetModel));
    let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    strategies.insert("block_0".to_string(), Box::new(PriorMonthEarned));
    let assumptions = HashMap::from([(pk.to_string(), FlexibleAssumptions::new(&mortality, 0.04))]);

    let orch = AlmOrchestrator::new(products);
    let c_borrow = DiagnosticCollector::new();
    let res_borrow = orch.run_with_diagnostics(
        &mut blocks_borrow,
        &config,
        &asset_models,
        &strategies,
        &assumptions,
        None,
        None,
        &c_borrow,
    );
    // Borrowing path must keep `block.month_results` intact.
    assert_eq!(blocks_borrow[0].month_results.len(), 5);

    let c_owned = DiagnosticCollector::new();
    let res_owned = orch.run_with_diagnostics_consuming(
        blocks_owned,
        &config,
        &asset_models,
        &strategies,
        &assumptions,
        None,
        None,
        &c_owned,
    );

    let mb = &res_borrow.block_results["block_0"];
    let mo = &res_owned.block_results["block_0"];
    assert_eq!(mb.len(), mo.len());
    for (b, o) in mb.iter().zip(mo.iter()) {
        assert_eq!(b.month, o.month);
        assert_eq!(b.total_account_value, o.total_account_value);
        assert_eq!(b.credited_rate, o.credited_rate);
        assert_eq!(b.earned_rate, o.earned_rate);
        assert_eq!(b.policy_count, o.policy_count);
    }
}

fn krd_opt_test_config(max_krd_age_months: Option<u32>) -> crate::alm::KrdImmunizationConfig {
    crate::alm::KrdImmunizationConfig {
        candidates: [12, 60, 120, 360]
            .into_iter()
            .map(|tenor_months| crate::alm::KrdCandidate {
                tenor_months,
                class: None,
                min_weight: None,
                max_weight: None,
            })
            .collect(),
        key_rate: Some(flexible_engine::duration_stats::KeyRateConfig::bump_and_revalue(10.0)),
        yield_weight: 0.0,
        regularization: 1e-10,
        tenor_weights: std::collections::BTreeMap::new(),
        max_rating_weights: std::collections::BTreeMap::new(),
        max_class_weights: std::collections::BTreeMap::new(),
        max_single_class_weight: None,
        min_liquid_weight: None,
        max_illiquid_weight: None,
        min_net_yield: None,
        max_krd_age_months,
        allow_partial_coverage: false,
    }
}

fn krd_opt_bond_model(krd_cfg: Option<crate::alm::KrdImmunizationConfig>) -> Box<dyn AssetModel> {
    let strat = ReinvestmentStrategy {
        cash_target: CashTargetMethod::Fixed(0.0),
        allocation: ReinvestmentStrategy::standard().allocation,
        purchase_rating: "1".to_string(),
        purchase_asset_class: "Corporate".to_string(),
        minimum_cash: 0.0,
    };
    let mut model = BondPortfolioAssetModel::new().with_strategy(strat);
    if let Some(krd) = krd_cfg {
        model = model.with_dynamic(DynamicStrategyConfig {
            rules: Vec::new(),
            duration_targeting: None,
            krd_immunization: Some(krd),
        });
    }
    Box::new(model)
}

#[test]
fn krd_reinvestment_ul_end_to_end_decoupled_and_bit_identity() {
    use crate::diagnostics::{DiagnosticCategory, Severity};
    // REQ-402 & NFR-001: standalone `self.key_rate` without `stochastic_duration`
    // drives KRD-immunizing reinvestment across UL blocks (both BumpAndRevalue and
    // AdSinglePass), while unconfigured runs stay 0-ULP bit-identical with empty
    // `krd_optimization`.
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let curve = YieldCurve::new(vec![
        (3, 0.035),
        (12, 0.036),
        (24, 0.038),
        (60, 0.041),
        (120, 0.045),
        (360, 0.049),
    ]);
    let econ = EconomicScenario {
        months: (0..=4)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.035,
                credit_spread: 0.01,
                yield_curve: Some(curve.clone()),
                factor_values: Some([0.02, 0.01, 0.005]),
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    };
    let run_cfg = AlmRunConfig {
        projection_months: 4,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let assumptions = HashMap::from([(
        SDUR_PK.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04),
    )]);
    let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
        HashMap::from([("block_0".to_string(), Box::new(PriorMonthEarned) as _)]);

    for method in [
        actuarial_math::interest::KeyRateMethod::BumpAndRevalue,
        actuarial_math::interest::KeyRateMethod::AdSinglePass,
    ] {
        let mut orch = sdur_orchestrator();
        // Deliberately NO `set_stochastic_duration` — tests REQ-402 decoupling!
        let kr_cfg = flexible_engine::duration_stats::KeyRateConfig {
            shift_bp: 10.0,
            method,
        };
        orch.set_key_rate(Some(kr_cfg));
        let mut blocks = vec![test_block("block_0", SDUR_PK, 2)];
        blocks[0].policies = sdur_policies(2);
        blocks[0].asset_portfolio = AssetPortfolio::new(500_000.0);
        let asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::from([(
            "block_0".to_string(),
            krd_opt_bond_model(Some(krd_opt_test_config(Some(12)))),
        )]);
        let res = orch.run(
            &mut blocks,
            &run_cfg,
            &asset_models,
            &strategies,
            &assumptions,
            Some(&configs),
            None,
        );
        // No stochastic convergence loop ran (decoupled from stochastic_duration).
        assert!(
            !res.diagnostics
                .iter()
                .any(|d| d.category == DiagnosticCategory::StochasticDurationResolved),
            "standalone key_rate must not trigger StochasticDurationResolved"
        );
        let blk_sum = res
            .krd_optimization
            .get("block_0")
            .expect("krd_optimization summary populated");
        assert!(blk_sum.optimized_months >= 1, "summary={blk_sum:?}");
        assert_eq!(blk_sum.fallback_months, 0, "summary={blk_sum:?}");
        assert!(blk_sum.max_krd_age_months_observed <= 4);
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.category == DiagnosticCategory::KrdReinvestmentOptimized)
        );
        assert!(res.diagnostics.iter().any(|d| {
            d.category == DiagnosticCategory::KrdReinvestmentSummary && d.severity == Severity::Info
        }));
    }

    // NFR-001: unconfigured run is deterministic / bit-identical and emits no KRD optimization state.
    let run_static = || {
        let orch = sdur_orchestrator();
        let mut blocks = vec![test_block("block_0", SDUR_PK, 2)];
        blocks[0].policies = sdur_policies(2);
        blocks[0].asset_portfolio = AssetPortfolio::new(500_000.0);
        let asset_models: HashMap<String, Box<dyn AssetModel>> =
            HashMap::from([("block_0".to_string(), krd_opt_bond_model(None))]);
        orch.run(
            &mut blocks,
            &run_cfg,
            &asset_models,
            &strategies,
            &assumptions,
            Some(&configs),
            None,
        )
    };
    let r1 = run_static();
    let r2 = run_static();
    assert!(r1.krd_optimization.is_empty());
    assert!(!r1.diagnostics.iter().any(|d| matches!(
        d.category,
        DiagnosticCategory::KrdReinvestmentOptimized
            | DiagnosticCategory::KrdReinvestmentFallback
            | DiagnosticCategory::KrdReinvestmentSummary
    )));
    for (m1, m2) in r1.block_results["block_0"]
        .iter()
        .zip(&r2.block_results["block_0"])
    {
        assert_eq!(
            m1.ending_asset_portfolio.market_value.to_bits(),
            m2.ending_asset_portfolio.market_value.to_bits()
        );
        assert_eq!(
            m1.cash_flows.net_cash_flow.to_bits(),
            m2.cash_flows.net_cash_flow.to_bits()
        );
    }
}

#[test]
fn krd_reinvestment_staleness_midrun_alternation_surfaces_transitions_and_warnings() {
    use crate::alm::scenario_runner::ScenarioSummary;
    use crate::diagnostics::{DiagnosticCategory, Severity};
    // REQ-502, REQ-601–603: 14-month annual firing with max_krd_age_months = Some(2).
    // Month 0 publishes KRD -> months 1..=2 optimize -> months 3..=12 fall back (stale_krd)
    // -> month 12 Phase 5 refreshes -> months 13..=14 optimize again.
    let mortality = test_mortality();
    let configs = sdur_configs(&mortality, true);
    let curve = YieldCurve::new(vec![
        (3, 0.035),
        (12, 0.036),
        (24, 0.038),
        (60, 0.041),
        (120, 0.045),
        (360, 0.049),
    ]);
    let econ = EconomicScenario {
        months: (0..=14)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.035,
                credit_spread: 0.01,
                yield_curve: Some(curve.clone()),
                factor_values: Some([0.02, 0.01, 0.005]),
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    };
    let run_cfg = AlmRunConfig {
        projection_months: 14,
        seed_credited_rate: 0.04,
        economic_scenario: econ,
        projection_start_date: TEST_START_DATE(),
    };
    let mut orch = sdur_orchestrator();
    orch.set_key_rate(Some(
        flexible_engine::duration_stats::KeyRateConfig::bump_and_revalue(10.0),
    ));
    let mut blocks = vec![test_block("block_0", SDUR_PK, 2)];
    blocks[0].policies = sdur_policies(2);
    // Seed a 60m bond whose monthly coupon ensures positive investable cash every month.
    let mut port = AssetPortfolio::new(200_000.0);
    port.bonds.push(BondHolding {
        holding_id: "seed-coupon".into(),
        par_value: 2_000_000.0,
        coupon_rate: 0.06,
        remaining_months: 60,
        purchase_yield: 0.06,
        rating: "1".into(),
        asset_class: "Corporate".into(),
        purchase_spread: 0.01,
        purchase_month: 0,
        default_charge: 0.0,
        expense_charge: 0.0,
        reset_interval_months: None,
        pik_fraction: 0.0,
        pik_rate_trigger: None,
    });
    blocks[0].asset_portfolio = port;
    let asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::from([(
        "block_0".to_string(),
        krd_opt_bond_model(Some(krd_opt_test_config(Some(2)))),
    )]);
    let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
        HashMap::from([("block_0".to_string(), Box::new(PriorMonthEarned) as _)]);
    let assumptions = HashMap::from([(
        SDUR_PK.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04),
    )]);

    let res = orch.run(
        &mut blocks,
        &run_cfg,
        &asset_models,
        &strategies,
        &assumptions,
        Some(&configs),
        None,
    );

    let blk_sum = res
        .krd_optimization
        .get("block_0")
        .expect("block_0 krd_optimization summary");
    assert!(blk_sum.optimized_months >= 2, "summary={blk_sum:?}");
    assert!(blk_sum.fallback_months >= 1, "summary={blk_sum:?}");
    assert!(
        blk_sum.transition_count >= 2,
        "expected opt -> fallback -> opt transitions: {blk_sum:?}"
    );
    assert!(
        blk_sum
            .fallback_reasons
            .get("stale_krd")
            .copied()
            .unwrap_or(0)
            >= 1,
        "expected stale_krd reason: {blk_sum:?}"
    );
    // DynamicAllocationApplied must log explicit mid-run flips (REQ-602).
    let transitions: Vec<&str> = res
        .diagnostics
        .iter()
        .filter(|d| d.category == DiagnosticCategory::DynamicAllocationApplied)
        .map(|d| d.message.as_str())
        .collect();
    assert!(
        transitions
            .iter()
            .any(|m| m.contains("krd_opt → krd_fallback(stale_krd)")),
        "missing opt -> fallback transition: {transitions:?}"
    );
    assert!(
        transitions
            .iter()
            .any(|m| m.contains("krd_fallback(stale_krd) → krd_opt")),
        "missing fallback -> opt recovery transition: {transitions:?}"
    );
    // KrdReinvestmentSummary escalates to Warning when fallbacks/alternation occur.
    assert!(res.diagnostics.iter().any(|d| {
        d.category == DiagnosticCategory::KrdReinvestmentSummary && d.severity == Severity::Warning
    }));
    // ScenarioSummary folds KrdReinvestmentFallback into degradation_counts and carries krd_optimization.
    let scen_sum = ScenarioSummary::from_alm_result(0, res);
    assert!(
        scen_sum
            .degradation_counts
            .get("KrdReinvestmentFallback")
            .copied()
            .unwrap_or(0)
            >= 1
    );
    assert!(scen_sum.krd_optimization.contains_key("block_0"));
}

#[test]
fn alm_ul_flat_and_banded_expense_commission_and_ledger_parity() {
    use crate::alm::transaction_generator::{AlmTransactionConfig, generate_alm_transactions};
    use crate::chart_of_accounts::ChartOfAccounts;
    use crate::{Account, AccountType};
    use actuarial_math::integration::transaction_generator::ExtensibleAccountMappings;
    use actuarial_math::product::{CashFlowCategory, Counterpart};
    use flexible_engine::assumptions::{AssumptionResolver, bridge::to_flexible_assumptions};
    use flexible_engine::product_config::{PolicyInputs, ProductConfigFile};
    use flexible_engine::valuation_method::ValuationMethodLibrary;
    use rust_decimal::Decimal;
    use uuid::Uuid;

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let reg = super::test_fixtures::rate_table_registry();
    let ar = super::test_fixtures::assumption_registry();
    let lib = ValuationMethodLibrary::from_directory(root.join("data/valuation-methods")).unwrap();
    let issue_date = NaiveDate::from_ymd_opt(2025, 3, 1).unwrap();
    let mut resolver = AssumptionResolver::new(None);
    let chars = HashMap::from([
        ("Gender".to_string(), "M".to_string()),
        ("Risk_Class".to_string(), "NS".to_string()),
    ]);
    let inputs = PolicyInputs {
        issue_age: 40,
        face_amount: 500_000.0,
        target_premium: 5_000.0,
        db_option: None,
        premium_mode: Some(12),
        characteristics: chars.clone(),
    };
    let now = chrono::Utc::now();
    let mut ids = HashMap::new();
    let accts: Vec<Account> = [
        ("A1010", "Cash", AccountType::Asset),
        ("R4010", "Premium", AccountType::Revenue),
        ("R4020", "Charges", AccountType::Revenue),
        ("X5010", "Death", AccountType::Expense),
        ("X5040", "Interest", AccountType::Expense),
        ("X5060", "Surrender", AccountType::Expense),
        ("X5185", "Acquisition", AccountType::Expense),
        ("X5186", "Maintenance", AccountType::Expense),
        ("L2060", "AV", AccountType::Liability),
        ("A1090", "Suspense", AccountType::Asset),
    ]
    .iter()
    .map(|(c, d, ty)| {
        let id = Uuid::new_v4();
        ids.insert(*c, id);
        Account {
            id,
            account_code: (*c).into(),
            description: (*d).into(),
            account_type: *ty,
            is_active: true,
            created_at: now,
            updated_at: now,
        }
    })
    .collect();
    let chart = ChartOfAccounts::from_accounts(accts);
    let custom = |k: &str| CashFlowCategory::Custom(k.into());
    let mappings = ExtensibleAccountMappings::new(ids["A1010"])
        .with_mapping(CashFlowCategory::PremiumReceived, ids["R4010"])
        .with_mapping(custom("first_year_premium"), ids["R4010"])
        .with_mapping(custom("renewal_premium"), ids["R4010"])
        .with_mapping(CashFlowCategory::DeathClaim, ids["X5010"])
        .with_mapping(CashFlowCategory::SurrenderBenefit, ids["X5060"])
        .with_mapping(custom("acquisition_expense"), ids["X5185"])
        .with_mapping(custom("maintenance_expense"), ids["X5186"])
        .with_mapping(custom("coi_charge"), ids["R4020"])
        .with_mapping(custom("expense_charges"), ids["R4020"])
        .with_mapping(custom("interest_credited"), ids["X5040"])
        .with_mapping(custom("av_released_at_death"), ids["R4020"])
        .with_mapping(custom("av_released_at_lapse"), ids["R4020"])
        .with_counterpart(Counterpart::PolicyLiability, ids["L2060"])
        .with_suspense(ids["A1090"]);

    for (label, file) in [("flat", "ul_standard.toml"), ("banded", "ul_banded.toml")] {
        let mut prod =
            ProductConfigFile::from_file(super::test_fixtures::products_dir().join(file)).unwrap();
        prod.hydrate_with_library(&lib).unwrap();
        let built = prod.build_with_registry(inputs.clone(), &reg).unwrap();
        let basis = prod
            .valuation_bases
            .iter()
            .find(|b| b.name == "best_estimate")
            .unwrap();
        let bundle = ar
            .resolve_bundle(basis.assumption_set_name(), issue_date)
            .unwrap();
        let assembled = resolver.resolve_from_bundle(bundle, &chars, &reg).unwrap();
        let coi = reg
            .resolve_with_characteristics(
                built
                    .resolved_table("coi", flexible_engine::ProjectionBasis::Current)
                    .unwrap(),
                &chars,
            )
            .unwrap();
        let mut fa = to_flexible_assumptions(&assembled, Some(coi))
            .with_projection_basis(flexible_engine::ProjectionBasis::Current)
            .with_max_months(24);
        fa.credited_rate_monthly = actuarial_math::policy_month::conventions::monthly_rate(0.045);
        let pk = built.product_id.clone();
        let orch = AlmOrchestrator::new(HashMap::from([(
            pk.clone(),
            Arc::new(BlockProduct::from(built.clone())),
        )]));
        let mut block = test_block("block_0", &pk, 1);
        block.policies[0].state =
            PolicyState::from_ul_product_with_face(&built, 0.0, inputs.face_amount);
        block.policies[0].overrides.face_amount = inputs.face_amount;
        block.policies[0].overrides.annual_premium = 6_000.0;
        block.policies[0].overrides.premium_mode = Some(12);
        let mut blocks = vec![block];
        let econ = EconomicScenario {
            months: (0..=12)
                .map(|m| MonthlyEconomicData {
                    month: m,
                    risk_free_rate: 0.045,
                    credit_spread: 0.0,
                    yield_curve: None,
                    factor_values: None,
                    derived: Vec::new(),
                    equity_return: None,
                })
                .collect(),
        };
        let cfg = AlmRunConfig {
            projection_months: 12,
            seed_credited_rate: 0.045,
            economic_scenario: econ,
            projection_start_date: issue_date,
        };
        let assets: HashMap<String, Box<dyn AssetModel>> = HashMap::from([(
            "block_0".into(),
            Box::new(SimpleAssetModel) as Box<dyn AssetModel>,
        )]);
        let strats: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::from([(
            "block_0".into(),
            Box::new(PriorMonthEarned) as Box<dyn CreditedRateStrategy>,
        )]);
        let res = orch.run(
            &mut blocks,
            &cfg,
            &assets,
            &strats,
            &HashMap::from([(pk, fa.clone())]),
            None,
            None,
        );
        let months = &res.block_results["block_0"];

        let mut cs = PolicyState::from_ul_product_with_face(&built, 0.0, inputs.face_amount);
        let ov = PolicyOverrides {
            face_amount: inputs.face_amount,
            annual_premium: 6_000.0,
            premium_mode: Some(12),
            minimum_monthly_premium: None,
        };
        let cm1 = FlexibleProductEngine::new()
            .run_cycle_with_overrides_with_categories(&mut cs, &built, &ov, &fa, 500.0, true)
            .unwrap();
        let (mut want_acq, mut want_maint) = (0.0, 0.0);
        for c in &assembled.expenses.as_ref().unwrap().categories {
            let amt = cm1.expenses_by_category[c.name.as_ref()];
            if c.deferrable {
                want_acq += amt;
            } else {
                want_maint += amt;
            }
        }
        let alm_m1 = &months[1].cash_flows;
        assert!(
            (alm_m1.acquisition_expense - want_acq).abs() < 1e-9,
            "{label}: acq"
        );
        assert!(
            (alm_m1.maintenance_expense - want_maint).abs() < 1e-9,
            "{label}: maint"
        );
        assert!(
            cm1.commissions_by_category
                .iter()
                .map(|(_, &v)| v)
                .sum::<f64>()
                > 0.0
        );
        assert!(
            (alm_m1.acquisition_expense + alm_m1.maintenance_expense - (want_acq + want_maint))
                .abs()
                < 1e-9
        );

        let tx_cfg = AlmTransactionConfig {
            account_mappings: mappings.clone(),
            projection_run_id: None,
            block_id: Uuid::new_v4(),
            projection_start_date: issue_date,
        };
        let txns = generate_alm_transactions(&months[1..=12], &tx_cfg, &chart).unwrap();
        assert!(!txns.is_empty());
        let (mut acq_dr, mut maint_dr, mut cash_net, mut legs) = (
            Decimal::ZERO,
            Decimal::ZERO,
            Decimal::ZERO,
            (0_usize, 0_usize),
        );
        for t in &txns {
            let (mut t_dr, mut t_cr) = (Decimal::ZERO, Decimal::ZERO);
            for e in &t.entries {
                assert_ne!(e.account_code, "A1090", "{label}: Suspense");
                t_dr += e.debit;
                t_cr += e.credit;
                if e.account_code == "A1010" {
                    cash_net += e.debit - e.credit;
                }
                if e.account_code == "X5185" || e.account_code == "X5186" {
                    assert!(e.debit > Decimal::ZERO && e.credit == Decimal::ZERO);
                    assert!(t.entries.iter().any(|c| c.account_code == "A1010"
                        && c.credit == e.debit
                        && c.debit == Decimal::ZERO));
                    if e.account_code == "X5185" {
                        acq_dr += e.debit;
                        legs.0 += 1;
                    } else {
                        maint_dr += e.debit;
                        legs.1 += 1;
                    }
                }
            }
            assert!(t_dr > Decimal::ZERO && t_dr == t_cr, "{label}: unbalanced");
        }
        assert!(legs.0 > 0 && legs.1 > 0, "{label}: missing legs");
        let want_cash: f64 = months[1..=12]
            .iter()
            .map(|m| m.cash_flows.net_cash_flow)
            .sum();
        assert!(
            (cash_net.to_string().parse::<f64>().unwrap() - want_cash).abs() < 0.05,
            "{label}: A1010"
        );
        let sum_acq: f64 = months[1..=12]
            .iter()
            .map(|m| m.cash_flows.acquisition_expense)
            .sum();
        let sum_maint: f64 = months[1..=12]
            .iter()
            .map(|m| m.cash_flows.maintenance_expense)
            .sum();
        assert!(
            (acq_dr.to_string().parse::<f64>().unwrap() - sum_acq).abs() < 0.05,
            "{label}: X5185"
        );
        assert!(
            (maint_dr.to_string().parse::<f64>().unwrap() - sum_maint).abs() < 0.05,
            "{label}: X5186"
        );
    }
}

#[test]
fn assurance_timing_nesting_retained_reset_and_validation_early_returns() {
    use actuarial_math::reinsurance::ReinsuranceConfig;

    let ul = UniversalLifeProduct::new("UL_T", 40, 100_000.0, 1_200.0);
    let reins: ReinsuranceConfig = toml::from_str(
        "[[treaties]]\ntreaty_type = \"coinsurance\"\ntreaty_id = \"CO_25\"\n\
         ceded_percentage = 0.25\ncommission_rate = 0.10\neffective_date = \"2025-01-01\"\n\
         [[assignments]]\ntreaty_id = \"CO_25\"\nproduct_codes = [\"UL_T\"]\n",
    )
    .unwrap();
    let prod = Arc::new(BlockProduct::UniversalLife(ul));
    let orch = AlmOrchestrator::new(HashMap::from([("ul_k".into(), Arc::clone(&prod))]))
        .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit)
        .with_reinsurance(reins)
        .unwrap();
    let mort = Box::leak(Box::new(test_mortality()));
    let assump = HashMap::from([("ul_k".into(), FlexibleAssumptions::new(mort, 0.04))]);
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let mk_block = || BlockState {
        block_id: "BLK_T".into(),
        policies: vec![PolicyStateEntry {
            policy_id: "P1".into(),
            product_id: "UL_T".into(),
            product_key: "ul_k".into(),
            issue_date: start,
            state: PolicyState::with_details(10_000.0, 100_000.0, 40),
            overrides: PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 1_200.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            vul_returns: None,
            contract: ContractState::None,
        }],
        asset_portfolio: AssetPortfolio::new(50_000.0),
        credited_rates: BTreeMap::new(),
        credited_rate_histories: BTreeMap::new(),
        credited_rate_history: Vec::new(),
        earned_rate_history: Vec::new(),
        month_results: Vec::new(),
        dividend_scales: BTreeMap::new(),
    };
    let econ = EconomicScenario {
        months: (0..=2)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: None,
                factor_values: None,
                derived: Vec::new(),
                equity_return: Some(0.0),
            })
            .collect(),
    };
    let cfg = AlmRunConfig {
        projection_months: 2,
        projection_start_date: start,
        economic_scenario: econ,
        seed_credited_rate: 0.04,
    };
    let assets: HashMap<String, Box<dyn AssetModel>> =
        HashMap::from([("BLK_T".into(), Box::new(SimpleAssetModel) as _)]);
    let strats: HashMap<String, Box<dyn CreditedRateStrategy>> =
        HashMap::from([("BLK_T".into(), Box::new(PriorMonthEarned) as _)]);

    let r1 = orch.run_preserving_caches(
        vec![mk_block()],
        &cfg,
        &assets,
        &strats,
        &assump,
        None,
        None,
    );
    let r2 = orch.run_preserving_caches(
        vec![mk_block()],
        &cfg,
        &assets,
        &strats,
        &assump,
        None,
        None,
    );
    for r in [&r1, &r2] {
        let a = &r.assurance_timing;
        assert!(a.serial_families_wall() <= r.reconciliation_elapsed);
        assert!(r.reconciliation_elapsed <= r.reconcile_elapsed);
        assert_eq!(a.capture_worker_elapsed, r.assurance_capture_elapsed);
        assert_eq!(
            a.population.retained[0].count,
            r.population_observations.len() as u64
        );
        assert_eq!(
            a.contract_value.retained[0].count,
            r.contract_value_observations.len() as u64
        );
        assert_eq!(
            a.reinsurance.retained[0].count,
            r.reinsurance_observations.len() as u64
        );
        assert_eq!(a.reserve_coverage.retained[0].count, 3);
        assert_eq!(a.asset.retained[0].count, 2);
        assert_eq!(a.asset.retained[1].count, 1);
    }
    // Fresh scenario reset: counts are identical, never doubled.
    assert_eq!(
        r1.assurance_timing.population.retained,
        r2.assurance_timing.population.retained
    );
    assert_eq!(
        r1.assurance_timing.asset.retained,
        r2.assurance_timing.asset.retained
    );

    // Early return 1: ALM validation failure.
    let bad_alm = orch.run_preserving_caches(
        vec![mk_block()],
        &cfg,
        &assets,
        &strats,
        &HashMap::new(),
        None,
        None,
    );
    assert_eq!(
        bad_alm.assurance_timing,
        AssuranceComponentTimings::default()
    );

    // Early return 2: reinsurance validation failure (mid-run coinsurance inception REQ-401).
    let bad_reins_orch = AlmOrchestrator::new(HashMap::from([(
        "ul_k".into(),
        Arc::new(BlockProduct::UniversalLife(UniversalLifeProduct::new(
            "UL_T", 40, 100_000.0, 1_200.0,
        ))),
    )]))
    .with_reinsurance(
        toml::from_str(
            "[[treaties]]\ntreaty_type = \"coinsurance\"\ntreaty_id = \"CO_LATE\"\n\
             ceded_percentage = 0.25\ncommission_rate = 0.10\neffective_date = \"2026-06-01\"\n\
             [[assignments]]\ntreaty_id = \"CO_LATE\"\nproduct_codes = [\"UL_T\"]\n",
        )
        .unwrap(),
    )
    .unwrap();
    let bad_r = bad_reins_orch.run_preserving_caches(
        vec![mk_block()],
        &cfg,
        &assets,
        &strats,
        &assump,
        None,
        None,
    );
    assert!(
        bad_r
            .diagnostics
            .iter()
            .any(|d| d.message.contains("mid-run coinsurance inception"))
    );
    assert_eq!(bad_r.assurance_timing, AssuranceComponentTimings::default());

    // #781: reconciliation_mode disclosure, audit retention, NLG dedup, and §7702 cure/recurrence.
    use crate::diagnostics::{DiagnosticCategory as DC, DiagnosticCollector};
    use actuarial_math::common::{FamilyReconciliationMode as FM, ReconciliationMode as RM};
    let mk_audit_blk = || {
        let mut b = mk_block();
        b.policies[0].state.nlg_ever_failed = true;
        let mut p2 = b.policies[0].clone();
        p2.policy_id = "P2".into();
        p2.state.nlg_ever_failed = false;
        b.policies.push(p2);
        b
    };
    let audit = HashSet::from(["P1".to_string()]);
    let run = |o: &AlmOrchestrator| {
        o.run_preserving_caches(
            vec![mk_audit_blk()],
            &cfg,
            &assets,
            &strats,
            &assump,
            None,
            None,
        )
    };
    let nlg_cnt = |r: &AlmRunResult| {
        r.diagnostics
            .iter()
            .filter(|d| d.category == DC::NlgFailure)
            .count()
    };
    let mut orch_in = AlmOrchestrator::with_parallel_config(
        HashMap::from([("ul_k".into(), Arc::clone(&prod))]),
        AlmParallelConfig::sequential(),
    );
    orch_in.audit_policy_ids = audit.clone();
    assert_eq!(orch_in.reconciliation_mode(), RM::InlineInvariants);
    let r_in = run(&orch_in);
    let pin = &r_in.assurance_timing.population;
    assert_eq!(pin.mode, Some(FM::inline()));
    assert!(pin.evaluated[0].count > pin.retained[0].count);
    let cv_in = &r_in.assurance_timing.contract_value;
    assert_eq!(cv_in.mode, Some(FM::inline()));
    assert!(cv_in.evaluated[0].count > cv_in.retained[0].count);
    assert!(
        r_in.contract_value_observations
            .iter()
            .all(|o| o.policy_id == "P1")
    );
    assert!(
        r_in.contract_value_observations
            .iter()
            .any(|o| o.policy_id == "P1")
    );
    assert!(
        r_in.population_observations
            .iter()
            .all(|o| o.policy_id == "P1")
    );
    assert!(
        r_in.population_observations
            .iter()
            .any(|o| o.policy_id == "P1")
    );
    let nlg: Vec<_> = r_in
        .diagnostics
        .iter()
        .filter(|d| d.category == DC::NlgFailure)
        .collect();
    assert_eq!(
        (
            nlg.len(),
            nlg[0].context.policy_id.as_deref(),
            nlg[0].context.month
        ),
        (1, Some("P1"), Some(1))
    );
    assert_eq!(
        r_in.monthly_diagnostic_counts
            .iter()
            .filter(|((_, _, c), _)| *c == DC::NlgFailure)
            .map(|(_, b)| b.count)
            .sum::<u64>(),
        2
    );
    assert_eq!(nlg_cnt(&run(&orch_in)), 1);
    let mut orch_full = AlmOrchestrator::new(HashMap::from([("ul_k".into(), prod)]))
        .with_reconciliation_mode(RM::FullAudit);
    orch_full.audit_policy_ids = audit;
    let r_full = run(&orch_full);
    let pf = &r_full.assurance_timing.population;
    assert_eq!(pf.mode, Some(FM::batch_only(RM::FullAudit)));
    assert!(!pf.mode.unwrap().inline_unavailable);
    assert_eq!(pf.evaluated, pf.retained);
    assert_eq!(
        r_full.monthly_diagnostic_counts,
        r_in.monthly_diagnostic_counts
    );
    assert_eq!(nlg_cnt(&r_full), 1);

    // §7702 cure + recurrence: month 1 fails, month 2 cures, month 3 recurs -> 1 diag, 2 monthly counts.
    let tc = DiagnosticCollector::new();
    orch_full.begin_scenario_run();
    orch_full.flush_policy_diagnostics("BLK_T", 1, &[], &["P1"], &tc);
    orch_full.flush_policy_diagnostics("BLK_T", 2, &[], &[], &tc);
    orch_full.flush_policy_diagnostics("BLK_T", 3, &[], &["P1"], &tc);
    let (td, tm) = (tc.snapshot(), tc.snapshot_monthly_counts());
    assert_eq!((td.len(), td[0].context.month), (1, Some(1)));
    assert_eq!(
        (
            tm[&("BLK_T".into(), 1, DC::Tax7702Violation)].count,
            tm[&("BLK_T".into(), 3, DC::Tax7702Violation)].count,
            tm.contains_key(&("BLK_T".into(), 2, DC::Tax7702Violation))
        ),
        (1, 1, false)
    );
    let (mut tr, _) = crate::diagnostics::rollup_scenario_diagnostics(&td, None);
    crate::diagnostics::apply_monthly_diagnostic_counts(&mut tr, &tm);
    assert_eq!(tr.categories["Tax7702Violation"].warning_count, 2);
}

#[test]
fn flush_policy_diagnostics_first_occurrence_per_block_and_category() {
    use crate::diagnostics::{DiagnosticCategory as DC, DiagnosticCollector};
    let prod = Arc::new(BlockProduct::UniversalLife(test_product("ul_k")));
    let orch = AlmOrchestrator::new(HashMap::from([("ul_k".into(), prod)]));
    let tc = DiagnosticCollector::new();
    orch.begin_scenario_run();
    for m in 1..=3 {
        orch.flush_policy_diagnostics("BLK_A", m, &["P1"], &[], &tc);
    }
    orch.flush_policy_diagnostics("BLK_B", 1, &["P1"], &[], &tc);
    orch.flush_policy_diagnostics("BLK_A", 2, &[], &["P1"], &tc);
    let (diags, monthly) = (tc.snapshot(), tc.snapshot_monthly_counts());
    assert_eq!(
        diags.len(),
        3,
        "one first-occurrence diag per (block, cat, pid)"
    );
    assert_eq!(monthly[&("BLK_A".into(), 1, DC::NlgFailure)].count, 1);
    assert_eq!(monthly[&("BLK_A".into(), 2, DC::NlgFailure)].count, 1);
    assert_eq!(monthly[&("BLK_A".into(), 3, DC::NlgFailure)].count, 1);
    assert_eq!(monthly[&("BLK_B".into(), 1, DC::NlgFailure)].count, 1);
    assert_eq!(monthly[&("BLK_A".into(), 2, DC::Tax7702Violation)].count, 1);

    // Scenario reset clears deduplication state.
    let tc2 = DiagnosticCollector::new();
    orch.begin_scenario_run();
    orch.flush_policy_diagnostics("BLK_A", 1, &["P1"], &[], &tc2);
    assert_eq!(tc2.snapshot().len(), 1);
}

#[test]
fn inline_reserve_coverage_matches_full_audit_and_resets() {
    use crate::diagnostics::{DiagnosticCategory as DC, DiagnosticCollector};
    use actuarial_math::common::{FamilyReconciliationMode as FM, ReconciliationMode as RM};
    use flexible_engine::InnerLoopValuation;
    let mort = test_mortality();
    let val_assump = FlexibleAssumptions::new(&mort, 0.04).with_max_months(24);
    let assump = HashMap::from([("ul_k".into(), val_assump.clone())]);
    let il_map = HashMap::from([(
        "ul_k".into(),
        InnerLoopConfig {
            frequency: InnerLoopFrequency::EveryN(2),
            valuations: vec![InnerLoopValuation {
                basis_name: "statutory".into(),
                assumptions: val_assump,
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }],
            stochastic: None,
        },
    )]);
    let prods = HashMap::from([(
        "ul_k".into(),
        Arc::new(BlockProduct::UniversalLife(test_product("ul_k"))),
    )]);
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let cfg = AlmRunConfig {
        projection_months: 3,
        projection_start_date: start,
        economic_scenario: test_econ_scenario(),
        seed_credited_rate: 0.04,
    };
    let audit = HashSet::from(["P1_0".into(), "P1_129".into(), "P2_1".into()]);
    let run = |o: &AlmOrchestrator| {
        let (mut b1, mut b2) = (test_block("B1", "ul_k", 130), test_block("B2", "ul_k", 2));
        for (p, b) in [("P1_", &mut b1), ("P2_", &mut b2)] {
            for (i, pol) in b.policies.iter_mut().enumerate() {
                pol.policy_id = format!("{p}{i}");
            }
        }
        let a: HashMap<String, Box<dyn AssetModel>> = ["B1", "B2"]
            .map(|k| (k.into(), Box::new(SimpleAssetModel) as _))
            .into();
        let s: HashMap<String, Box<dyn CreditedRateStrategy>> = ["B1", "B2"]
            .map(|k| (k.into(), Box::new(PriorMonthEarned) as _))
            .into();
        o.run_preserving_caches(vec![b1, b2], &cfg, &a, &s, &assump, Some(&il_map), None)
    };
    for par in [
        AlmParallelConfig::sequential(),
        AlmParallelConfig::default(),
    ] {
        let mut o_in = AlmOrchestrator::with_parallel_config(prods.clone(), par.clone());
        let mut o_fa = AlmOrchestrator::with_parallel_config(prods.clone(), par)
            .with_reconciliation_mode(RM::FullAudit);
        let r0 = run(&o_in);
        assert!(r0.audit_expected_reserve_units.is_empty());
        assert!(r0.audit_produced_reserve_observations.is_empty());
        assert_eq!(
            o_in.scenario_state()
                .inline_materialized_reserve_records
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        o_in.audit_policy_ids = audit.clone();
        o_fa.audit_policy_ids = audit.clone();
        let (r1, r2, rf) = (run(&o_in), run(&o_in), run(&o_fa));
        let st = o_in.scenario_state();
        assert!(st.reserve_coverage_captures.lock().unwrap().is_empty());
        assert_eq!(
            st.inline_materialized_reserve_records
                .load(std::sync::atomic::Ordering::Relaxed),
            (r1.audit_expected_reserve_units.len() + r1.audit_produced_reserve_observations.len())
                as u64
        );
        let vi = r1.reserve_coverage_verification.as_ref().unwrap();
        let vf = rf.reserve_coverage_verification.as_ref().unwrap();
        let (bi, bf) = (&vi.cohort_bias, &vf.cohort_bias);
        assert_eq!(vi, r2.reserve_coverage_verification.as_ref().unwrap());
        assert!(bi.percentiles_omitted && !bf.percentiles_omitted);
        assert_eq!(
            (vi.rsv01_passed, vi.rsv02_passed, vi.rsv03_passed),
            (vf.rsv01_passed, vf.rsv02_passed, vf.rsv03_passed)
        );
        assert_eq!(
            (vi.total_exception_count, vi.expected_units_checked),
            (vf.total_exception_count, vf.expected_units_checked)
        );
        assert_eq!(
            (vi.produced_observations_checked, vi.block_bridges_checked),
            (vf.produced_observations_checked, vf.block_bridges_checked)
        );
        assert_eq!(vi.basis_scopes, vf.basis_scopes);
        assert_eq!(vi.exception_counts_by_kind, vf.exception_counts_by_kind);
        assert_eq!(vi.exceptions, vf.exceptions);
        assert_eq!(vi.first_differing_event, vf.first_differing_event);
        assert_eq!(bi.materiality_breached, bf.materiality_breached);
        assert_eq!(bi.worst_record_id, bf.worst_record_id);
        assert_eq!(bi.max_abs_error.to_bits(), bf.max_abs_error.to_bits());
        assert_eq!(
            bi.signed_aggregate_diff.to_bits(),
            bf.signed_aggregate_diff.to_bits()
        );
        let ti = &r1.assurance_timing.reserve_coverage;
        assert_eq!(
            (ti.mode, ti.evaluated[0].count, ti.retained[0].count),
            (Some(FM::inline()), 8, 0)
        );
        assert_eq!(
            ti.retained[1].count as usize,
            r1.audit_expected_reserve_units.len()
        );
        assert_eq!(
            ti.retained[2].count as usize,
            r1.audit_produced_reserve_observations.len()
        );
        let e_sub: Vec<_> = o_fa
            .retained_expected_reserve_units()
            .into_iter()
            .filter(|u| audit.contains(&u.policy_id))
            .collect();
        let p_sub: Vec<_> = o_fa
            .retained_produced_reserve_observations()
            .into_iter()
            .filter(|o| audit.contains(&o.policy_id))
            .collect();
        assert_eq!(r1.audit_expected_reserve_units, e_sub);
        assert_eq!(r1.audit_produced_reserve_observations, p_sub);
        assert_eq!(
            r1.diagnostics
                .iter()
                .filter(|d| d.category == DC::ReserveCalculationFailed)
                .count(),
            rf.diagnostics
                .iter()
                .filter(|d| d.category == DC::ReserveCalculationFailed)
                .count(),
        );
        let mut acc = actuarial_math::common::ReserveCoverageInlineAccumulator::new();
        let bad_br = [actuarial_math::common::ReportedBlockReserveBridge {
            scenario_id: 0,
            block_id: "B1".into(),
            month: 0,
            basis: "statutory".into(),
            reported_block_total: 100.0,
            overlays: Vec::new(),
        }];
        let table = actuarial_math::common::ReserveCoverageBasisTable::new(vec!["statutory"]);
        acc.absorb_streamed_block_month(
            0,
            "B1",
            0,
            &table,
            std::iter::empty(),
            &[(0.0, 0)],
            &bad_br,
            &actuarial_math::common::NumericalPolicy::default_policy(),
        )
        .unwrap();
        let pt_bad = [actuarial_math::common::ReportedPortfolioReserveTotal {
            scenario_id: 0,
            month: 0,
            basis: "statutory".into(),
            reported_portfolio_total: 150.0,
        }];
        let bad_rep = acc
            .finish(
                &pt_bad,
                &actuarial_math::common::NumericalPolicy::default_policy(),
            )
            .unwrap();
        assert!(bad_rep.exception_counts_by_kind.contains_key(
            &actuarial_math::common::ReserveCoverageExceptionKind::PortfolioBridgeMismatch
        ));
        let mut bad = vi.clone();
        (bad.rsv02_passed, bad.total_exception_count) = (false, 1);
        let ec = DiagnosticCollector::new();
        super::reserve_coverage::escalate_reserve_coverage_failure(&bad, &ec);
        assert!(
            ec.snapshot()
                .iter()
                .any(|d| d.category == DC::ReserveCalculationFailed)
        );
    }
}

#[test]
fn carry_fast_path_enters_on_annual_3basis_ul_stochastic_and_matches_full_audit() {
    use actuarial_math::common::ReconciliationMode as RM;
    use actuarial_math::scenario::ScenarioConfig;
    use flexible_engine::{InnerLoopValuation, StochasticInnerConfig};

    let mort = test_mortality();
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let mut template = ScenarioConfig::goes_style_prescribed();
    template.projection_months = 2;
    let make_il = |max_months: u32, dup_bases: bool| {
        let names = if dup_bases {
            ["statutory", "statutory", "guaranteed_gpv"]
        } else {
            ["statutory", "best_estimate", "guaranteed_gpv"]
        };
        let valuations = names
            .iter()
            .map(|&name| InnerLoopValuation {
                basis_name: name.into(),
                assumptions: FlexibleAssumptions::new(&mort, 0.04).with_max_months(max_months),
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            })
            .collect();
        HashMap::from([(
            "ul_k".into(),
            InnerLoopConfig {
                frequency: InnerLoopFrequency::Annual,
                valuations,
                stochastic: Some(StochasticInnerConfig {
                    num_scenarios: 4,
                    seed: 42,
                    cte_level: 0.70,
                    scenario_template: template.clone(),
                }),
            },
        )])
    };
    let make_econ = |months: u32| EconomicScenario {
        months: (0..=months)
            .map(|month| MonthlyEconomicData {
                month,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: None,
                factor_values: Some([0.02, 0.01, 0.005]),
                derived: Vec::new(),
                equity_return: Some(0.0),
            })
            .collect(),
    };
    let prods = HashMap::from([(
        "ul_k".into(),
        Arc::new(BlockProduct::UniversalLife(test_product("ul_k"))),
    )]);
    let assump = HashMap::from([("ul_k".into(), FlexibleAssumptions::new(&mort, 0.04))]);
    let assets: HashMap<String, Box<dyn AssetModel>> =
        HashMap::from([("B1".into(), Box::new(SimpleAssetModel) as _)]);
    let strats: HashMap<String, Box<dyn CreditedRateStrategy>> =
        HashMap::from([("B1".into(), Box::new(PriorMonthEarned) as _)]);

    let run = |mode: RM,
               par: AlmParallelConfig,
               months: u32,
               max_m: u32,
               dup: bool,
               derived: bool,
               reins: bool| {
        let mut orch = AlmOrchestrator::with_parallel_config(prods.clone(), par)
            .with_reconciliation_mode(mode);
        if derived {
            orch.set_derived_reserves(vec![derived_reserve::DerivedReserve {
                name: "tax".into(),
                formula: derived_reserve::DerivedFormula::Single(
                    derived_reserve::DerivedComponent::FactorOfReserve {
                        source_reserve: "statutory".into(),
                        factor: 0.9281,
                    },
                ),
            }]);
        }
        if reins {
            let rcfg: actuarial_math::reinsurance::ReinsuranceConfig = toml::from_str(
                "[[treaties]]\ntreaty_type=\"coinsurance\"\ntreaty_id=\"CO\"\nceded_percentage=0.25\ncommission_rate=0.10\neffective_date=\"2025-01-01\"\n[[assignments]]\ntreaty_id=\"CO\"\nproduct_codes=[\"ul_k\"]\n",
            )
            .unwrap();
            orch = orch.with_reinsurance(rcfg).unwrap();
        }
        let mut block = test_block("B1", "ul_k", 16);
        block.policies[15].state.inforce = 0.0;
        let cfg = AlmRunConfig {
            projection_months: months,
            projection_start_date: start,
            economic_scenario: make_econ(months),
            seed_credited_rate: 0.04,
        };
        let il = make_il(max_m, dup);
        let res = orch.run(
            std::slice::from_mut(&mut block),
            &cfg,
            &assets,
            &strats,
            &assump,
            Some(&il),
            None,
        );
        let st = orch.scenario_state();
        (
            res,
            st.carry_fast_path_policies
                .load(std::sync::atomic::Ordering::Relaxed),
            st.carry_fallback_path_policies
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    };

    // 1. Annual 3-basis UL stochastic enters fast path (incl. held-flat carry at months > max_m).
    for (par, max_m) in [
        (AlmParallelConfig::sequential(), 24),
        (
            AlmParallelConfig {
                block_parallel_threshold: 1,
                policy_parallel_threshold: 4,
            },
            1,
        ),
    ] {
        let (r_in, fast, fb) = run(
            RM::InlineInvariants,
            par.clone(),
            3,
            max_m,
            false,
            false,
            false,
        );
        let (r_fa, fast_fa, fb_fa) = run(RM::FullAudit, par, 3, max_m, false, false, false);
        assert!(
            fast > 0 && fb == 0,
            "expected fast>0 fb==0, got {fast}/{fb}"
        );
        assert!(
            fast_fa == 0 && fb_fa > 0,
            "FullAudit must use fallback, got {fast_fa}/{fb_fa}"
        );
        let s = r_in.reserve_timing_split;
        assert_eq!(s.firing + s.carry + s.no_work, r_in.reserve_elapsed);
        assert_eq!(s.carry_fast_path_policies, fast);
        assert_eq!(s.carry_fallback_path_policies, fb);
        assert_eq!(r_fa.reserve_timing_split.carry_fast_path_policies, fast_fa);
        assert_eq!(
            r_fa.reserve_timing_split.carry_fallback_path_policies,
            fb_fa
        );
        assert!(!s.firing.is_zero() && !s.carry.is_zero());
        for (mi, mf) in r_in.block_results["B1"]
            .iter()
            .zip(r_fa.block_results["B1"].iter())
        {
            assert_eq!(mi.total_reserves.len(), mf.total_reserves.len());
            for (k, &v) in &mi.total_reserves {
                assert_eq!(
                    v.to_bits(),
                    mf.total_reserves[k].to_bits(),
                    "m{} {k}",
                    mi.month
                );
            }
            assert_eq!(mi.reserve_movements, mf.reserve_movements);
        }
        let vi = r_in.reserve_coverage_verification.as_ref().unwrap();
        let vf = r_fa.reserve_coverage_verification.as_ref().unwrap();
        assert!(vi.all_passed() && vf.all_passed());
        assert_eq!(vi.basis_scopes, vf.basis_scopes);
    }

    // 2. Fallback paths: duplicate basis names, derived_reserves, active reinsurance.
    for (dup, drv, reins) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let (r_in, fast, fb) = run(
            RM::InlineInvariants,
            AlmParallelConfig::sequential(),
            2,
            24,
            dup,
            drv,
            reins,
        );
        let (r_fa, _, _) = run(
            RM::FullAudit,
            AlmParallelConfig::sequential(),
            2,
            24,
            dup,
            drv,
            reins,
        );
        assert!(
            fast == 0 && fb > 0,
            "fallback ({dup},{drv},{reins}) expected 0/>0 got {fast}/{fb}"
        );
        for (mi, mf) in r_in.block_results["B1"]
            .iter()
            .zip(r_fa.block_results["B1"].iter())
        {
            for (k, &v) in &mi.total_reserves {
                assert_eq!(v.to_bits(), mf.total_reserves[k].to_bits());
            }
            assert_eq!(mi.reserve_movements, mf.reserve_movements);
        }
    }
}

#[test]
fn carry_fast_path_mixed_window_then_anniversary_matches_full_audit_0ulp() {
    use actuarial_math::common::ReconciliationMode as RM;
    use flexible_engine::InnerLoopValuation;

    let mort = test_mortality();
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let prods = HashMap::from([(
        "ul_k".into(),
        Arc::new(BlockProduct::UniversalLife(test_product("ul_k"))),
    )]);
    let assump = HashMap::from([("ul_k".into(), FlexibleAssumptions::new(&mort, 0.04))]);
    let assets: HashMap<String, Box<dyn AssetModel>> =
        HashMap::from([("B1".into(), Box::new(SimpleAssetModel) as _)]);
    let strats: HashMap<String, Box<dyn CreditedRateStrategy>> =
        HashMap::from([("B1".into(), Box::new(PriorMonthEarned) as _)]);
    let il = HashMap::from([(
        "ul_k".into(),
        InnerLoopConfig {
            frequency: InnerLoopFrequency::WindowThenAnniversary { monthly_until: 1 },
            valuations: vec![InnerLoopValuation {
                basis_name: "statutory".into(),
                assumptions: FlexibleAssumptions::new(&mort, 0.04).with_max_months(24),
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }],
            stochastic: None,
        },
    )]);
    let cfg = AlmRunConfig {
        projection_months: 4,
        projection_start_date: start,
        economic_scenario: test_econ_scenario(),
        seed_credited_rate: 0.04,
    };
    let make_block = || {
        let mut b = test_block("B1", "ul_k", 32);
        // Stagger policy_month so within one 64-policy chunk at months 2..4,
        // firing (anniversary) and carrying policies interleave on "statutory".
        for (i, p) in b.policies.iter_mut().enumerate() {
            p.state.policy_month = 1 + (i as u32) % 12;
        }
        b
    };

    for par in [
        AlmParallelConfig::sequential(),
        AlmParallelConfig {
            block_parallel_threshold: 1,
            policy_parallel_threshold: 4,
        },
    ] {
        let orch_in = AlmOrchestrator::with_parallel_config(prods.clone(), par.clone())
            .with_reconciliation_mode(RM::InlineInvariants);
        let orch_fa = AlmOrchestrator::with_parallel_config(prods.clone(), par)
            .with_reconciliation_mode(RM::FullAudit);
        let r_in = orch_in.run(
            &mut [make_block()],
            &cfg,
            &assets,
            &strats,
            &assump,
            Some(&il),
            None,
        );
        let r_fa = orch_fa.run(
            &mut [make_block()],
            &cfg,
            &assets,
            &strats,
            &assump,
            Some(&il),
            None,
        );
        let st = orch_in.scenario_state();
        let fast = st
            .carry_fast_path_policies
            .load(std::sync::atomic::Ordering::Relaxed);
        let fb = st
            .carry_fallback_path_policies
            .load(std::sync::atomic::Ordering::Relaxed);
        assert!(fast > 0 && fb == 0, "expected fast>0 fb==0 got {fast}/{fb}");
        for (mi, mf) in r_in.block_results["B1"]
            .iter()
            .zip(r_fa.block_results["B1"].iter())
        {
            assert_eq!(mi.total_reserves.len(), mf.total_reserves.len());
            for (k, &v) in &mi.total_reserves {
                assert_eq!(
                    v.to_bits(),
                    mf.total_reserves[k].to_bits(),
                    "m{} {k}",
                    mi.month
                );
            }
            for (k, a) in &mi.reserve_movements {
                let b = &mf.reserve_movements[k];
                assert_eq!(
                    a.release.to_bits(),
                    b.release.to_bits(),
                    "m{} {k} rel",
                    mi.month
                );
                assert_eq!(
                    a.accrual.to_bits(),
                    b.accrual.to_bits(),
                    "m{} {k} acc",
                    mi.month
                );
                assert_eq!(
                    a.true_up.to_bits(),
                    b.true_up.to_bits(),
                    "m{} {k} tu",
                    mi.month
                );
                assert_eq!(
                    (a.fired, a.carried, a.carried_flat, a.model_tier),
                    (b.fired, b.carried, b.carried_flat, b.model_tier),
                );
            }
        }
        let vi = r_in.reserve_coverage_verification.as_ref().unwrap();
        let vf = r_fa.reserve_coverage_verification.as_ref().unwrap();
        assert!(vi.all_passed() && vf.all_passed());
        assert_eq!(vi.basis_scopes, vf.basis_scopes);
    }
}
