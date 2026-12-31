use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use actuarial_math::fixed::ProjectionAssumptions;
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::fund::{CoiMode, Fund};
use actuarial_math::policy_month::iswl::CoiRateBasis;
use actuarial_math::policy_month::iswl_template::{IswlCell, IswlTemplate, LoadDesign};
use actuarial_math::policy_month::{PolicyClock, PolicyMonthState, PremiumTerms, step_month};
use actuarial_math::scenario::generator::{GeneratedMonth, GeneratedScenario};
use chrono::NaiveDate;
use flexible_engine::{FlexibleAssumptions, PolicyOverrides, PolicyState};

use crate::alm::scenario_runner::{ScenarioRunConfig, ScenarioRunner};
use crate::alm::{
    AlmOrchestrator, AlmParallelConfig, AlmRunConfig, AssetModel, AssetPortfolio, BlockProduct,
    BlockState, ContractState, CreditedRateStrategy, DeclaredSchedule, EconomicScenario,
    IswlBlockProduct, MonthlyEconomicData, PolicyStateEntry, SimpleAssetModel,
};
use crate::diagnostics::{DiagnosticCollector, Severity};

const PK: &str = "ISWL_M_NS_age45";
const SEED: f64 = 0.04;
const DECLARED: f64 = 0.06;
const MONTHS: u32 = 24;

fn mortality() -> MortalityAssumptionSet {
    let mut rates = Vec::new();
    for issue_age in 20..=85 {
        for policy_year in 1..=80 {
            let attained_age = issue_age + policy_year;
            rates.push((0.001 * (1.05_f64).powi(attained_age - 30)).min(1.0));
        }
    }
    let table = MortalityTable::new(rates, 20, 85, 80, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

fn product() -> IswlBlockProduct {
    IswlBlockProduct {
        product_code: "ISWL".into(),
        issue_age: 45,
        template: IswlTemplate {
            premium_years: 100,
            cash_value_factors: (0..75).map(|y| (0.02 * y as f64).min(0.9)).collect(),
            guaranteed_rate: 0.03,
            coi_rates: "unused".into(),
            coi_rate_basis: CoiRateBasis::Monthly,
            coi_mode: CoiMode::Monthly,
            load_design: LoadDesign::NetPremium {
                net_premium_per_unit_table: "unused".into(),
            },
            loan: None,
        },
        cell: IswlCell {
            coi_rates_monthly_per_1000: vec![0.08; 75],
            net_premium_per_unit: 15.0,
        },
        characteristics: HashMap::new(),
        loan_utilization: 0.0,
    }
}

fn entry(fund: f64) -> PolicyStateEntry {
    PolicyStateEntry {
        policy_id: "I1".into(),
        state: PolicyState::with_details(0.0, 100_000.0, 45),
        product_key: PK.into(),
        product_id: "ISWL".into(),
        overrides: PolicyOverrides {
            face_amount: 100_000.0,
            annual_premium: 2_400.0,
            premium_mode: Some(12),
            minimum_monthly_premium: None,
        },
        issue_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        vul_returns: None,
        contract: ContractState::Iswl {
            fund: Fund { value: fund },
            charge_excess_total: 0.0,
            offset_elected: false,
            loan: None,
        },
    }
}

fn block(fund: f64) -> BlockState {
    BlockState {
        block_id: "ISWL".into(),
        asset_portfolio: AssetPortfolio::new(0.0),
        policies: vec![entry(fund)],
        credited_rates: BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: BTreeMap::new(),
        dividend_scales: Default::default(),
        month_results: Vec::new(),
    }
}

fn orchestrator() -> AlmOrchestrator {
    AlmOrchestrator::with_parallel_config(
        HashMap::from([(PK.to_string(), Arc::new(BlockProduct::Iswl(product())))]),
        AlmParallelConfig::sequential(),
    )
}

fn strategies() -> HashMap<String, Box<dyn CreditedRateStrategy>> {
    HashMap::from([(
        "ISWL".to_string(),
        Box::new(DeclaredSchedule {
            rates: vec![DECLARED],
        }) as Box<dyn CreditedRateStrategy>,
    )])
}

fn asset_models() -> HashMap<String, Box<dyn AssetModel>> {
    HashMap::from([(
        "ISWL".to_string(),
        Box::new(SimpleAssetModel) as Box<dyn AssetModel>,
    )])
}

/// The fund the driver rolls on its own for the same policy and rates:
/// the seed in month 1, the declared rate after (REQ-211).
fn expected(fund: f64, mortality: &MortalityAssumptionSet) -> (Fund, f64) {
    let spec = product().spec_for(100_000.0, None, false);
    let assumptions = ProjectionAssumptions::new(mortality, 0.04);
    let mut state = PolicyMonthState {
        inforce: 1.0,
        clock: PolicyClock {
            policy_month: 1,
            attained_age_months: 45 * 12,
            issue_year: None,
        },
        rates: Default::default(),
        contract: Fund { value: fund },
    };
    let premium = PremiumTerms {
        annual: 2_400.0,
        mode: 12,
    };
    for m in 1..=MONTHS {
        let annual = if m == 1 { SEED } else { DECLARED };
        let rate = (1.0_f64 + annual).powf(1.0 / 12.0) - 1.0;
        step_month(&spec, &mut state, &assumptions, premium, &rate)
            .unwrap()
            .unwrap();
    }
    (state.contract, state.inforce)
}

fn economy(months: u32) -> EconomicScenario {
    EconomicScenario {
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
    }
}

#[test]
fn an_iswl_block_rolls_the_fund_at_the_products_credited_rate() {
    let mortality = mortality();
    let orchestrator = orchestrator();
    let mut blocks = vec![block(5_000.0)];
    let config = AlmRunConfig {
        projection_months: MONTHS,
        seed_credited_rate: SEED,
        economic_scenario: economy(MONTHS),
        projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
    };
    let assumptions_by_product =
        HashMap::from([(PK.to_string(), FlexibleAssumptions::new(&mortality, 0.04))]);
    let collector = DiagnosticCollector::new();
    let result = orchestrator.run_with_diagnostics(
        &mut blocks,
        &config,
        &asset_models(),
        &strategies(),
        &assumptions_by_product,
        None,
        None,
        &collector,
    );
    let serious: Vec<_> = collector
        .snapshot()
        .into_iter()
        .filter(|d| d.severity >= Severity::Warning)
        .collect();
    assert!(serious.is_empty(), "{serious:?}");

    let (want_fund, want_inforce) = expected(5_000.0, &mortality);
    let e = &blocks[0].policies[0];
    let ContractState::Iswl {
        fund,
        charge_excess_total,
        offset_elected,
        ..
    } = &e.contract
    else {
        panic!("the ISWL state survives the march");
    };
    assert_eq!(fund.value.to_bits(), want_fund.value.to_bits());
    assert_eq!(e.state.inforce.to_bits(), want_inforce.to_bits());
    assert_eq!(*charge_excess_total, 0.0, "the fund stays positive");
    assert!(!offset_elected);
    assert_eq!(e.state.policy_month, 1 + MONTHS);
    assert_eq!(e.state.account_value, 0.0, "the fund is not UL's AV");

    // The block sees the fund as its account value, and credited the
    // product's rate.
    let results = &result.block_results["ISWL"];
    let last = results.last().unwrap();
    assert_eq!(last.total_account_value, fund.value * e.state.inforce);
    let first = results.iter().find(|r| r.month == 1).unwrap();
    assert!((first.credited_rate - SEED).abs() < 1e-15);
    assert!((last.credited_rate - DECLARED).abs() < 1e-15);
}

/// `spec/iswl` T-206: with a schedule under which CRVM governs in some
/// months and the fund in others, the block's statutory total is the sum
/// of the policies' period reserves every month — the one function
/// serves both.
#[test]
fn the_block_reserve_is_the_sum_of_the_iswl_period_reserves() {
    use crate::alm::IswlReserveSchedule;
    let mortality = mortality();
    let mut orchestrator = orchestrator();
    orchestrator.iswl_reserves.insert(
        PK.to_string(),
        Arc::new(IswlReserveSchedule {
            basis: "statutory".into(),
            // Year 1 low (the fund of 5,000 governs), year 2 high (CRVM
            // at 0.12 × 100,000 governs as it grades in).
            crvm_terminal: vec![0.0, 0.01, 0.12, 0.15],
            cash_value_factors: (0..75).map(|y| (0.02 * y as f64).min(0.9)).collect(),
        }),
    );
    let mut second = entry(5_000.0);
    second.policy_id = "I2".into();
    second.overrides.face_amount = 50_000.0;
    let mut b = block(5_000.0);
    b.policies.push(second);
    let mut blocks = vec![b];
    orchestrator.set_audit_policies(std::collections::HashSet::from([
        "I1".to_string(),
        "I2".to_string(),
    ]));
    let config = AlmRunConfig {
        projection_months: MONTHS,
        seed_credited_rate: SEED,
        economic_scenario: economy(MONTHS),
        projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
    };
    let assumptions_by_product =
        HashMap::from([(PK.to_string(), FlexibleAssumptions::new(&mortality, 0.04))]);
    let result = orchestrator.run_with_diagnostics(
        &mut blocks,
        &config,
        &asset_models(),
        &strategies(),
        &assumptions_by_product,
        None,
        None,
        &DiagnosticCollector::new(),
    );
    let audit = orchestrator.audit_periods.lock().unwrap();
    let (mut floor_months, mut crvm_months) = (0, 0);
    for r in result.block_results["ISWL"].iter().filter(|r| r.month >= 1) {
        let periods: Vec<_> = ["I1", "I2"]
            .iter()
            .map(|id| audit[*id].iter().find(|p| p.month == r.month).unwrap())
            .collect();
        let sum: f64 = periods.iter().map(|p| p.reserves["statutory"]).sum();
        assert!(
            (r.total_reserves["statutory"] - sum).abs() < 1e-9,
            "month {}: block {} vs periods {sum}",
            r.month,
            r.total_reserves["statutory"]
        );
        // The first policy's reserve against its own fund: equal when the
        // floor governs, above it when CRVM does.
        let p = periods[0];
        let fund = p.eom_account_value;
        if (p.reserves["statutory"] - fund).abs() < 1e-9 {
            floor_months += 1;
        } else {
            assert!(p.reserves["statutory"] > fund);
            crvm_months += 1;
        }
    }
    assert!(
        floor_months > 0 && crvm_months > 0,
        "{floor_months} / {crvm_months}"
    );
}

/// REQ-204: an elected policy whose fund is above the GCV has its premium
/// paid by the fund. The premium items still carry it gross — it is a
/// premium paid — but it is not cash, so the block's net cash flow, which
/// the assets receive, leaves it out.
#[test]
fn a_premium_the_fund_pays_is_not_cash_for_the_block() {
    use actuarial_math::product::ProjectionItem;
    let mortality = mortality();
    let orchestrator = orchestrator();
    let mut b = block(50_000.0);
    b.policies[0].contract = ContractState::Iswl {
        fund: Fund { value: 50_000.0 },
        charge_excess_total: 0.0,
        offset_elected: true,
        loan: None,
    };
    let mut blocks = vec![b];
    let config = AlmRunConfig {
        projection_months: MONTHS,
        seed_credited_rate: SEED,
        economic_scenario: economy(MONTHS),
        projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
    };
    let assumptions_by_product =
        HashMap::from([(PK.to_string(), FlexibleAssumptions::new(&mortality, 0.04))]);
    let result = orchestrator.run_with_diagnostics(
        &mut blocks,
        &config,
        &asset_models(),
        &strategies(),
        &assumptions_by_product,
        None,
        None,
        &DiagnosticCollector::new(),
    );
    for r in result.block_results["ISWL"].iter().filter(|r| r.month >= 1) {
        let cf = &r.cash_flows;
        let from_fund = cf
            .items
            .get(&ProjectionItem::PremiumFromFund)
            .copied()
            .unwrap_or(0.0);
        assert!(cf.premiums_received > 0.0, "month {}", r.month);
        assert_eq!(from_fund, cf.premiums_received, "the fund pays it all");
        let want = cf.premiums_received
            - from_fund
            - cf.death_claims_paid
            - cf.surrender_benefits_paid
            - cf.maturity_benefits_paid
            - cf.acquisition_expense
            - cf.maintenance_expense;
        assert_eq!(cf.net_cash_flow, want, "month {}", r.month);
        assert!(cf.net_cash_flow < 0.0, "no premium cash came in");
    }
}

fn generated(index: u32) -> GeneratedScenario {
    GeneratedScenario {
        scenario_index: index,
        months: (0..=MONTHS)
            .map(|m| GeneratedMonth {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: vec![(3, 0.04), (120, 0.045)],
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.02, 0.01, 0.005],
                derived: Vec::new(),
            })
            .collect(),
    }
}

/// REQ-302: each scenario starts from the inforce fund, not from where
/// the previous scenario left it.
#[test]
fn every_scenario_starts_from_the_same_fund() {
    let mortality = mortality();
    let orchestrator = orchestrator();
    let initial = vec![block(5_000.0)];
    let assumptions_by_product =
        HashMap::from([(PK.to_string(), FlexibleAssumptions::new(&mortality, 0.04))]);
    let run = ScenarioRunner::run(
        &[generated(0), generated(1)],
        &ScenarioRunConfig {
            projection_months: MONTHS,
            seed_credited_rate: SEED,
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        },
        &initial,
        &orchestrator,
        &asset_models(),
        &strategies(),
        &assumptions_by_product,
        None,
        None,
    );
    let av = |i: usize| -> Vec<u64> {
        run.scenario_results[i].1.block_results["ISWL"]
            .iter()
            .map(|r| r.total_account_value.to_bits())
            .collect()
    };
    assert_eq!(
        av(0).len(),
        MONTHS as usize + 1,
        "the opening row and every month"
    );
    assert_eq!(av(0), av(1));
    let ContractState::Iswl { fund, .. } = &initial[0].policies[0].contract else {
        unreachable!()
    };
    assert_eq!(fund.value, 5_000.0, "the initial blocks are not marched");
}

/// `spec/iswl` T-301 (actuary 2026-11-03): the ledger's side fund account
/// holds the fund. Posting the opening fund, then every month's items
/// against the fund liability (premium in, fund-paid premium, collected
/// COI and loads, uncollected charges, interest, releases), its running
/// balance equals the unfloored fund in force at every month end. The mix
/// covers an elected offset, a negative opening fund, new business, and
/// funds that go negative under the cap, so every leg carries weight.
#[test]
fn the_side_fund_liability_holds_the_fund_every_month() {
    use actuarial_math::product::ProjectionItem as I;
    let mortality = mortality();
    let mut heavy = product();
    // A COI above the net premium, so the funds run down and go negative.
    heavy.cell.coi_rates_monthly_per_1000 = vec![2.0; 75];
    let orchestrator = AlmOrchestrator::with_parallel_config(
        HashMap::from([(PK.to_string(), Arc::new(BlockProduct::Iswl(heavy)))]),
        AlmParallelConfig::sequential(),
    );
    let with = |id: &str, fund: f64, elected: bool| {
        let mut e = entry(fund);
        e.policy_id = id.into();
        e.contract = ContractState::Iswl {
            fund: Fund { value: fund },
            charge_excess_total: 0.0,
            offset_elected: elected,
            loan: None,
        };
        e
    };
    // An annual premium under the monthly COI: it opens owing 100, the
    // first premium collects it, and the fund dips and recovers again.
    let mut annual = with("annual", -100.0, false);
    annual.overrides.premium_mode = Some(1);
    let mut b = block(0.0);
    b.policies = vec![
        with("elected", 5_000.0, true),
        with("negative", -500.0, false),
        with("new", 0.0, false),
        annual,
    ];
    let mut blocks = vec![b];
    let config = AlmRunConfig {
        projection_months: MONTHS,
        seed_credited_rate: SEED,
        economic_scenario: economy(MONTHS),
        projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
    };
    let assumptions_by_product =
        HashMap::from([(PK.to_string(), FlexibleAssumptions::new(&mortality, 0.04))]);
    let result = orchestrator.run_with_diagnostics(
        &mut blocks,
        &config,
        &asset_models(),
        &strategies(),
        &assumptions_by_product,
        None,
        None,
        &DiagnosticCollector::new(),
    );
    let results = &result.block_results["ISWL"];
    let opening = &results[0];
    assert_eq!(opening.month, 0);
    assert_eq!(
        opening.total_side_fund, 4_400.0,
        "a negative fund stays negative"
    );
    assert_eq!(opening.total_side_fund_owed, 600.0);

    let mut balance = opening.total_side_fund;
    // The uncollected-charges account opens at what is owed and moves
    // by its item, so it must hold what the negative funds owe.
    let mut owed = opening.total_side_fund_owed;
    let (mut paid_from_fund, mut uncollected, mut collected) = (0.0, 0.0, 0.0);
    for r in &results[1..] {
        let item = |i: I| r.cash_flows.items.get(&i).copied().unwrap_or(0.0);
        paid_from_fund += item(I::PremiumFromFund);
        uncollected += item(I::UncollectedFundCharges);
        collected += item(I::UncollectableChargesCollected);
        owed += item(I::UncollectedFundCharges);
        assert!(
            (owed - r.total_side_fund_owed).abs() < 1e-9,
            "month {}: uncollected {owed} against owed {}",
            r.month,
            r.total_side_fund_owed
        );
        balance += item(I::PremiumToFund) + item(I::InterestCredited)
            - item(I::PremiumFromFund)
            - item(I::CoiCharge)
            - item(I::ExpenseCharges)
            - item(I::UncollectedFundCharges)
            - item(I::UncollectableChargesCollected)
            - item(I::AvReleasedAtDeath)
            - item(I::AvReleasedAtLapse);
        assert!(
            (balance - r.total_side_fund).abs() < 1e-9,
            "month {}: ledger fund {balance} against fund in force {}",
            r.month,
            r.total_side_fund
        );
    }
    assert!(paid_from_fund > 0.0, "the offset paid a premium");
    assert!(uncollected > 0.0, "the cap bound");
    assert!(collected > 100.0, "a premium collected, more than once");
    assert!(
        results.last().unwrap().total_side_fund < results.last().unwrap().total_account_value,
        "some fund is negative at the end, so the floor and the ledger differ"
    );
}

// ── Whole-life policy loans (spec/policy-loans T-206, T-207) ──────────

fn loan_terms() -> actuarial_math::policy_month::loan::LoanTerms {
    actuarial_math::policy_month::loan::LoanTerms::new(0.06)
        .unwrap()
        .with_loaned_fund_spread(0.02, 0.03)
        .unwrap()
}

fn loaned(fund: f64, principal: f64, utilization: f64) -> (AlmOrchestrator, BlockState) {
    let mut p = product();
    p.template.loan = Some(loan_terms());
    p.loan_utilization = utilization;
    let mut o = AlmOrchestrator::with_parallel_config(
        HashMap::from([(PK.to_string(), Arc::new(BlockProduct::Iswl(p)))]),
        AlmParallelConfig::sequential(),
    );
    o.set_audit_policies(std::collections::HashSet::from(["I1".to_string()]));
    let mut b = block(fund);
    b.policies[0].contract = ContractState::Iswl {
        fund: Fund { value: fund },
        charge_excess_total: 0.0,
        offset_elected: false,
        loan: Some(crate::alm::PolicyLoan {
            terms: loan_terms(),
            loan: actuarial_math::policy_month::loan::Loan {
                principal,
                ..Default::default()
            },
        }),
    };
    (o, b)
}

fn run_loaned(
    orchestrator: &AlmOrchestrator,
    blocks: &mut [BlockState],
    mortality: &MortalityAssumptionSet,
    months: u32,
) -> crate::alm::AlmRunResult {
    let assumptions_by_product =
        HashMap::from([(PK.to_string(), FlexibleAssumptions::new(mortality, 0.04))]);
    let collector = DiagnosticCollector::new();
    let result = orchestrator.run_with_diagnostics(
        blocks,
        &AlmRunConfig {
            projection_months: months,
            seed_credited_rate: SEED,
            economic_scenario: economy(months),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        },
        &asset_models(),
        &strategies(),
        &assumptions_by_product,
        None,
        None,
        &collector,
    );
    let serious: Vec<_> = collector
        .snapshot()
        .into_iter()
        .filter(|d| d.severity >= Severity::Warning)
        .collect();
    assert!(serious.is_empty(), "{serious:?}");
    result
}

/// T-206: a loaned ISWL policy marched 24 months in the block is the
/// `Loaned` driver on its own at the same rates, bit for bit: the fund
/// (its loaned pool credited at the loaned rate, D-5), the loan and the
/// in-force.
#[test]
fn a_loaned_iswl_block_is_the_loaned_driver() {
    use actuarial_math::policy_month::loan::{Loan, Loaned, LoanedInputs, LoanedState};
    const U: f64 = 0.25;
    let mortality = mortality();
    let (orchestrator, b) = loaned(5_000.0, 1_000.0, U);
    let mut blocks = vec![b];
    run_loaned(&orchestrator, &mut blocks, &mortality, MONTHS);

    let spec = product().spec_for(100_000.0, None, false);
    let terms = loan_terms();
    let wrapped = Loaned {
        family: &spec,
        terms: &terms,
    };
    let assumptions = ProjectionAssumptions::new(&mortality, 0.04);
    let mut state = PolicyMonthState {
        inforce: 1.0,
        clock: PolicyClock {
            policy_month: 1,
            attained_age_months: 45 * 12,
            issue_year: None,
        },
        rates: Default::default(),
        contract: LoanedState {
            contract: Fund { value: 5_000.0 },
            loan: Loan {
                principal: 1_000.0,
                ..Loan::default()
            },
        },
    };
    let premium = PremiumTerms {
        annual: 2_400.0,
        mode: 12,
    };
    let audit = orchestrator.audit_periods.lock().unwrap();
    let periods = &audit["I1"];
    for m in 1..=MONTHS {
        let annual = if m == 1 { SEED } else { DECLARED };
        let rate = (1.0_f64 + annual).powf(1.0 / 12.0) - 1.0;
        let step = step_month(
            &wrapped,
            &mut state,
            &assumptions,
            premium,
            &LoanedInputs {
                contract: rate,
                utilization: U,
            },
        )
        .unwrap()
        .unwrap();
        let p = &periods[(m - 1) as usize];
        let (fund, l) = step.contract;
        assert_eq!(p.loan_balance.to_bits(), l.balance.to_bits(), "month {m}");
        assert_eq!(
            p.interest_credited.to_bits(),
            fund.fund.interest.to_bits(),
            "month {m}"
        );
    }
    let e = &blocks[0].policies[0];
    let ContractState::Iswl { fund, loan, .. } = &e.contract else {
        panic!("the ISWL state survives the march");
    };
    assert_eq!(
        fund.value.to_bits(),
        state.contract.contract.value.to_bits()
    );
    assert_eq!(loan.unwrap().loan, state.contract.loan);
    assert_eq!(e.state.inforce.to_bits(), state.inforce.to_bits());
}

/// T-207 (DQ-2): at an ISWL overloan the fund leaves with the surrender
/// as a lapsing policy's does, through `av_released_at_lapse`, and the
/// closing account value is zero: nobody is left holding it.
#[test]
fn an_iswl_overloan_releases_the_fund_as_a_surrender() {
    let mortality = mortality();
    // Month 1's surrender value is the fund (the GCV is 0 in year 1);
    // a loan just under it overloans on notice.
    let (orchestrator, b) = loaned(5_000.0, 5_190.0, 0.0);
    let mut blocks = vec![b];
    run_loaned(&orchestrator, &mut blocks, &mortality, 3);
    let audit = orchestrator.audit_periods.lock().unwrap();
    let p = &audit["I1"][0];
    assert!(p.overloan);
    let d = p.policy_loan.as_deref().unwrap();
    let survivors = p.bom_inforce * (1.0 - p.mortality_rate);
    assert!(d.overloan_surrender_benefit > 0.0);
    assert!(d.overloan_surrender_benefit <= p.surrender_benefits);
    assert_eq!(p.eom_account_value, 0.0);
    assert!(
        p.av_released_at_lapse > 0.0,
        "the fund released with the overloan's surrender"
    );
    assert!(p.av_released_at_lapse <= survivors * p.surrender_value + 1e-9);
    assert_eq!(audit["I1"].len(), 1, "off the books");
}
