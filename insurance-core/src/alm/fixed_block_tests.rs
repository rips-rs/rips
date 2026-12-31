//! A block of fixed products through the orchestrator — issue #133,
//! spec `fixed-products-in-blocks` REQ-301..304 (T-202, T-203).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use actuarial_math::fixed::FixedProductTemplate;
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use chrono::NaiveDate;
use flexible_engine::{FlexibleAssumptions, PolicyOverrides, PolicyState};

use crate::alm::FixedReserveSchedule;
use crate::alm::{
    AlmOrchestrator, AlmParallelConfig, AlmRunConfig, AssetModel, AssetPortfolio, BlockProduct,
    BlockState, CreditedRateStrategy, EconomicScenario, FixedBlockProduct, MonthlyEconomicData,
    PolicyStateEntry, PriorMonthEarned, SimpleAssetModel,
};
use crate::diagnostics::{DiagnosticCategory, DiagnosticCollector};

fn mortality() -> MortalityAssumptionSet {
    let mut rates = Vec::new();
    for issue_age in 20..=85 {
        for policy_year in 1..=50 {
            let attained_age = issue_age + policy_year;
            rates.push((0.001 * (1.05_f64).powi(attained_age - 30)).min(1.0));
        }
    }
    let table = MortalityTable::new(rates, 20, 85, 50, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

/// Two annual-mode term policies, a strategy the block never needs, and
/// 24 months: no credited rate, no account value, premiums at policy
/// months 1 and 13, claims every month, and no diagnostic saying a
/// strategy was missing or a step failed.
/// REQ-404 of `spec/policy-month-driver`: a fixed policy in the audit
/// set gets one audit period per ALM month, labelled with the ALM month
/// rather than its own policy month, and carrying the step's flows.
#[test]
fn an_audited_fixed_policy_gets_its_periods_at_the_alm_month() {
    let mortality = mortality();
    let pk = "WL_M_NS_age45";
    let product = Arc::new(BlockProduct::Fixed(FixedBlockProduct {
        product_code: "WL".into(),
        issue_age: 45,
        template: FixedProductTemplate::WholeLife {
            premium_years: 20,
            cash_value_factors: None,
            loan: None,
        },
        characteristics: HashMap::new(),
        loan_utilization: 0.0,
    }));
    let mut orchestrator = AlmOrchestrator::with_parallel_config(
        HashMap::from([(pk.to_string(), product)]),
        AlmParallelConfig::sequential(),
    );
    orchestrator.set_audit_policies(std::collections::HashSet::from(["W_AUDIT".to_string()]));

    // In force three years: policy month 37 at the first ALM month.
    let start = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
    let entry = |id: &str| {
        let mut state = PolicyState::with_details(0.0, 100_000.0, 45);
        state.policy_month = 37;
        state.attained_age_months = 48 * 12;
        PolicyStateEntry {
            policy_id: id.to_string(),
            state,
            product_key: pk.to_string(),
            product_id: "WL".to_string(),
            overrides: PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 1_800.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            issue_date: NaiveDate::from_ymd_opt(2022, 1, 1).unwrap(),
            vul_returns: None,
            contract: crate::alm::ContractState::None,
        }
    };
    let mut blocks = vec![BlockState {
        block_id: "WL".to_string(),
        asset_portfolio: AssetPortfolio::new(0.0),
        policies: vec![entry("W_AUDIT"), entry("W_OTHER")],
        credited_rates: BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: BTreeMap::new(),
        dividend_scales: Default::default(),
        month_results: Vec::new(),
    }];

    let months = 6u32;
    let config = AlmRunConfig {
        projection_months: months,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..=months)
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
        projection_start_date: start,
    };
    let asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::from([(
        "WL".to_string(),
        Box::new(SimpleAssetModel) as Box<dyn AssetModel>,
    )]);
    let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::from([(
        "WL".to_string(),
        Box::new(PriorMonthEarned) as Box<dyn CreditedRateStrategy>,
    )]);
    let assumptions_by_product =
        HashMap::from([(pk.to_string(), FlexibleAssumptions::new(&mortality, 0.04))]);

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

    let audit = orchestrator.audit_periods.lock().unwrap();
    assert!(!audit.contains_key("W_OTHER"), "only the audit set");
    let periods = &audit["W_AUDIT"];
    let labels: Vec<u32> = periods.iter().map(|p| p.month).collect();
    assert_eq!(labels, (1..=months).collect::<Vec<_>>(), "ALM months");

    // Two identical policies, one audited: each audit period is half of
    // the block's month.
    let results = &result.block_results["WL"];
    for p in periods.iter() {
        let r = results.iter().find(|r| r.month == p.month).unwrap();
        assert!(p.premium > 0.0 && p.death_claims > 0.0, "month {}", p.month);
        assert!((2.0 * p.premium - r.cash_flows.premiums_received).abs() < 1e-9);
        assert!((2.0 * p.death_claims - r.cash_flows.death_claims_paid).abs() < 1e-9);
        assert_eq!(p.death_benefit, 100_000.0);
    }
    // The march carried on from the policy's own clock.
    let w = &blocks[0].policies[0];
    assert_eq!(w.state.policy_month, 37 + months);
    assert_eq!(w.state.attained_age_months, 48 * 12 + months);
}

#[test]
fn a_term_block_marches_with_no_credited_rate_and_no_account_value() {
    let mortality = mortality();
    let pk = "TERM_20_M_NS_age40";
    let product = Arc::new(BlockProduct::Fixed(FixedBlockProduct {
        product_code: "TERM_20".into(),
        issue_age: 40,
        template: FixedProductTemplate::Term {
            term_years: 20,
            premium_term: None,
            is_decreasing: false,
        },
        characteristics: HashMap::new(),
        loan_utilization: 0.0,
    }));
    let mut orchestrator = AlmOrchestrator::with_parallel_config(
        HashMap::from([(pk.to_string(), product)]),
        AlmParallelConfig::sequential(),
    );
    // A reserve schedule on the statutory basis (PR-3): the one the
    // affinity cell would get from `net_level_premium_reserves`, stated
    // directly so the test pins the block arithmetic, not the actuarial.
    orchestrator.fixed_reserves.insert(
        pk.to_string(),
        Arc::new(FixedReserveSchedule {
            basis: "statutory".to_string(),
            reserves: actuarial_math::fixed::NetLevelReserves {
                net_premium: 0.002,
                terminal: vec![0.0, 0.0012, 0.0025, 0.0039],
            },
        }),
    );

    let start = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
    let policies: Vec<PolicyStateEntry> = [(500_000.0, 650.0), (250_000.0, 400.0)]
        .iter()
        .enumerate()
        .map(|(i, (face, premium))| PolicyStateEntry {
            policy_id: format!("T{i}"),
            state: PolicyState::with_details(0.0, *face, 40),
            product_key: pk.to_string(),
            product_id: "TERM_20".to_string(),
            overrides: PolicyOverrides {
                face_amount: *face,
                annual_premium: *premium,
                premium_mode: Some(1),
                minimum_monthly_premium: None,
            },
            issue_date: start,
            vul_returns: None,
            contract: crate::alm::ContractState::None,
        })
        .collect();
    let mut blocks = vec![BlockState {
        block_id: "TERM_20".to_string(),
        asset_portfolio: AssetPortfolio::new(0.0),
        policies,
        credited_rates: BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: BTreeMap::new(),
        dividend_scales: Default::default(),
        month_results: Vec::new(),
    }];

    let months = 24u32;
    let config = AlmRunConfig {
        projection_months: months,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..=months)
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
        projection_start_date: start,
    };
    let asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::from([(
        "TERM_20".to_string(),
        Box::new(SimpleAssetModel) as Box<dyn AssetModel>,
    )]);
    let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::from([(
        "TERM_20".to_string(),
        Box::new(PriorMonthEarned) as Box<dyn CreditedRateStrategy>,
    )]);
    let assumptions_by_product =
        HashMap::from([(pk.to_string(), FlexibleAssumptions::new(&mortality, 0.04))]);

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

    let results = &result.block_results["TERM_20"];
    assert_eq!(
        results.len(),
        months as usize + 1,
        "inception plus 24 marched months"
    );
    for r in results {
        assert_eq!(
            r.credited_rate, 0.0,
            "month {}: a fixed block credits nothing",
            r.month
        );
        assert_eq!(r.total_account_value, 0.0, "month {}", r.month);
        assert_eq!(r.total_policy_loans, 0.0, "month {}", r.month);
        assert_eq!(r.policy_count, 2, "month {}", r.month);
    }
    let at = |m: u32| results.iter().find(|r| r.month == m).unwrap();
    // DEC-2: annual mode pays at policy months 1 and 13, by the in-force.
    assert!((at(1).cash_flows.premiums_received - 1_050.0).abs() < 1e-9);
    assert_eq!(at(2).cash_flows.premiums_received, 0.0);
    assert_eq!(at(12).cash_flows.premiums_received, 0.0);
    let renewal = at(13).cash_flows.premiums_received;
    assert!(
        renewal > 0.0 && renewal < 1_050.0,
        "renewal by survivors: {renewal}"
    );
    for m in 1..=months {
        assert!(
            at(m).cash_flows.death_claims_paid > 0.0,
            "month {m} pays claims"
        );
        assert_eq!(at(m).cash_flows.policy_charges_deducted, 0.0);
    }
    // DEC-6: new business opens at V_0 = 0; the reserve then interpolates
    // between terminal reserves, times face, times the expected in-force.
    assert_eq!(
        at(0)
            .total_reserves
            .get("statutory")
            .copied()
            .unwrap_or(0.0),
        0.0
    );
    let r6 = at(6).total_reserves["statutory"];
    let r12 = at(12).total_reserves["statutory"];
    let r24 = at(24).total_reserves["statutory"];
    let v1_at_full_inforce = 0.0012 * (500_000.0 + 250_000.0);
    assert!(
        r12 > 0.0 && r12 < v1_at_full_inforce,
        "V_1 × face × in-force: {r12}"
    );
    assert!(
        r6 > 0.0 && r6 < r12,
        "half a year in, on the way to V_1: {r6}"
    );
    assert!(r24 > r12, "the reserve builds: {r24} > {r12}");
    for d in collector.snapshot() {
        assert!(
            !matches!(
                d.category,
                DiagnosticCategory::CreditedRateStrategyMissing
                    | DiagnosticCategory::PolicyStepFailed
            ),
            "{d:?}"
        );
    }
}

// ── Whole-life policy loans (spec/policy-loans T-206 … T-211) ─────────

use crate::alm::{ContractState, PolicyLoan};
use actuarial_math::fixed::ProjectionAssumptions;
use actuarial_math::policy_month::loan::{Loan, LoanTerms, Loaned, LoanedInputs, LoanedState};
use actuarial_math::policy_month::{PolicyClock, PolicyMonthState, PremiumTerms, step_month};

const WL_PK: &str = "WL_L_M_NS_age45";
const LOAN_RATE: f64 = 0.06;

fn wl_factors() -> Vec<f64> {
    (0..50).map(|y| (0.03 * y as f64).min(0.9)).collect()
}

fn wl_product(utilization: f64, offers: bool) -> FixedBlockProduct {
    FixedBlockProduct {
        product_code: "WL_L".into(),
        issue_age: 45,
        template: FixedProductTemplate::WholeLife {
            premium_years: 20,
            cash_value_factors: Some(wl_factors()),
            loan: offers.then(|| LoanTerms::new(LOAN_RATE).unwrap()),
        },
        characteristics: HashMap::new(),
        loan_utilization: utilization,
    }
}

/// In force three years at the first ALM month (policy month 37, an
/// anniversary), with the opening loan given; `None` for no loan arm.
fn wl_entry(id: &str, opening: Option<f64>) -> PolicyStateEntry {
    let mut state = PolicyState::with_details(0.0, 100_000.0, 45);
    state.policy_month = 37;
    state.attained_age_months = 48 * 12;
    PolicyStateEntry {
        policy_id: id.to_string(),
        state,
        product_key: WL_PK.to_string(),
        product_id: "WL_L".to_string(),
        overrides: PolicyOverrides {
            face_amount: 100_000.0,
            annual_premium: 1_800.0,
            premium_mode: Some(12),
            minimum_monthly_premium: None,
        },
        issue_date: NaiveDate::from_ymd_opt(2022, 1, 1).unwrap(),
        vul_returns: None,
        contract: match opening {
            Some(principal) => ContractState::WholeLife {
                loan: PolicyLoan {
                    terms: LoanTerms::new(LOAN_RATE).unwrap(),
                    loan: Loan {
                        principal,
                        ..Loan::default()
                    },
                },
            },
            None => ContractState::None,
        },
    }
}

struct WlRun {
    result: crate::alm::AlmRunResult,
    blocks: Vec<BlockState>,
    audit: HashMap<String, Vec<flexible_engine::MonthlyPeriod>>,
}

fn wl_run(
    product: FixedBlockProduct,
    policies: Vec<PolicyStateEntry>,
    months: u32,
    reserves: bool,
) -> WlRun {
    let mortality = mortality();
    let mut orchestrator = AlmOrchestrator::with_parallel_config(
        HashMap::from([(WL_PK.to_string(), Arc::new(BlockProduct::Fixed(product)))]),
        AlmParallelConfig::sequential(),
    );
    if reserves {
        orchestrator.fixed_reserves.insert(
            WL_PK.to_string(),
            Arc::new(FixedReserveSchedule {
                basis: "statutory".into(),
                reserves: actuarial_math::fixed::NetLevelReserves {
                    net_premium: 0.015,
                    terminal: (0..50).map(|y| (0.028 * y as f64).min(0.95)).collect(),
                },
            }),
        );
    }
    orchestrator.set_audit_policies(policies.iter().map(|p| p.policy_id.clone()).collect());
    let mut blocks = vec![BlockState {
        block_id: "WL_L".to_string(),
        asset_portfolio: AssetPortfolio::new(0.0),
        policies,
        credited_rates: BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: BTreeMap::new(),
        dividend_scales: Default::default(),
        month_results: Vec::new(),
    }];
    let config = AlmRunConfig {
        projection_months: months,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..=months)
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
        projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
    };
    let asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::from([(
        "WL_L".to_string(),
        Box::new(SimpleAssetModel) as Box<dyn AssetModel>,
    )]);
    let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::from([(
        "WL_L".to_string(),
        Box::new(PriorMonthEarned) as Box<dyn CreditedRateStrategy>,
    )]);
    let assumptions_by_product = HashMap::from([(
        WL_PK.to_string(),
        FlexibleAssumptions::new(&mortality, 0.04),
    )]);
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
    let serious: Vec<_> = collector
        .snapshot()
        .into_iter()
        .filter(|d| d.severity >= crate::diagnostics::Severity::Warning)
        .collect();
    assert!(serious.is_empty(), "{serious:?}");
    let audit = orchestrator.audit_periods.lock().unwrap().clone();
    WlRun {
        result,
        blocks,
        audit,
    }
}

/// T-206: a one-policy plain WL block marched 24 months with a loan is
/// the `Loaned` driver run on its own with the same inputs, bit for bit:
/// the loan, the in-force and every period's loan fields.
#[test]
fn a_loaned_whole_life_block_is_the_loaned_driver() {
    const U: f64 = 0.3;
    const MONTHS: u32 = 24;
    let run = wl_run(
        wl_product(U, true),
        vec![wl_entry("L1", Some(2_000.0))],
        MONTHS,
        false,
    );

    let mortality = mortality();
    let assumptions = ProjectionAssumptions::new(&mortality, 0.04);
    let product = wl_product(U, true);
    let spec = product.spec_for(100_000.0, 1_800.0, None);
    let terms = LoanTerms::new(LOAN_RATE).unwrap();
    let wrapped = Loaned {
        family: &spec,
        terms: &terms,
    };
    let mut state = PolicyMonthState {
        inforce: 1.0,
        clock: PolicyClock {
            policy_month: 37,
            attained_age_months: 48 * 12,
            issue_year: None,
        },
        rates: Default::default(),
        contract: LoanedState {
            contract: (),
            loan: Loan {
                principal: 2_000.0,
                ..Loan::default()
            },
        },
    };
    let periods = &run.audit["L1"];
    assert_eq!(periods.len(), MONTHS as usize);
    for (m, p) in periods.iter().enumerate() {
        let step = step_month(
            &wrapped,
            &mut state,
            &assumptions,
            PremiumTerms {
                annual: 1_800.0,
                mode: 12,
            },
            &LoanedInputs {
                contract: (),
                utilization: U,
            },
        )
        .unwrap()
        .unwrap();
        let l = step.contract.1;
        let month = m + 1;
        for (name, got, want) in [
            ("loan_balance", p.loan_balance, l.balance),
            ("loan_interest", p.loan_interest, l.interest),
            ("loan_advanced", p.loan_advanced, l.advanced),
            ("loan_repaid", p.loan_repaid, l.repaid),
            (
                "loan_released_at_death",
                p.loan_released_at_death,
                l.released_at_death,
            ),
            ("death_claims", p.death_claims, step.death_claims),
            ("premium", p.premium, step.premium),
        ] {
            assert_eq!(got.to_bits(), want.to_bits(), "month {month} {name}");
        }
        assert!(!p.overloan, "month {month}");
    }
    let e = &run.blocks[0].policies[0];
    let ContractState::WholeLife { loan } = &e.contract else {
        panic!("the loan survives the march");
    };
    assert_eq!(loan.loan, state.contract.loan);
    assert_eq!(e.state.inforce.to_bits(), state.inforce.to_bits());
    assert!(loan.loan.capitalised > 0.0, "an anniversary capitalised");
    assert!(
        periods.iter().any(|p| p.loan_advanced > 0.0),
        "the reset advanced"
    );
}

/// T-208 (REQ-505): the block's month-1 net cash flow, by hand. Policy
/// A opens with no loan and borrows to the target; B opens above it and
/// repays down to it; both have deaths. Month 1 is policy month 37, an
/// anniversary with nothing accrued to capitalise; no lapse is assumed.
/// - CSV = year 4's factor 0.09 × 100,000 = 9,000; target = 0.3 × 9,000
///   = 2,700; the loan value is 9,000 / (1 + i)^11, above the target,
///   so A's advance is the whole 2,700 per survivor.
/// - B settles 4,000 (1 + i) at death and repays 4,000 − 2,700 = 1,300
///   per survivor.
/// - Cash = premiums − claims + loan released at death − advances +
///   repayments, with no loss: every claim exceeds the loan.
#[test]
fn the_cash_moves_with_the_advance_the_repayment_and_the_death() {
    let run = wl_run(
        wl_product(0.3, true),
        vec![wl_entry("A", Some(0.0)), wl_entry("B", Some(4_000.0))],
        1,
        false,
    );
    let cf = &run.result.block_results["WL_L"]
        .iter()
        .find(|r| r.month == 1)
        .unwrap()
        .cash_flows;
    let a = &run.audit["A"][0];
    let b = &run.audit["B"][0];
    let q = a.mortality_rate;
    let i = (1.0_f64 + LOAN_RATE).powf(1.0 / 12.0) - 1.0;
    let survivors = 1.0 - q;
    let premium = 2.0 * 1_800.0 / 12.0;
    let claims = 2.0 * q * 100_000.0;
    let released = q * 4_000.0 * (1.0 + i);
    let advance = survivors * 2_700.0;
    let repaid = survivors * 1_300.0;
    let want = premium - claims + released - advance + repaid;
    assert!(
        (cf.net_cash_flow - want).abs() < 1e-6,
        "{} vs {want}",
        cf.net_cash_flow
    );
    assert!((a.loan_advanced - advance).abs() < 1e-9);
    assert!((b.loan_repaid - repaid).abs() < 1e-9);
    assert!((b.loan_released_at_death - released).abs() < 1e-9);
    assert_eq!(a.loan_loss + b.loan_loss, 0.0);
}

/// T-209 (REQ-506): the block's policy-loan asset is the periods' loan
/// balances in force, every month.
#[test]
fn the_loan_asset_is_the_loans_in_force() {
    let run = wl_run(
        wl_product(0.3, true),
        vec![wl_entry("A", Some(0.0)), wl_entry("B", Some(4_000.0))],
        30,
        false,
    );
    for r in run.result.block_results["WL_L"]
        .iter()
        .filter(|r| r.month > 0)
    {
        let sum: f64 = ["A", "B"]
            .iter()
            .map(|id| run.audit[*id][(r.month - 1) as usize].loan_balance)
            .sum();
        assert!(sum > 0.0);
        assert!(
            (r.total_policy_loans - sum).abs() <= 1e-9 * sum,
            "month {}: {} vs {sum}",
            r.month,
            r.total_policy_loans
        );
    }
}

/// T-211 (REQ-601): a loan leaves the reserve exactly where it was, and
/// a product offering loans with none taken marches as one that offers
/// none (REQ-502).
#[test]
fn a_loan_leaves_the_whole_life_reserve_unchanged() {
    let bare = wl_run(wl_product(0.0, false), vec![wl_entry("A", None)], 30, true);
    let loaned = wl_run(
        wl_product(0.3, true),
        vec![wl_entry("A", Some(4_000.0))],
        30,
        true,
    );
    let unused = wl_run(
        wl_product(0.0, true),
        vec![wl_entry("A", Some(0.0))],
        30,
        true,
    );
    let reserves = |r: &WlRun| -> Vec<u64> {
        r.result.block_results["WL_L"]
            .iter()
            .map(|m| m.total_reserves["statutory"].to_bits())
            .collect()
    };
    assert_eq!(reserves(&loaned), reserves(&bare));
    assert_eq!(reserves(&unused), reserves(&bare));
    let cash = |r: &WlRun| -> Vec<u64> {
        r.result.block_results["WL_L"]
            .iter()
            .map(|m| m.cash_flows.net_cash_flow.to_bits())
            .collect()
    };
    assert_eq!(cash(&unused), cash(&bare), "no loan, no cash difference");
    assert_ne!(cash(&loaned), cash(&bare));
}

/// T-207 (DQ-2): an overloan pays as a surrender — its gross surrender
/// value inside `surrender_benefits` and the loan released at surrender
/// — with the `overloan` flag, and the policy leaves the books. The
/// overloan's surrender value is never more than the surrender benefits,
/// and is non-zero only with the flag.
#[test]
fn an_overloan_is_a_surrender_and_flags_itself() {
    // A loan just under the security at year 4's CSV of 9,000: the
    // month's interest takes it past on notice.
    let run = wl_run(
        wl_product(0.0, true),
        vec![wl_entry("O", Some(8_990.0))],
        3,
        false,
    );
    let periods = &run.audit["O"];
    for p in periods {
        let d = p
            .policy_loan
            .as_deref()
            .expect("a loaned period carries the detail");
        assert!(d.overloan_surrender_benefit <= p.surrender_benefits);
        assert_eq!(d.overloan_surrender_benefit != 0.0, p.overloan);
    }
    let first = &periods[0];
    assert!(first.overloan, "the notice test fires in month 1");
    let survivors = first.bom_inforce * (1.0 - first.mortality_rate);
    assert!((first.surrender_benefits - survivors * 9_000.0).abs() < 1e-6);
    assert!(first.loan_released_at_surrender > first.surrender_benefits);
    assert!(first.loan_loss > 0.0, "the loan exceeds the cash value");
    // The surrender's cash: the gross value, less the loan it settles,
    // plus the loss restoring what the floored payout did not pay, nets
    // to nothing — the overloaned policyholder receives nothing. (The
    // deaths' claims exceed the loan, so the loss is all the surrender's.)
    let surrender_cash =
        -first.surrender_benefits + first.loan_released_at_surrender - first.loan_loss;
    assert!(surrender_cash.abs() < 1e-6, "{surrender_cash}");
    assert_eq!(first.loan_balance, 0.0);
    assert_eq!(periods.len(), 1, "off the books after the overloan");
    assert_eq!(run.blocks[0].policies[0].state.inforce, 0.0);
}
