use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use actuarial_math::fixed::{ProjectionAssumptions, crvm_whole_life_reserves, whole_life_values};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::dividend::DividendScale;
use actuarial_math::policy_month::par_wl::{Election, ParWlCell, ParWlInputs, ParWlState};
use actuarial_math::policy_month::par_wl_template::ParWlTemplate;
use actuarial_math::policy_month::{PolicyClock, PolicyMonthState, PremiumTerms, step_month};
use actuarial_math::scenario::generator::{GeneratedMonth, GeneratedScenario};
use chrono::NaiveDate;
use flexible_engine::assumption_bundle::{Frequency, InflationConfig, InflationMode};
use flexible_engine::assumptions::resolved::ResolvedExpenses;
use flexible_engine::expense_category::{DurationRow, ExpenseCategory};
use flexible_engine::{FlexibleAssumptions, PolicyOverrides, PolicyState};

use crate::alm::scenario_runner::{ScenarioRunConfig, ScenarioRunner};
use crate::alm::{
    AlmOrchestrator, AlmParallelConfig, AlmRunConfig, AssetModel, AssetPortfolio, BlockProduct,
    BlockState, ContractState, CreditedRateStrategy, DividendScaleBook, DividendScaleOpening,
    EconomicScenario, MonthlyEconomicData, ParWlBlockProduct, ParWlReserveSchedule,
    PolicyStateEntry, SimpleAssetModel, YearToDate, month_ends_a_calendar_year,
};
use crate::diagnostics::{DiagnosticCollector, Severity};

const PK: &str = "PAR_WL_M_NS_age45";
const PID: &str = "PAR_WL";
const FACE: f64 = 100_000.0;
const PREMIUM: f64 = 2_400.0;
/// `SimpleAssetModel` earns the risk-free rate plus the credit spread.
const EARNED: f64 = 0.05;
const OPENING: DividendScaleOpening = DividendScaleOpening {
    interest_rate: 0.048,
    expense_per_unit: 0.0003,
    deposit_rate: 0.04,
    ytd_income: 0.0,
    ytd_base: 0.0,
    ytd_expected_expense: 0.0,
    ytd_actual_expense: 0.0,
};
const INTEREST_SPREAD: f64 = 0.005;
const ACCUMULATION_SPREAD: f64 = 0.01;

fn mortality() -> MortalityAssumptionSet {
    let mut rates = Vec::new();
    for issue_age in 20..=85 {
        for policy_year in 1..=80 {
            let attained_age = issue_age + policy_year;
            rates.push((0.001 * (1.05_f64).powi(attained_age - 30)).min(1.0));
        }
    }
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &MortalityTable::new(rates, 20, 85, 80, 0),
        &[],
    ))
}

fn factors() -> Vec<f64> {
    (0..75).map(|y| (0.02 * y as f64).min(0.9)).collect()
}

fn expenses(per_policy_annual: f64, per_claim: f64) -> ResolvedExpenses {
    ResolvedExpenses::new(
        "test".into(),
        InflationConfig {
            mode: InflationMode::Flat,
            base_date: None,
            rate: Some(0.0),
            vector: None,
            vector_frequency: Frequency::default(),
            scenario_index: None,
            real_rate: None,
            margin: None,
            rationale: String::new(),
        },
        vec![ExpenseCategory {
            name: "maintenance".into(),
            deferrable: false,
            durations: vec![DurationRow {
                from: 1,
                per_policy: per_policy_annual,
                per_death: per_claim,
                ..Default::default()
            }],
            ..Default::default()
        }],
    )
}

fn schedule(
    mortality: &MortalityAssumptionSet,
    expected: ResolvedExpenses,
) -> ParWlReserveSchedule {
    let crvm = crvm_whole_life_reserves(45, None, 100, mortality, 0.04).unwrap();
    // The dividend bundle's mortality is 90% of the projection's, so the
    // mortality component is a loss, floored to zero; the interest
    // component carries the dividend.
    let cell = ParWlCell {
        base_reserve: ParWlCell::base_reserve_by_year(&crvm.terminal, &factors()),
        dividend_bundle: "div_test".into(),
        expected_interest: 0.04,
        expected_mortality: Arc::new(mortality.clone()),
        guaranteed: whole_life_values(45, None, mortality, 0.03).unwrap(),
        valuation: whole_life_values(45, None, mortality, 0.04).unwrap(),
    };
    ParWlReserveSchedule {
        basis: "statutory".into(),
        crvm_terminal: crvm.terminal,
        cash_value_factors: factors(),
        cell: Arc::new(cell),
        expected_expenses: Arc::new(expected),
    }
}

fn product() -> ParWlBlockProduct {
    ParWlBlockProduct {
        product_code: PID.into(),
        issue_age: 45,
        template: ParWlTemplate {
            premium_years: 100,
            cash_value_factors: factors(),
            minimum_accumulation_rate: 0.03,
            loan: None,
        },
        characteristics: HashMap::new(),
        loan_utilization: 0.0,
    }
}

fn entry(id: &str, election: Election, state: ParWlState) -> PolicyStateEntry {
    PolicyStateEntry {
        policy_id: id.into(),
        state: PolicyState::with_details(0.0, FACE, 45),
        product_key: PK.into(),
        product_id: PID.into(),
        overrides: PolicyOverrides {
            face_amount: FACE,
            annual_premium: PREMIUM,
            premium_mode: Some(12),
            minimum_monthly_premium: None,
        },
        issue_date: NaiveDate::from_ymd_opt(2025, 2, 1).unwrap(),
        vul_returns: None,
        contract: ContractState::ParWl {
            state,
            election,
            loan: None,
        },
    }
}

fn accumulate() -> Election {
    Election {
        accumulate: 1.0,
        ..Election::default()
    }
}

fn block(policies: Vec<PolicyStateEntry>) -> BlockState {
    BlockState {
        block_id: PID.into(),
        asset_portfolio: AssetPortfolio::new(0.0),
        policies,
        credited_rates: BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: BTreeMap::new(),
        dividend_scales: BTreeMap::from([(
            PID.to_string(),
            DividendScaleBook::open(&OPENING, INTEREST_SPREAD, ACCUMULATION_SPREAD),
        )]),
        month_results: Vec::new(),
    }
}

fn orchestrator(schedule: ParWlReserveSchedule) -> AlmOrchestrator {
    let mut o = AlmOrchestrator::with_parallel_config(
        HashMap::from([(PK.to_string(), Arc::new(BlockProduct::ParWl(product())))]),
        AlmParallelConfig::sequential(),
    );
    o.par_wl_reserves.insert(PK.to_string(), Arc::new(schedule));
    o
}

fn asset_models() -> HashMap<String, Box<dyn AssetModel>> {
    HashMap::from([(
        PID.to_string(),
        Box::new(SimpleAssetModel) as Box<dyn AssetModel>,
    )])
}

/// Every block needs a strategy (`validate_alm_run`); par WL credits
/// none, so its rate is never read.
fn strategies() -> HashMap<String, Box<dyn CreditedRateStrategy>> {
    HashMap::from([(
        PID.to_string(),
        Box::new(crate::alm::DeclaredSchedule { rates: vec![0.0] })
            as Box<dyn CreditedRateStrategy>,
    )])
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

fn run(
    orchestrator: &AlmOrchestrator,
    blocks: &mut [BlockState],
    mortality: &MortalityAssumptionSet,
    actual: &ResolvedExpenses,
    months: u32,
) -> crate::alm::AlmRunResult {
    let mut fa = FlexibleAssumptions::new(mortality, 0.04);
    fa.expenses = Some(actual);
    let collector = DiagnosticCollector::new();
    let result = orchestrator.run_with_diagnostics(
        blocks,
        &AlmRunConfig {
            projection_months: months,
            seed_credited_rate: 0.04,
            economic_scenario: economy(months),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 2, 1).unwrap(),
        },
        &asset_models(),
        &strategies(),
        &HashMap::from([(PK.to_string(), fa)]),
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

/// T-204: 26 months in the block equal the driver run on its own with
/// the inputs the block set: the opening scale until the year end at
/// month 11 (February start: December 2025 closes it), then the scale
/// it sets — the year's earned rate less the spreads, and no expense
/// component on zero expenses.
#[test]
fn a_par_wl_block_is_the_driver_with_the_blocks_scale() {
    const MONTHS: u32 = 26;
    let mortality = mortality();
    let zero = expenses(0.0, 0.0);
    let sched = schedule(&mortality, zero.clone());
    let cell = Arc::clone(&sched.cell);
    let orchestrator = orchestrator(sched);
    let mut blocks = vec![block(vec![entry(
        "P1",
        accumulate(),
        ParWlState::default(),
    )])];
    run(&orchestrator, &mut blocks, &mortality, &zero, MONTHS);

    // The block's year: eleven months at the earned rate, base 1.
    let (mut income, mut base) = (0.0, 0.0);
    for _ in 0..11 {
        income += EARNED * 1.0 / 12.0;
        base += 1.0 / 12.0;
    }
    let earned_year = income / base;
    let after = ParWlInputs {
        latest_scale: DividendScale {
            interest_rate: earned_year - INTEREST_SPREAD,
            expense_per_unit: 0.0,
        },
        deposit_rate_annual: earned_year - ACCUMULATION_SPREAD,
    };
    let before = ParWlInputs {
        latest_scale: DividendScale {
            interest_rate: OPENING.interest_rate,
            expense_per_unit: OPENING.expense_per_unit,
        },
        deposit_rate_annual: OPENING.deposit_rate,
    };
    let spec = product().spec_for(&cell, FACE, None, accumulate(), None);
    let assumptions = ProjectionAssumptions::new(&mortality, 0.04);
    let mut state = PolicyMonthState {
        inforce: 1.0,
        clock: PolicyClock {
            policy_month: 1,
            attained_age_months: 45 * 12,
            issue_year: Some(2025),
        },
        rates: Default::default(),
        contract: ParWlState::default(),
    };
    let premium = PremiumTerms {
        annual: PREMIUM,
        mode: 12,
    };
    for m in 1..=MONTHS {
        let inputs = if m <= 11 { &before } else { &after };
        step_month(&spec, &mut state, &assumptions, premium, inputs)
            .unwrap()
            .unwrap();
    }
    let e = &blocks[0].policies[0];
    let ContractState::ParWl { state: got, .. } = &e.contract else {
        panic!("the par WL state survives the march");
    };
    assert_eq!(e.state.inforce.to_bits(), state.inforce.to_bits());
    assert_eq!(*got, state.contract);
    assert!(
        got.accumulate.value > 0.0,
        "year 1's dividend was paid and accumulated"
    );
    assert_eq!(
        got.scale, after.latest_scale,
        "year 3 took up the scale set at the year end"
    );
    let book = &blocks[0].dividend_scales[PID];
    assert_eq!(book.latest, after.latest_scale);
    assert_eq!(book.deposit_rate_annual, after.deposit_rate_annual);
}

/// T-205: one policy-month's expense on each basis, by hand. Month 1, one
/// life at the start: actual 72 a year per policy and 400 a claim,
/// expected 60 and 500.
#[test]
fn the_months_expense_actual_and_expected_by_hand() {
    let mortality = mortality();
    let actual = expenses(72.0, 400.0);
    let mut orchestrator = orchestrator(schedule(&mortality, expenses(60.0, 500.0)));
    orchestrator.set_audit_policies(std::collections::HashSet::from(["P1".to_string()]));
    let mut blocks = vec![block(vec![entry(
        "P1",
        accumulate(),
        ParWlState::default(),
    )])];
    run(&orchestrator, &mut blocks, &mortality, &actual, 1);
    let periods = orchestrator.audit_periods.lock().unwrap();
    let p = &periods["P1"][0];
    let deaths = p.bom_inforce * p.mortality_rate;
    let want_actual = 72.0 * 1.0 * (1.0 / 12.0) + 400.0 * deaths;
    let want_expected = 60.0 * 1.0 * (1.0 / 12.0) + 500.0 * deaths;
    assert!(
        (p.maintenance_expense - want_actual).abs() < 1e-12,
        "{}",
        p.maintenance_expense
    );
    let d = p
        .par_wl
        .as_deref()
        .expect("a par WL period carries its detail");
    assert!(
        (d.expected_expense - want_expected).abs() < 1e-12,
        "{}",
        d.expected_expense
    );
    // The year to date holds the month's two sums.
    let ytd = blocks[0].dividend_scales[PID].ytd;
    assert!((ytd.actual_expense - want_actual).abs() < 1e-12);
    assert!((ytd.expected_expense - want_expected).abs() < 1e-12);
}

/// T-206: the year end fires once a year, in the month whose span holds
/// December 31, whatever day the projection starts on.
#[test]
fn a_calendar_year_closes_once_in_the_month_holding_december_31() {
    let ends = |start: NaiveDate| -> Vec<u32> {
        (1..=26)
            .filter(|&m| month_ends_a_calendar_year(start, m))
            .collect()
    };
    let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
    // A month-end start: December's month closes the year.
    assert_eq!(ends(d(2025, 10, 31)), vec![2, 14, 26]);
    // Mid-month: the month from 5 December to 5 January holds the 31st.
    assert_eq!(ends(d(2025, 11, 5)), vec![2, 14, 26]);
    // A start on 31 December itself: that day is the valuation date, in
    // no projected month; the next year's closes at month 12.
    assert_eq!(ends(d(2025, 12, 31)), vec![12, 24]);
    assert_eq!(ends(d(2025, 2, 1)), vec![11, 23]);
}

/// T-206: the year end's arithmetic, by hand, with the opening year to
/// date carried into it (REQ-108): half a year at 4% from the extract
/// (income 0.02, base 0.5), half projected at 6% on a base of 2.
#[test]
fn the_year_end_scale_by_hand() {
    let mut b = block(vec![entry("P1", accumulate(), ParWlState::default())]);
    {
        let book = b.dividend_scales.get_mut(PID).unwrap();
        book.ytd = YearToDate {
            income: 0.02,
            base: 0.5,
            expected_expense: 900.0,
            actual_expense: 700.0,
        };
    }
    b.policies[0].state.inforce = 0.8;
    for m in 1..=6 {
        b.close_dividend_month(0.06, 2.0, m == 6);
    }
    // (0.02 + 6 × 0.06 × 2 / 12) / (0.5 + 6 × 2 / 12) = 0.08 / 1.5.
    let earned = 0.08 / 1.5;
    let book = &b.dividend_scales[PID];
    assert!((book.latest.interest_rate - (earned - INTEREST_SPREAD)).abs() < 1e-15);
    assert!((book.deposit_rate_annual - (earned - ACCUMULATION_SPREAD)).abs() < 1e-15);
    // (900 − 700) / (100,000 × 0.8).
    assert!((book.latest.expense_per_unit - 200.0 / 80_000.0).abs() < 1e-18);
    assert_eq!(book.ytd, YearToDate::default(), "the year to date resets");
}

/// T-208: the block's statutory total is the sum of the period reserves,
/// and in each month the dividend liability per surviving policy equals
/// the pro-rata dividend per death: the same year's dividend, the same
/// months of it.
#[test]
fn the_block_reserve_and_the_dividend_liability() {
    let mortality = mortality();
    let zero = expenses(0.0, 0.0);
    let mut orchestrator = orchestrator(schedule(&mortality, zero.clone()));
    let mut second = entry("P2", accumulate(), ParWlState::default());
    second.overrides.face_amount = 50_000.0;
    let mut blocks = vec![block(vec![
        entry("P1", accumulate(), ParWlState::default()),
        second,
    ])];
    orchestrator.set_audit_policies(std::collections::HashSet::from([
        "P1".to_string(),
        "P2".to_string(),
    ]));
    let result = run(&orchestrator, &mut blocks, &mortality, &zero, 24);
    let audit = orchestrator.audit_periods.lock().unwrap();
    let mut liability_months = 0;
    for r in result.block_results[PID].iter().filter(|r| r.month >= 1) {
        let sum: f64 = ["P1", "P2"]
            .iter()
            .map(|p| audit[*p][r.month as usize - 1].reserves["statutory"])
            .sum();
        // A zero total is not inserted: under full preliminary term the
        // first year's CRVM reserve is zero.
        let block_total = r.total_reserves.get("statutory").copied().unwrap_or(0.0);
        assert!(
            (block_total - sum).abs() < 1e-9,
            "month {}: block {block_total} vs periods {sum}",
            r.month
        );
        let p = &audit["P1"][r.month as usize - 1];
        let d = p.par_wl.as_deref().unwrap();
        let deaths = p.bom_inforce * p.mortality_rate;
        if d.dividend_liability > 0.0 {
            liability_months += 1;
            assert!(
                (d.dividend_at_death / deaths - d.dividend_liability / p.eom_inforce).abs() < 1e-9,
                "month {}",
                r.month
            );
        }
    }
    // Year 1 pays the opening scale's expense component in every month.
    // Year 2's dividend is zero: its interest base, R_1, is zero under
    // full preliminary term, and these expenses are zero.
    assert_eq!(liability_months, 12, "the dividend liability is exercised");
}

/// T-209: a premium the premium-reduction deposit paid is a premium, but
/// not cash; cash dividends and deposits paid out leave the assets.
#[test]
fn the_deposit_paid_premium_is_not_cash() {
    let mortality = mortality();
    let zero = expenses(0.0, 0.0);
    let orchestrator = orchestrator(schedule(&mortality, zero.clone()));
    let mut opening = ParWlState::default();
    opening.premium_reduction.value = 5_000.0;
    let election = Election {
        premium_reduction: 1.0,
        ..Election::default()
    };
    let mut blocks = vec![block(vec![entry("P1", election, opening)])];
    let result = run(&orchestrator, &mut blocks, &mortality, &zero, 3);
    use actuarial_math::product::ProjectionItem as I;
    let cf = &result.block_results[PID].last().unwrap().cash_flows;
    let item = |i: I| cf.items.get(&i).copied().unwrap_or(0.0);
    assert!(
        item(I::PremiumFromFund) > 0.0,
        "the deposit paid the premium"
    );
    assert!(item(I::DepositPaid) > 0.0, "deposits leave with deaths");
    let want = cf.premiums_received
        - item(I::PremiumFromFund)
        - cf.death_claims_paid
        - cf.surrender_benefits_paid
        - cf.maturity_benefits_paid
        - cf.acquisition_expense
        - cf.maintenance_expense
        - item(I::DividendPaidCash)
        - item(I::DepositPaid);
    assert_eq!(cf.net_cash_flow.to_bits(), want.to_bits());
}

/// The T-207 sweep: asset seeding reads the account value, which par WL
/// does not carry, so its opening liabilities outside the reserve are
/// summed here: the deposits and the dividend earned so far, in force.
#[test]
fn par_wl_opening_liabilities_are_the_deposits_and_the_earned_dividend() {
    use actuarial_math::policy_month::dividend::DividendComponents;
    use actuarial_math::policy_month::par_wl::DividendYear;
    let mortality = mortality();
    let sched = Arc::new(schedule(&mortality, expenses(0.0, 0.0)));
    let mut state = ParWlState::default();
    state.accumulate.value = 100.0;
    state.premium_reduction.value = 50.0;
    state.year = Some(DividendYear {
        base: DividendComponents {
            interest: 0.0012,
            ..DividendComponents::default()
        },
        ..DividendYear::default()
    });
    let mut e = entry("P1", accumulate(), state);
    e.state.inforce = 0.8;
    // Policy month 31: 30 months completed, 6 of year 3.
    e.state.policy_month = 31;
    let schedules = HashMap::from([(PK.to_string(), sched)]);
    let got = crate::alm::par_wl_opening_liabilities(&schedules, std::slice::from_ref(&e));
    // (100 + 50) × 0.8 + 100,000 × 0.0012 × 6/12 × 0.8.
    assert!((got - (120.0 + 48.0)).abs() < 1e-9, "{got}");
    // Another product's entry adds nothing.
    let mut other = e.clone();
    other.contract = ContractState::None;
    assert_eq!(
        crate::alm::par_wl_opening_liabilities(&schedules, std::slice::from_ref(&other)),
        0.0
    );
}

fn generated(index: u32, months: u32) -> GeneratedScenario {
    GeneratedScenario {
        scenario_index: index,
        months: (0..=months)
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

/// REQ-502: each scenario starts from the inforce state and the opening
/// scale book, not from where the previous scenario left them. Two
/// identical scenarios across a year end give identical months.
#[test]
fn every_scenario_starts_from_the_same_state_and_book() {
    const MONTHS: u32 = 15;
    let mortality = mortality();
    let zero = expenses(0.0, 0.0);
    let orchestrator = orchestrator(schedule(&mortality, zero.clone()));
    let initial = vec![block(vec![entry(
        "P1",
        accumulate(),
        ParWlState::default(),
    )])];
    let mut fa = FlexibleAssumptions::new(&mortality, 0.04);
    fa.expenses = Some(&zero);
    let run = ScenarioRunner::run(
        &[generated(0, MONTHS), generated(1, MONTHS)],
        &ScenarioRunConfig {
            projection_months: MONTHS,
            seed_credited_rate: 0.04,
            projection_start_date: NaiveDate::from_ymd_opt(2025, 2, 1).unwrap(),
        },
        &initial,
        &orchestrator,
        &asset_models(),
        &strategies(),
        &HashMap::from([(PK.to_string(), fa)]),
        None,
        None,
    );
    let months = |i: usize| -> Vec<(u64, u64)> {
        run.scenario_results[i].1.block_results[PID]
            .iter()
            .map(|r| {
                (
                    r.total_account_value.to_bits(),
                    r.cash_flows.net_cash_flow.to_bits(),
                )
            })
            .collect()
    };
    assert_eq!(months(0), months(1));
    assert!(
        run.scenario_results[0].1.block_results[PID]
            .last()
            .unwrap()
            .total_account_value
            > 0.0,
        "year 1's dividend reached the deposit"
    );
}

// ── Whole-life policy loans (spec/policy-loans T-206, T-211) ──────────

const LOAN_RATE: f64 = 0.07;
const UTILIZATION: f64 = 0.2;

fn loan_terms() -> actuarial_math::policy_month::loan::LoanTerms {
    actuarial_math::policy_month::loan::LoanTerms::new(LOAN_RATE).unwrap()
}

fn loaned_orchestrator(schedule: ParWlReserveSchedule) -> AlmOrchestrator {
    let mut p = product();
    p.template.loan = Some(loan_terms());
    p.loan_utilization = UTILIZATION;
    let mut o = AlmOrchestrator::with_parallel_config(
        HashMap::from([(PK.to_string(), Arc::new(BlockProduct::ParWl(p)))]),
        AlmParallelConfig::sequential(),
    );
    o.par_wl_reserves.insert(PK.to_string(), Arc::new(schedule));
    o
}

fn loaned_entry(id: &str) -> PolicyStateEntry {
    let mut e = entry(id, accumulate(), ParWlState::default());
    e.contract = ContractState::ParWl {
        state: ParWlState::default(),
        election: accumulate(),
        loan: Some(crate::alm::PolicyLoan {
            terms: loan_terms(),
            loan: actuarial_math::policy_month::loan::Loan::default(),
        }),
    };
    e
}

/// T-206: 26 months of a loaned par WL policy in the block equal the
/// `Loaned` driver on its own with the inputs the block set, bit for
/// bit. New business: the GCV is zero in year 1, so the loan starts
/// once year 2's cash value and the accumulated dividend secure it.
#[test]
fn a_loaned_par_wl_block_is_the_loaned_driver() {
    use actuarial_math::policy_month::loan::{Loaned, LoanedInputs, LoanedState};
    const MONTHS: u32 = 26;
    let mortality = mortality();
    let zero = expenses(0.0, 0.0);
    let sched = schedule(&mortality, zero.clone());
    let cell = Arc::clone(&sched.cell);
    let mut orchestrator = loaned_orchestrator(sched);
    orchestrator.set_audit_policies(std::collections::HashSet::from(["P1".to_string()]));
    let mut blocks = vec![block(vec![loaned_entry("P1")])];
    run(&orchestrator, &mut blocks, &mortality, &zero, MONTHS);

    let (mut income, mut base) = (0.0, 0.0);
    for _ in 0..11 {
        income += EARNED * 1.0 / 12.0;
        base += 1.0 / 12.0;
    }
    let earned_year = income / base;
    let after = ParWlInputs {
        latest_scale: DividendScale {
            interest_rate: earned_year - INTEREST_SPREAD,
            expense_per_unit: 0.0,
        },
        deposit_rate_annual: earned_year - ACCUMULATION_SPREAD,
    };
    let before = ParWlInputs {
        latest_scale: DividendScale {
            interest_rate: OPENING.interest_rate,
            expense_per_unit: OPENING.expense_per_unit,
        },
        deposit_rate_annual: OPENING.deposit_rate,
    };
    let spec = product().spec_for(&cell, FACE, None, accumulate(), None);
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
            issue_year: Some(2025),
        },
        rates: Default::default(),
        contract: LoanedState::<ParWlState>::default(),
    };
    let premium = PremiumTerms {
        annual: PREMIUM,
        mode: 12,
    };
    let audit = orchestrator.audit_periods.lock().unwrap();
    let periods = &audit["P1"];
    for m in 1..=MONTHS {
        let inputs = if m <= 11 { before } else { after };
        let step = step_month(
            &wrapped,
            &mut state,
            &assumptions,
            premium,
            &LoanedInputs {
                contract: inputs,
                utilization: UTILIZATION,
            },
        )
        .unwrap()
        .unwrap();
        let p = &periods[(m - 1) as usize];
        let l = step.contract.1;
        assert_eq!(p.loan_balance.to_bits(), l.balance.to_bits(), "month {m}");
        assert_eq!(p.loan_advanced.to_bits(), l.advanced.to_bits(), "month {m}");
        assert_eq!(p.loan_interest.to_bits(), l.interest.to_bits(), "month {m}");
    }
    let e = &blocks[0].policies[0];
    let ContractState::ParWl {
        state: got, loan, ..
    } = &e.contract
    else {
        panic!("the par WL state survives the march");
    };
    assert_eq!(e.state.inforce.to_bits(), state.inforce.to_bits());
    assert_eq!(*got, state.contract.contract);
    assert_eq!(loan.unwrap().loan, state.contract.loan);
    assert!(loan.unwrap().loan.balance() > 0.0, "year 2 borrowed");
}

/// T-211 (REQ-601, O-10): the loan moves neither the reserve nor the
/// dividend. Par WL's dividend is non-direct-recognition, so the deposits
/// and every reserve part are the bare policy's, bit for bit; only cash
/// and the loan asset differ.
#[test]
fn a_loan_moves_neither_the_par_wl_reserve_nor_the_dividend() {
    const MONTHS: u32 = 30;
    let mortality = mortality();
    let zero = expenses(0.0, 0.0);
    let mut bare = vec![block(vec![entry(
        "P1",
        accumulate(),
        ParWlState::default(),
    )])];
    let bare_result = run(
        &orchestrator(schedule(&mortality, zero.clone())),
        &mut bare,
        &mortality,
        &zero,
        MONTHS,
    );
    let mut loaned = vec![block(vec![loaned_entry("P1")])];
    let loaned_result = run(
        &loaned_orchestrator(schedule(&mortality, zero.clone())),
        &mut loaned,
        &mortality,
        &zero,
        MONTHS,
    );
    let view = |r: &crate::alm::AlmRunResult| -> Vec<(u64, u64)> {
        r.block_results[PID]
            .iter()
            .map(|m| {
                (
                    m.total_reserves
                        .get("statutory")
                        .copied()
                        .unwrap_or(0.0)
                        .to_bits(),
                    m.total_account_value.to_bits(),
                )
            })
            .collect()
    };
    assert_eq!(view(&loaned_result), view(&bare_result));
    let ContractState::ParWl { state: a, .. } = &bare[0].policies[0].contract else {
        unreachable!()
    };
    let ContractState::ParWl { state: b, .. } = &loaned[0].policies[0].contract else {
        unreachable!()
    };
    assert_eq!(a, b, "the deposits and the dividend year");
    let last = loaned_result.block_results[PID].last().unwrap();
    assert!(last.total_policy_loans > 0.0);
}

/// REQ-501: each scenario starts from the inforce loan.
#[test]
fn every_scenario_starts_from_the_same_loan() {
    const MONTHS: u32 = 26;
    let mortality = mortality();
    let zero = expenses(0.0, 0.0);
    let orchestrator = loaned_orchestrator(schedule(&mortality, zero.clone()));
    let initial = vec![block(vec![loaned_entry("P1")])];
    let mut fa = FlexibleAssumptions::new(&mortality, 0.04);
    fa.expenses = Some(&zero);
    let run = ScenarioRunner::run(
        &[generated(0, MONTHS), generated(1, MONTHS)],
        &ScenarioRunConfig {
            projection_months: MONTHS,
            seed_credited_rate: 0.04,
            projection_start_date: NaiveDate::from_ymd_opt(2025, 2, 1).unwrap(),
        },
        &initial,
        &orchestrator,
        &asset_models(),
        &strategies(),
        &HashMap::from([(PK.to_string(), fa)]),
        None,
        None,
    );
    let loans = |i: usize| -> Vec<u64> {
        run.scenario_results[i].1.block_results[PID]
            .iter()
            .map(|r| r.total_policy_loans.to_bits())
            .collect()
    };
    assert_eq!(loans(0), loans(1));
    assert!(
        run.scenario_results[0].1.block_results[PID]
            .last()
            .unwrap()
            .total_policy_loans
            > 0.0
    );
    let ContractState::ParWl { loan, .. } = &initial[0].policies[0].contract else {
        unreachable!()
    };
    assert_eq!(
        loan.unwrap().loan.balance(),
        0.0,
        "the initial blocks are not marched"
    );
}
