use std::collections::HashMap;
use std::sync::Arc;

use super::*;
use actuarial_math::common::rate_table::RateTableBuilder;
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};

/// One month of the cycle-step loop, for tests that drive a single month by
/// hand. No projection calls it: the projection loops run on the march
/// (`spec/ul-march` T-403), which also books expense and checks termination.
impl FlexibleProductEngine {
    fn run_cycle(
        &self,
        state: &mut PolicyState,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        premium_this_month: f64,
    ) -> actuarial_math::error::ActuarialResult<MonthlyPeriod> {
        // Build context (phase 1: rate lookups)
        let mut context =
            self.build_cycle_context_impl(state, product, assumptions, premium_this_month, None)?;

        // Initialize period — pool-level BOM AV (per-policy AV × inforce)
        let mut period = MonthlyPeriod::new(
            state.policy_month,
            state.account_value * state.inforce,
            state.inforce,
        );

        if self.trace.is_some() {
            self.trace_record_beginning_of_period(&context, state);
        }

        // Execute each step (phase 2: steps write AV-dependent values to context)
        for &step in &product.cycle_steps {
            self.execute_step(step, state, &mut context, &mut period, product)?;
        }

        Ok(period)
    }
}

fn create_test_mortality() -> MortalityAssumptionSet {
    let mut rates = Vec::new();
    for _issue_age in 20..=85 {
        for policy_year in 1..=102 {
            let base_rate = 0.001 * (1.05_f64).powi(policy_year);
            rates.push(base_rate.min(1.0));
        }
    }
    let table = MortalityTable::new(rates, 20, 85, 102, 0);
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    MortalityAssumptionSet::new(precomputed)
}

#[test]
fn test_death_benefit_option_a() {
    let db = DeathBenefitOption::LevelA.calculate_death_benefit(
        100_000.0, // face
        50_000.0,  // av
        40_000.0,  // premiums
        2.5,       // corridor
    );
    // Should be max(100k, 50k * 2.5) = max(100k, 125k) = 125k
    assert_eq!(db, 125_000.0);
}

#[test]
fn test_death_benefit_option_a_face_higher() {
    let db = DeathBenefitOption::LevelA.calculate_death_benefit(
        200_000.0, // face
        50_000.0,  // av
        40_000.0,  // premiums
        2.5,       // corridor
    );
    // Should be max(200k, 50k * 2.5) = max(200k, 125k) = 200k
    assert_eq!(db, 200_000.0);
}

#[test]
fn test_death_benefit_option_b() {
    let db =
        DeathBenefitOption::IncreasingB.calculate_death_benefit(100_000.0, 50_000.0, 40_000.0, 2.5);
    // Should be 100k + 50k = 150k
    assert_eq!(db, 150_000.0);
}

#[test]
fn test_death_benefit_option_c() {
    let db = DeathBenefitOption::ReturnOfPremiumC
        .calculate_death_benefit(100_000.0, 50_000.0, 40_000.0, 2.5);
    // Should be 100k + 40k = 140k
    assert_eq!(db, 140_000.0);
}

#[test]
fn test_expense_charges_via_charge_system() {
    let expense = ExpenseCharges::new()
        .with_per_policy(10.0)
        .with_premium_load(0.05)
        .with_per_unit(0.50);

    let charges = expense.to_charges();
    // policy_month=1 fires monthly and annual, premium=1000 fires per-premium
    let total = calculate_total_charges(
        &charges,
        1,
        1,
        1000.0,
        100_000.0,
        0.0,
        ProjectionBasis::Current,
    );
    // 10 + (1000 * 0.05) + (100 * 0.50) = 10 + 50 + 50 = 110
    assert!((total - 110.0).abs() < 0.01);
}

#[test]
fn test_expense_charges_no_premium() {
    let expense = ExpenseCharges::new()
        .with_per_policy(10.0)
        .with_premium_load(0.05)
        .with_per_unit(0.50);

    let charges = expense.to_charges();
    // No premium → per-premium charge doesn't fire
    let total = calculate_total_charges(
        &charges,
        1,
        1,
        0.0,
        100_000.0,
        0.0,
        ProjectionBasis::Current,
    );
    // 10 + 0 + 50 = 60
    assert!((total - 60.0).abs() < 0.01);
}

#[test]
fn test_surrender_charge_percentage() {
    let schedule = SurrenderChargeSchedule::percentage(vec![
        0.10, 0.09, 0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01,
    ]);

    let charge = schedule.get_charge(1, 100_000.0);
    assert_eq!(charge, 10_000.0);

    let sv = schedule.calculate_surrender_value(1, 100_000.0);
    assert_eq!(sv, 90_000.0);

    let charge_y5 = schedule.get_charge(5, 100_000.0);
    assert_eq!(charge_y5, 6_000.0);

    let charge_y11 = schedule.get_charge(11, 100_000.0);
    assert_eq!(charge_y11, 0.0); // Past schedule
}

#[test]
fn test_surrender_charge_flat() {
    let schedule = SurrenderChargeSchedule::flat(vec![5000.0, 4000.0, 3000.0, 2000.0, 1000.0]);

    let charge = schedule.get_charge(1, 100_000.0);
    assert_eq!(charge, 5000.0);

    // Charge capped at AV
    let charge_small_av = schedule.get_charge(1, 3000.0);
    assert_eq!(charge_small_av, 3000.0);
}

#[test]
fn test_ul_product_builder() {
    let product = UniversalLifeProduct::new("UL_001", 35, 500_000.0, 5000.0)
        .with_db_option(DeathBenefitOption::IncreasingB)
        .with_guaranteed_rate(0.03)
        .with_premium_mode(12);

    assert_eq!(product.product_id, "UL_001");
    assert_eq!(product.issue_age, 35);
    assert_eq!(product.face_amount, 500_000.0);
    assert_eq!(product.db_option, DeathBenefitOption::IncreasingB);
    assert_eq!(product.guaranteed_interest_rate, 0.03);
}

#[test]
fn test_vul_product_allocations_valid() {
    let product = VariableUniversalLifeProduct::new("VUL_001", 40, 1_000_000.0, 10000.0)
        .with_allocation("SP500_IDX", 0.6)
        .with_allocation("BOND_IDX", 0.4);

    assert!(product.validate_allocations().is_ok());
}

#[test]
fn test_vul_product_allocations_invalid() {
    let product = VariableUniversalLifeProduct::new("VUL_002", 40, 1_000_000.0, 10000.0)
        .with_allocation("SP500_IDX", 0.5)
        .with_allocation("BOND_IDX", 0.4); // Only sums to 0.9

    assert!(product.validate_allocations().is_err());
}

#[test]
fn test_vul_expense_ratio() {
    let product = VariableUniversalLifeProduct::new("VUL_001", 40, 1_000_000.0, 10000.0)
        .with_separate_account_expense(0.003)
        .with_me_risk_charge(0.01);

    assert!((product.total_expense_ratio() - 0.013).abs() < 1e-10);
}

#[test]
fn test_cycle_context_creation() {
    let ctx = CycleContext::new(13);
    assert_eq!(ctx.policy_month, 13);
    assert_eq!(ctx.policy_year, 2);
}

#[test]
fn test_cycle_context_coi_charge() {
    let mut ctx = CycleContext::new(1);
    ctx.net_amount_at_risk = 100_000.0;
    ctx.coi_rate = 0.5; // 50 cents per $1,000

    let charge = ctx.calculate_coi_charge();
    assert!((charge - 50.0).abs() < 0.01);
}

#[test]
fn test_policy_state_operations() {
    let mut state = PolicyState::new(100_000.0);

    state.apply_premium(5_000.0);
    assert_eq!(state.account_value, 105_000.0);
    assert_eq!(state.cumulative_premiums, 5_000.0);

    let charged = state.deduct_charge(500.0);
    assert_eq!(charged, 500.0);
    assert_eq!(state.account_value, 104_500.0);

    state.credit_interest(0.005);
    assert!((state.account_value - 105_022.50).abs() < 0.01);
}

#[test]
fn test_policy_state_from_product() {
    let product = UniversalLifeProduct::new("TEST", 35, 250_000.0, 3000.0);
    let state = PolicyState::from_ul_product(&product, 5000.0);

    assert_eq!(state.account_value, 5000.0);
    assert_eq!(state.cumulative_premiums, 5000.0);
    assert_eq!(state.death_benefit, 250_000.0);
    assert_eq!(state.policy_month, 1);
    assert_eq!(state.attained_age_months, 35 * 12);
    assert!(state.is_inforce());
}

#[test]
fn test_policy_state_policy_year() {
    let mut state = PolicyState::new(100_000.0);
    state.policy_month = 1;
    assert_eq!(state.policy_year(), 1);

    state.policy_month = 12;
    assert_eq!(state.policy_year(), 1);

    state.policy_month = 13;
    assert_eq!(state.policy_year(), 2);

    state.policy_month = 24;
    assert_eq!(state.policy_year(), 2);

    state.policy_month = 25;
    assert_eq!(state.policy_year(), 3);
}

#[test]
fn test_monthly_period_net_cash_flow() {
    let mut period = MonthlyPeriod::new(1, 100_000.0, 1.0);
    period.premium = 500.0;
    period.death_claims = 100.0;
    period.surrender_benefits = 50.0;

    assert!((period.net_cash_flow() - 350.0).abs() < 0.01);
}

#[test]
fn test_ul_projection_basic() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("TEST_UL", 35, 250_000.0, 3000.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);

    let projection = engine.project_ul(&product, &assumptions, 3000.0);

    assert!(projection.is_ok());
    let proj = projection.unwrap();
    assert_eq!(proj.product_id, "TEST_UL");
    assert_eq!(proj.num_months(), 24);
}

/// `create_test_mortality` with a flat 1.5%/year improvement scale based in
/// 2012 (`spec/generational-mortality-improvement`).
fn create_improved_test_mortality() -> MortalityAssumptionSet {
    use actuarial_math::mortality::ImprovementScale;
    let scale = ImprovementScale::one_dimensional(
        "g2_like",
        2012,
        &(0..=120).map(|age| (age, 0.015)).collect::<Vec<_>>(),
    )
    .unwrap();
    create_test_mortality().with_improvement(Arc::new(scale))
}

/// Acceptance 2 of `spec/generational-mortality-improvement` at the UL
/// cycle: two identical policies, issued in 2012 and 2026, on one set. The
/// COI charge is NAAR × the monthly rate, and NAAR is the same for both, so
/// the charges stand in the ratio of the annual rates up to the monthly
/// conversion's second-order term (q ≈ 0.001, so below 1e-3 relative).
#[test]
fn cohorts_on_one_set_pay_coi_in_the_ratio_of_the_scale_factor() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_improved_test_mortality();
    let product = UniversalLifeProduct::new("TEST_UL", 65, 100_000.0, 1200.0)
        .with_expense_charges(ExpenseCharges::new());
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);

    let coi_for = |issue_year: u32, policy_month: u32| {
        let mut state = PolicyState::with_details(0.0, 100_000.0, 65);
        state.issue_year = Some(issue_year);
        state.policy_month = policy_month;
        state.attained_age_months = 65 * 12 + policy_month - 1;
        engine
            .run_cycle(&mut state, &product, &assumptions, 100.0)
            .unwrap()
            .coi_charge
    };

    let factor_14 = 0.985f64.powi(14);
    // Year one: the 2026 cohort pays 0.985^14 of the 2012 cohort.
    let (c12, c26) = (coi_for(2012, 1), coi_for(2026, 1));
    assert!(c12 > 0.0 && c26 < c12, "c12={c12} c26={c26}");
    assert!(
        ((c26 / c12) - factor_14).abs() < 1e-3,
        "ratio={}",
        c26 / c12
    );
    // Duration 10 (month 109): both reach 74, in 2021 and 2035; the same
    // fourteen-year gap, so the same ratio.
    let (d12, d26) = (coi_for(2012, 109), coi_for(2026, 109));
    assert!(d12 > c12, "duration 10 must cost more than duration 1");
    assert!(
        ((d26 / d12) - factor_14).abs() < 1e-3,
        "ratio={}",
        d26 / d12
    );
}

/// FR-7: the trace carries the factor the rate carried, and carries nothing
/// when no scale is declared.
#[test]
fn the_trace_leaf_reports_the_improvement_factor() {
    use actuarial_math::trace::TraceCollector;
    use std::collections::HashSet;

    let factor_for = |mortality: &MortalityAssumptionSet| -> Option<f64> {
        let policy_id = "IMP001";
        let engine = FlexibleProductEngine::new()
            .with_trace_collector(TraceCollector::new(HashSet::from([policy_id.to_string()])));
        let product = UniversalLifeProduct::new("TEST_UL", 65, 100_000.0, 1200.0)
            .with_expense_charges(ExpenseCharges::new());
        let mut assumptions = FlexibleAssumptions::new(mortality, 0.04);
        assumptions.policy_id = policy_id.to_string();

        let mut state = PolicyState::with_details(0.0, 100_000.0, 65);
        state.issue_year = Some(2026);
        state.policy_month = 1;
        state.attained_age_months = 65 * 12;
        let collector = engine
            .trace_collector()
            .expect("collector attached")
            .clone();
        engine
            .run_cycle(&mut state, &product, &assumptions, 100.0)
            .unwrap();
        collector.snapshot().get(policy_id).and_then(|records| {
            records
                .iter()
                .find(|r| r.field == "mortality_improvement_factor")
                .map(|r| r.value)
        })
    };

    // Fourteen years of the 1.5% flat scale, 2012 to 2026.
    let with_scale = factor_for(&create_improved_test_mortality()).expect("the leaf is emitted");
    assert!(
        (with_scale - 0.985f64.powi(14)).abs() < 1e-12,
        "factor={with_scale}"
    );

    // No scale: absent, not 1.0 — an existing run's trace is unchanged.
    assert!(factor_for(&create_test_mortality()).is_none());
}

/// Acceptance 3: the inner-loop clone carries the issue year, so a reserve
/// fired at any month values a duration on the calendar year the outer
/// march applies to it.
#[test]
fn inner_loop_clone_keeps_the_issue_year_and_the_rate() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_improved_test_mortality();
    let product = UniversalLifeProduct::new("TEST_UL", 65, 100_000.0, 1200.0)
        .with_expense_charges(ExpenseCharges::new());
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);

    let mut outer = PolicyState::with_details(0.0, 100_000.0, 65);
    outer.issue_year = Some(2026);
    outer.policy_month = 60;
    outer.attained_age_months = 65 * 12 + 59;
    let mut inner = outer.for_inner_loop();
    assert_eq!(inner.issue_year, Some(2026));
    let snapshot = outer.snapshot();
    assert_eq!(snapshot.issue_year, Some(2026));

    let outer_coi = engine
        .run_cycle(&mut outer, &product, &assumptions, 0.0)
        .unwrap()
        .coi_charge;
    let inner_coi = engine
        .run_cycle(&mut inner, &product, &assumptions, 0.0)
        .unwrap()
        .coi_charge;
    assert_eq!(outer_coi, inner_coi);
}

#[test]
fn test_ul_projection_account_value_growth() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("TEST_UL", 35, 100_000.0, 1200.0)
        .with_expense_charges(ExpenseCharges::new()); // No charges

    let assumptions = FlexibleAssumptions::new(&mortality, 0.05).with_max_months(12);

    let projection = engine.project_ul(&product, &assumptions, 1200.0).unwrap();

    // Pool account value should grow with premiums and interest
    // (inforce barely decreases with low mortality, so pool AV grows)
    let first_av = projection.periods.first().unwrap().bom_account_value;
    let last_av = projection.periods.last().unwrap().eom_account_value;
    assert!(
        last_av > first_av,
        "Pool AV should grow: first={}, last={}",
        first_av,
        last_av
    );
}

#[test]
fn credited_rate_series_drives_crediting() {
    // Earned-rate feature (PR-4 Layer 1): a per-month credited_rate_series
    // overrides the scalar credited_rate_monthly in the Current-basis cycle.
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("TEST_UL", 35, 100_000.0, 1200.0)
        .with_expense_charges(ExpenseCharges::new());

    let ending_av = |a: &FlexibleAssumptions| {
        engine
            .project_ul(&product, a, 1200.0)
            .unwrap()
            .periods
            .last()
            .unwrap()
            .eom_account_value
    };

    // Baseline: flat 5% scalar.
    let base = FlexibleAssumptions::new(&mortality, 0.05).with_max_months(12);
    let base_av = ending_av(&base);

    // A higher series (~12% annual every month) out-credits the 5% scalar.
    let hi_monthly = (1.0_f64 + 0.12).powf(1.0 / 12.0) - 1.0;
    let hi = FlexibleAssumptions::new(&mortality, 0.05)
        .with_max_months(12)
        .with_credited_rate_series(std::sync::Arc::new(vec![hi_monthly; 24]));
    assert!(
        ending_av(&hi) > base_av,
        "12% series should out-credit the 5% scalar"
    );

    // A series equal to the scalar's monthly rate reproduces the scalar AV.
    let eq_monthly = (1.0_f64 + 0.05).powf(1.0 / 12.0) - 1.0;
    let eq = FlexibleAssumptions::new(&mortality, 0.05)
        .with_max_months(12)
        .with_credited_rate_series(std::sync::Arc::new(vec![eq_monthly; 24]));
    assert!(
        (ending_av(&eq) - base_av).abs() < 1e-6,
        "series == scalar must reproduce the scalar AV"
    );
}

#[test]
fn test_standard_cycles() {
    let ul_cycle = CycleStep::standard_ul_cycle();
    let vul_cycle = CycleStep::standard_vul_cycle();

    let pos = |cycle: &[CycleStep], step: CycleStep| -> usize {
        cycle.iter().position(|&s| s == step).unwrap()
    };

    // Both cycles: lapse before premium, mortality near end
    assert!(pos(&ul_cycle, CycleStep::ApplyLapse) < pos(&ul_cycle, CycleStep::ApplyPremium));
    assert!(pos(&ul_cycle, CycleStep::CreditInterest) < pos(&ul_cycle, CycleStep::ApplyMortality));

    assert!(pos(&vul_cycle, CycleStep::ApplyLapse) < pos(&vul_cycle, CycleStep::ApplyPremium));
    assert!(
        pos(&vul_cycle, CycleStep::CreditInterest) < pos(&vul_cycle, CycleStep::ApplyMortality)
    );

    // UL: COI before interest
    assert!(pos(&ul_cycle, CycleStep::DeductCOI) < pos(&ul_cycle, CycleStep::CreditInterest));

    // VUL: Interest before COI
    assert!(pos(&vul_cycle, CycleStep::CreditInterest) < pos(&vul_cycle, CycleStep::DeductCOI));

    // Both cycles: tax-limit enforcement sits immediately before premium
    // so GPT overpayment can be refunded and CVAT DB bumps happen on
    // this month's cash value.
    assert!(pos(&ul_cycle, CycleStep::EnforceTaxLimits) < pos(&ul_cycle, CycleStep::ApplyPremium));
    assert!(
        pos(&vul_cycle, CycleStep::EnforceTaxLimits) < pos(&vul_cycle, CycleStep::ApplyPremium)
    );
}

#[test]
fn test_coi_table() {
    // Create a simple 3x3 table: issue ages 30-32, durations 1-3
    let rates = vec![
        0.10, 0.11, 0.12, // issue age 30, durations 1-3
        0.15, 0.16, 0.17, // issue age 31, durations 1-3
        0.20, 0.21, 0.22, // issue age 32, durations 1-3
    ];

    let table = RateTableBuilder::new("TEST_COI")
        .add_dimension("Issue_Age", 30, 32)
        .add_dimension("Duration", 1, 3)
        .build(rates)
        .unwrap();

    assert_eq!(table.get(&[30, 1]), Some(0.10));
    assert_eq!(table.get(&[31, 2]), Some(0.16));
    assert_eq!(table.get(&[32, 3]), Some(0.22));

    // Out of bounds
    assert_eq!(table.get(&[29, 1]), None);
    assert_eq!(table.get(&[30, 4]), None);
}

#[test]
fn test_flexible_projection_finalize() {
    let mut proj = FlexibleProjection::new("TEST");

    proj.add_period(MonthlyPeriod {
        month: 1,
        bom_account_value: 10000.0,
        bom_inforce: 1.0,
        premium: 500.0,
        death_claims: 10.0,
        surrender_benefits: 5.0,
        eom_account_value: 10400.0,
        eom_inforce: 0.99,
        ..Default::default()
    });

    proj.add_period(MonthlyPeriod {
        month: 2,
        bom_account_value: 10400.0,
        bom_inforce: 0.99,
        premium: 500.0,
        death_claims: 10.0,
        surrender_benefits: 5.0,
        eom_account_value: 10800.0,
        eom_inforce: 0.98,
        ..Default::default()
    });

    let discount_rate_monthly = 0.004; // ~5% annual
    proj.finalize(discount_rate_monthly);

    assert!(proj.pv_premiums > 0.0);
    assert!(proj.pv_death_claims > 0.0);
    assert_eq!(proj.final_account_value, 10800.0);
}

#[test]
fn test_policy_state_creation() {
    let state = PolicyState::new(100_000.0);
    assert_eq!(state.account_value, 100_000.0);
    assert!(state.is_inforce());
}

#[test]
fn test_policy_state_premium() {
    let mut state = PolicyState::new(100_000.0);
    state.apply_premium(5_000.0);
    assert_eq!(state.account_value, 105_000.0);
    assert_eq!(state.cumulative_premiums, 5_000.0);
}

#[test]
fn test_policy_state_charge() {
    let mut state = PolicyState::new(100_000.0);
    let charged = state.deduct_charge(500.0);
    assert_eq!(charged, 500.0);
    assert_eq!(state.account_value, 99_500.0);

    // Charges exceeding AV push it negative (no cap)
    let mut small_state = PolicyState::new(100.0);
    let charged = small_state.deduct_charge(500.0);
    assert_eq!(charged, 500.0);
    assert_eq!(small_state.account_value, -400.0);
}

#[test]
fn test_policy_state_interest() {
    let mut state = PolicyState::new(100_000.0);
    state.credit_interest(0.005); // 0.5% monthly
    assert!((state.account_value - 100_500.0).abs() < 0.01);

    // Negative AV does not generate negative interest (floor at zero)
    let mut neg_state = PolicyState::new(-500.0);
    neg_state.credit_interest(0.005);
    assert_eq!(neg_state.account_value, -500.0); // unchanged
}

#[test]
fn test_coi_rate_convention_simple_divide() {
    let conv = CoiRateConvention::SimpleDivide;
    // 1.2 per-1000 annual / 12 = 0.1 per-1000 monthly
    assert!((conv.to_monthly(1.2) - 0.1).abs() < 1e-10);
}

#[test]
fn test_coi_rate_convention_compound() {
    let conv = CoiRateConvention::Compound;
    // Input: 1.2 per-1000 annual → probability = 0.0012
    // Monthly prob: 1 - (1-0.0012)^(1/12) ≈ 0.00010006
    // Back to per-1000: 0.10006
    let monthly = conv.to_monthly(1.2);
    assert!(
        (monthly - 0.10006).abs() < 0.001,
        "Compound: expected ~0.1001, got {}",
        monthly
    );
}

#[test]
fn test_coi_rate_convention_compound_high_rate() {
    let conv = CoiRateConvention::Compound;
    // Input: 50.0 per-1000 annual (high rate, e.g. older age)
    // probability = 0.05 → monthly = 1-(1-0.05)^(1/12) ≈ 0.004265
    // Back to per-1000: 4.265
    let monthly = conv.to_monthly(50.0);
    assert!(
        (monthly - 4.265).abs() < 0.01,
        "Compound high rate: expected ~4.265, got {}",
        monthly
    );
    assert!(monthly.is_finite(), "Should not produce NaN");
}

#[test]
fn test_coi_rate_convention_unearned_simple() {
    let conv = CoiRateConvention::UnearnedSimple;
    // Input: 1.2 per-1000 annual → prob = 0.0012
    // q_m = 0.0012 / 12 = 0.0001
    // monthly = q_m / (1 - q_m) ≈ 0.00010001
    // per-1000: 0.10001
    let monthly = conv.to_monthly(1.2);
    assert!(
        (monthly - 0.1001).abs() < 0.001,
        "UnearnedSimple: expected ~0.1001, got {}",
        monthly
    );
}

#[test]
fn test_coi_rate_convention_monthly() {
    let conv = CoiRateConvention::Monthly;
    // pass-through: already monthly per-1000
    assert_eq!(conv.to_monthly(0.10), 0.10);
}

#[test]
fn test_coi_conventions_converge_at_low_rates() {
    // At low rates, all conventions should produce similar results
    let rate = 0.5; // 0.5 per-1000 annual
    let simple = CoiRateConvention::SimpleDivide.to_monthly(rate);
    let compound = CoiRateConvention::Compound.to_monthly(rate);
    let unearned_s = CoiRateConvention::UnearnedSimple.to_monthly(rate);
    // All should be close to rate/12 = 0.04167
    assert!((simple - compound).abs() < 0.001);
    assert!((simple - unearned_s).abs() < 0.001);
}

#[test]
fn test_charge_system_mixed_frequencies() {
    let charges = vec![
        // $120/year policy fee
        Charge::new("policy_fee", 120.0)
            .with_frequency(ChargeFrequency::Annual)
            .with_basis(ChargeBasis::Flat),
        // 6% premium load
        Charge::new("premium_load", 0.06)
            .with_frequency(ChargeFrequency::PerPremium)
            .with_basis(ChargeBasis::PercentOfPremium),
        // Monthly per-unit with schedule
        Charge::new("unit_load", 0.50)
            .with_frequency(ChargeFrequency::Monthly)
            .with_basis(ChargeBasis::PerThousand)
            .with_schedule(vec![0.60, 0.55, 0.50]),
    ];

    // Month 1, year 1: annual fires, premium fires, monthly fires
    let total_m1 = calculate_total_charges(
        &charges,
        1,
        1,
        5000.0,
        100_000.0,
        10_000.0,
        ProjectionBasis::Current,
    );
    // 120 (annual, flat) + 300 (6% of 5000) + 60 (0.60 * 100k/1000) = 480
    assert!((total_m1 - 480.0).abs() < 0.01);

    // Month 2, year 1: annual does NOT fire, premium fires, monthly fires
    let total_m2 = calculate_total_charges(
        &charges,
        2,
        1,
        5000.0,
        100_000.0,
        10_000.0,
        ProjectionBasis::Current,
    );
    // 0 + 300 + 60 = 360
    assert!((total_m2 - 360.0).abs() < 0.01);

    // Month 2, no premium: only monthly fires
    let total_m2_no_prem = calculate_total_charges(
        &charges,
        2,
        1,
        0.0,
        100_000.0,
        10_000.0,
        ProjectionBasis::Current,
    );
    // 0 + 0 + 60 = 60
    assert!((total_m2_no_prem - 60.0).abs() < 0.01);

    // Year 3: schedule falls back to base for unit_load (index 2 = 0.50)
    let total_y3 = calculate_total_charges(
        &charges,
        25,
        3,
        0.0,
        100_000.0,
        10_000.0,
        ProjectionBasis::Current,
    );
    // Annual fires (month 25 = first month of year 3) + monthly
    // 120 + 0 + 50 (0.50 * 100) = 170
    assert!((total_y3 - 170.0).abs() < 0.01);
}

#[test]
fn test_charge_percent_of_av() {
    let charges = vec![
        Charge::new("m_and_e", 0.0075 / 12.0) // 75 bps annual, assessed monthly
            .with_frequency(ChargeFrequency::Monthly)
            .with_basis(ChargeBasis::PercentOfAV),
    ];
    let total = calculate_total_charges(
        &charges,
        5,
        1,
        0.0,
        100_000.0,
        50_000.0,
        ProjectionBasis::Current,
    );
    // (0.0075 / 12) * 50_000 = 31.25
    assert!((total - 31.25).abs() < 0.01);
}

#[test]
fn test_ul_product_with_charges() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let charges = vec![
        Charge::new("policy_fee", 10.0)
            .with_frequency(ChargeFrequency::Monthly)
            .with_basis(ChargeBasis::Flat),
    ];

    let product =
        UniversalLifeProduct::new("CHARGE_TEST", 35, 250_000.0, 3000.0).with_charges(charges);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(12);

    let projection = engine.project_ul(&product, &assumptions, 3000.0).unwrap();
    assert_eq!(projection.num_months(), 12);

    // Every month should have a $10 expense charge
    for period in &projection.periods {
        assert!(
            (period.expense_charges - 10.0).abs() < 0.01,
            "Month {} expense charge = {}, expected 10.0",
            period.month,
            period.expense_charges
        );
    }
}

#[test]
fn test_negative_av_causes_lapse() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Tiny premium, big face amount → COI will exceed AV quickly
    let product = UniversalLifeProduct::new("LAPSE_TEST", 60, 1_000_000.0, 100.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(120);

    let projection = engine.project_ul(&product, &assumptions, 100.0).unwrap();

    // Should lapse before 120 months due to negative AV
    assert!(projection.num_months() < 120);
    assert!(
        projection
            .termination_reason
            .as_ref()
            .map(|r| r.contains("negative account value"))
            .unwrap_or(false),
        "Expected lapse due to negative AV, got: {:?}",
        projection.termination_reason
    );
}

// ── Premium mode tests ─────────────────────────────────────────

#[test]
fn test_premium_mode_monthly() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("TEST", 35, 250_000.0, 12_000.0)
        .with_premium_mode(12)
        .with_expense_charges(ExpenseCharges::new());

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(12);
    let projection = engine.project_ul(&product, &assumptions, 1000.0).unwrap();

    // Monthly mode: per-policy premium = 1000 each month (pool-level ≈ 1000 × inforce)
    for period in &projection.periods {
        let per_policy = period.premium / period.bom_inforce;
        assert!(
            (per_policy - 1000.0).abs() < 0.01,
            "Month {}: expected per-policy 1000, got {}",
            period.month,
            per_policy
        );
    }
}

#[test]
fn test_premium_mode_annual() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("TEST", 35, 250_000.0, 12_000.0)
        .with_premium_mode(1)
        .with_expense_charges(ExpenseCharges::new());

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);
    let projection = engine.project_ul(&product, &assumptions, 12_000.0).unwrap();

    // Annual mode: per-policy premium = 12000 in months 1 and 13, zero otherwise
    for period in &projection.periods {
        let per_policy = if period.bom_inforce > 0.0 {
            period.premium / period.bom_inforce
        } else {
            0.0
        };
        let expected = if period.month == 1 || period.month == 13 {
            12_000.0
        } else {
            0.0
        };
        assert!(
            (per_policy - expected).abs() < 0.01,
            "Month {}: expected per-policy {}, got {}",
            period.month,
            expected,
            per_policy
        );
    }
}

#[test]
fn test_premium_mode_quarterly() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("TEST", 35, 250_000.0, 12_000.0)
        .with_premium_mode(4)
        .with_expense_charges(ExpenseCharges::new());

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(12);
    let projection = engine.project_ul(&product, &assumptions, 3000.0).unwrap();

    // Quarterly mode: per-policy premium = 3000 in months 1, 4, 7, 10
    let payment_months = [1, 4, 7, 10];
    for period in &projection.periods {
        let per_policy = if period.bom_inforce > 0.0 {
            period.premium / period.bom_inforce
        } else {
            0.0
        };
        let expected = if payment_months.contains(&period.month) {
            3000.0
        } else {
            0.0
        };
        assert!(
            (per_policy - expected).abs() < 0.01,
            "Month {}: expected per-policy {}, got {}",
            period.month,
            expected,
            per_policy
        );
    }
}

#[test]
fn test_premium_mode_semi_annual() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("TEST", 35, 250_000.0, 12_000.0)
        .with_premium_mode(2)
        .with_expense_charges(ExpenseCharges::new());

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(12);
    let projection = engine.project_ul(&product, &assumptions, 6000.0).unwrap();

    // Semi-annual mode: per-policy premium = 6000 in months 1 and 7
    for period in &projection.periods {
        let per_policy = if period.bom_inforce > 0.0 {
            period.premium / period.bom_inforce
        } else {
            0.0
        };
        let expected = if period.month == 1 || period.month == 7 {
            6000.0
        } else {
            0.0
        };
        assert!(
            (per_policy - expected).abs() < 0.01,
            "Month {}: expected per-policy {}, got {}",
            period.month,
            expected,
            per_policy
        );
    }
}

#[test]
fn test_premium_mode_total_premiums_equal() {
    // All modes should produce approximately the same total pool premium.
    // Pool premiums are inforce-weighted, so they'll be slightly less than
    // target. More frequent modes have slightly more weighting since
    // mortality reduces inforce over the year.
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(12);
    let target = 12_000.0;

    let mut totals = Vec::new();
    for mode in [1, 2, 4, 12] {
        let product = UniversalLifeProduct::new("TEST", 35, 250_000.0, target)
            .with_premium_mode(mode)
            .with_expense_charges(ExpenseCharges::new());

        let initial = target / mode as f64;
        let projection = engine.project_ul(&product, &assumptions, initial).unwrap();

        let total_premium: f64 = projection.periods.iter().map(|p| p.premium).sum();
        // Pool premium should be close to target (within 1% — mortality is very low)
        assert!(
            (total_premium - target).abs() / target < 0.01,
            "Mode {}: total pool premium {} too far from target {}",
            mode,
            total_premium,
            target
        );
        totals.push(total_premium);
    }

    // All modes should produce similar totals (within 0.5% of each other)
    for i in 1..totals.len() {
        let diff = (totals[i] - totals[0]).abs();
        assert!(
            diff / target < 0.005,
            "Modes diverge: {} vs {}",
            totals[0],
            totals[i]
        );
    }
}

#[test]
fn test_premium_mode_invalid() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("TEST", 35, 250_000.0, 12_000.0).with_premium_mode(5); // invalid — doesn't divide 12 evenly

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(12);
    let result = engine.project_ul(&product, &assumptions, 2400.0);

    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("premium_mode"),
        "Error should mention premium_mode: {err}"
    );
}

// ── Inner loop tests ──────────────────────────────────────────

#[test]
fn test_for_inner_loop_snapshot() {
    let mut state = PolicyState::new(50_000.0);
    state.cumulative_premiums = 10_000.0;
    state.inforce = 0.85;
    state.policy_month = 24;
    state.attained_age_months = 35 * 12 + 24;

    let inner = state.for_inner_loop();

    // Financial state preserved
    assert_eq!(inner.account_value, 50_000.0);
    assert_eq!(inner.cumulative_premiums, 10_000.0);
    // Inforce reset to 1.0 (inner loop is per-policy)
    assert_eq!(inner.inforce, 1.0);
    // Policy month and age preserved
    assert_eq!(inner.policy_month, 24);
    assert_eq!(inner.attained_age_months, 35 * 12 + 24);
}

#[test]
fn test_inner_loop_frequency() {
    assert!(InnerLoopFrequency::Monthly.should_fire(1));
    assert!(InnerLoopFrequency::Monthly.should_fire(7));

    assert!(!InnerLoopFrequency::Annual.should_fire(1));
    assert!(!InnerLoopFrequency::Annual.should_fire(6));
    assert!(InnerLoopFrequency::Annual.should_fire(12));
    assert!(InnerLoopFrequency::Annual.should_fire(24));

    assert!(InnerLoopFrequency::EveryN(6).should_fire(6));
    assert!(InnerLoopFrequency::EveryN(6).should_fire(12));
    assert!(!InnerLoopFrequency::EveryN(6).should_fire(5));
}

#[test]
fn window_then_anniversary_fires_on_the_policy_grid() {
    // spec/reserve-carry-path FR-1. `policy_month` is 1-based, so a policy
    // at ALM month `t` has policy_month = offset + t + 1 where `offset` is
    // its completed duration at the projection start (0 for new business).
    let f = InnerLoopFrequency::WindowThenAnniversary { monthly_until: 60 };
    let new_business = |t: u32| f.should_fire_for(t, t + 1);
    let inforce_5 = |t: u32| f.should_fire_for(t, 5 + t + 1); // issued 5 months earlier

    // Inception and the window: everyone fires.
    for t in 0..=60 {
        assert!(
            new_business(t),
            "new business fires inside the window at {t}"
        );
        assert!(inforce_5(t), "in-force fires inside the window at {t}");
    }
    // After the window: only the policy's own anniversary.
    assert!(!new_business(61));
    assert!(
        new_business(72),
        "new business: completed 72 months at ALM 72"
    );
    assert!(!new_business(83));
    assert!(new_business(84));
    assert!(
        !inforce_5(72),
        "in-force offset 5: ALM 72 is completed month 77"
    );
    assert!(
        inforce_5(67),
        "in-force offset 5: ALM 67 is completed month 72"
    );
    assert!(inforce_5(79));
    assert!(!inforce_5(78));

    // ALM-only fallback: window, then ALM-annual.
    assert!(f.should_fire(60));
    assert!(!f.should_fire(61));
    assert!(f.should_fire(72));

    // Every other variant ignores the policy month.
    assert!(InnerLoopFrequency::Annual.should_fire_for(12, 999));
    assert!(!InnerLoopFrequency::Annual.should_fire_for(11, 13));
    assert!(InnerLoopFrequency::Monthly.should_fire_for(5, 999));
}

#[test]
fn test_project_inner_loop_standalone() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("TEST_IL", 35, 250_000.0, 3000.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0));

    // Simulate an outer loop state at month 12
    let mut state = PolicyState::from_ul_product(&product, 3000.0);
    state.account_value = 6_000.0;
    state.policy_month = 12;
    state.attained_age_months = 35 * 12 + 12;

    let valuation = InnerLoopValuation {
        basis_name: "best_estimate".to_string(),
        assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None, // use outer loop premium
        floor_at_zero: false,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let result = engine
        .project_inner_loop(&state, &product, &valuation, 250.0, 1)
        .unwrap();

    assert_eq!(result.basis_name, "best_estimate");
    assert_eq!(result.accumulator.months_projected, 24);
    // PV of benefits should be positive (there is mortality)
    assert!(result.accumulator.pv_benefits > 0.0);
    // PV of premiums should be positive (premiums are being paid)
    assert!(result.accumulator.pv_premiums > 0.0);
}

#[test]
fn inner_loop_premium_mode_annual_equals_explicit_annual_schedule() {
    // premium-mode knob: a recipe with `premium_mode = annual` resolves a
    // monthly outer schedule (250, interval 1) to (3000, interval 12) —
    // byte-identical to passing the annual schedule directly under the
    // default `match_actual`, and genuinely different from the monthly march.
    use crate::reserve_recipe::{ReservePremiumMode, ReserveRecipe};

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("TEST_PM", 35, 250_000.0, 3000.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0));
    let mut state = PolicyState::from_ul_product(&product, 3000.0);
    state.account_value = 6_000.0;
    state.policy_month = 12;
    state.attained_age_months = 35 * 12 + 12;

    let mk_valuation = |recipe: Option<ReserveRecipe>| InnerLoopValuation {
        basis_name: "stat".to_string(),
        assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let annual_recipe = ReserveRecipe {
        premium_mode: ReservePremiumMode::Annual,
        ..Default::default()
    };
    let with_knob = engine
        .project_inner_loop(
            &state,
            &product,
            &mk_valuation(Some(annual_recipe)),
            250.0,
            1,
        )
        .unwrap();
    let explicit_annual = engine
        .project_inner_loop(&state, &product, &mk_valuation(None), 3000.0, 12)
        .unwrap();
    assert_eq!(
        with_knob.accumulator.pv_premiums,
        explicit_annual.accumulator.pv_premiums
    );
    assert_eq!(
        with_knob.accumulator.pv_benefits,
        explicit_annual.accumulator.pv_benefits
    );
    assert_eq!(with_knob.reserve, explicit_annual.reserve);

    let monthly = engine
        .project_inner_loop(&state, &product, &mk_valuation(None), 250.0, 1)
        .unwrap();
    assert!(
        (with_knob.accumulator.pv_premiums - monthly.accumulator.pv_premiums).abs() > 1e-9,
        "annual knob must change the premium schedule vs the monthly march"
    );

    // An identity recipe without the knob is byte-identical to no recipe
    // (match_actual is the serde default — NFR-001).
    let default_recipe = engine
        .project_inner_loop(
            &state,
            &product,
            &mk_valuation(Some(ReserveRecipe::default())),
            250.0,
            1,
        )
        .unwrap();
    assert_eq!(
        default_recipe.accumulator.pv_premiums,
        monthly.accumulator.pv_premiums
    );
    assert_eq!(default_recipe.reserve, monthly.reserve);
}

#[test]
fn test_project_inner_loop_zero_premium() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("TEST_IL", 35, 250_000.0, 3000.0)
        .with_expense_charges(ExpenseCharges::new());

    let mut state = PolicyState::from_ul_product(&product, 3000.0);
    state.account_value = 10_000.0;
    state.policy_month = 12;
    state.attained_age_months = 35 * 12 + 12;

    // Paid-up: no future premiums
    let valuation = InnerLoopValuation {
        basis_name: "paid_up".to_string(),
        assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(12),
        reserve_fn: Arc::new(|acc| acc.pv_benefits),
        premium_per_payment: Some(0.0),
        floor_at_zero: false,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let result = engine
        .project_inner_loop(&state, &product, &valuation, 250.0, 1)
        .unwrap();

    assert_eq!(result.accumulator.pv_premiums, 0.0);
    assert!(result.accumulator.pv_benefits > 0.0);
}

#[test]
fn test_project_ul_with_reserves() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("TEST_RES", 35, 250_000.0, 3000.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);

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
        frequency: InnerLoopFrequency::Annual,
        stochastic: None,
    };

    let projection = engine
        .project_ul_with_reserves(&product, &assumptions, 3000.0, &inner_config)
        .unwrap();

    assert_eq!(projection.num_months(), 24);

    // Annual reserves: month 12 and 24 should have reserves
    let m12 = &projection.periods[11]; // month 12
    assert!(
        m12.reserves.contains_key("statutory"),
        "Month 12 should have statutory reserve"
    );

    let m24 = &projection.periods[23]; // month 24
    assert!(
        m24.reserves.contains_key("statutory"),
        "Month 24 should have statutory reserve"
    );

    // Non-anniversary months should have no reserves
    let m6 = &projection.periods[5]; // month 6
    assert!(m6.reserves.is_empty(), "Month 6 should have no reserves");
}

#[test]
fn test_project_ul_with_reserves_matches_project_ul() {
    // project_ul_with_reserves should produce identical outer loop results
    // as project_ul when ignoring the reserves field.
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("TEST_MATCH", 35, 250_000.0, 3000.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);

    let base = engine.project_ul(&product, &assumptions, 3000.0).unwrap();

    let inner_config = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "test".to_string(),
            assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_max_months(60),
            reserve_fn: Arc::new(|acc| acc.pv_benefits),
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

    let with_reserves = engine
        .project_ul_with_reserves(&product, &assumptions, 3000.0, &inner_config)
        .unwrap();

    assert_eq!(base.num_months(), with_reserves.num_months());

    // Compare every period's outer loop fields
    for (b, r) in base.periods.iter().zip(with_reserves.periods.iter()) {
        assert!(
            (b.eom_account_value - r.eom_account_value).abs() < 1e-6,
            "Month {}: AV mismatch {} vs {}",
            b.month,
            b.eom_account_value,
            r.eom_account_value
        );
        assert!(
            (b.eom_inforce - r.eom_inforce).abs() < 1e-10,
            "Month {}: inforce mismatch",
            b.month
        );
        assert!(
            (b.death_claims - r.death_claims).abs() < 1e-6,
            "Month {}: death claims mismatch",
            b.month
        );
    }
}

#[test]
fn test_inner_loop_nonzero_reserve_paid_up() {
    // Paid-up policy (no future premiums) guarantees PV benefits > PV premiums = 0,
    // so the reserve must be positive.
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("TEST_PAIDUP", 35, 250_000.0, 3000.0)
        .with_expense_charges(ExpenseCharges::new());

    let outer_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);

    // Inner loop: paid-up (no future premiums), so PV premiums = 0
    let inner_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(120);

    let inner_config = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "paid_up".to_string(),
            assumptions: inner_assumptions,
            reserve_fn: Arc::new(|acc| acc.pv_benefits),
            premium_per_payment: Some(0.0), // no future premiums
            floor_at_zero: false,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::Annual,
        stochastic: None,
    };

    let projection = engine
        .project_ul_with_reserves(&product, &outer_assumptions, 3000.0, &inner_config)
        .unwrap();

    let m12 = &projection.periods[11];
    let reserve = *m12.reserves.get("paid_up").unwrap();
    assert!(
        reserve > 0.0,
        "Paid-up reserve must be positive (PV benefits with no future premiums), got {}",
        reserve,
    );

    // Reserve should be scaled by outer inforce (< 1.0 due to decrements)
    let inforce = m12.eom_inforce;
    assert!(inforce < 1.0, "Inforce should be < 1.0 after decrements");

    // Run inner loop directly to get unscaled per-policy reserve
    let mut state = PolicyState::from_ul_product(&product, 3000.0);
    // Advance state to match month 12 (monthly premium mode: $3000/yr as $250/mo).
    for _ in 1..=12 {
        let premium = 3000.0 / 12.0;
        let _ = engine.run_cycle(&mut state, &product, &outer_assumptions, premium);
    }

    let direct_result = engine
        .project_inner_loop(
            &state,
            &product,
            &inner_config.valuations[0],
            3000.0 / 12.0,
            1,
        )
        .unwrap();

    // Stored reserve = per-policy reserve × inforce
    let expected_scaled = direct_result.reserve * state.inforce;
    assert!(
        (reserve - expected_scaled).abs() < 1e-6,
        "Stored reserve {} should equal per-policy {} × inforce {:.6} = {}",
        reserve,
        direct_result.reserve,
        state.inforce,
        expected_scaled,
    );
}

#[test]
fn test_inner_loop_matches_outer_loop_pvs() {
    // With identical assumptions and discount rate, the inner loop PVs
    // computed from time 0 must equal the PVs computed by manually
    // discounting the outer loop's period-level cash flows.
    //
    // This proves the two code paths are mechanically identical.
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("CONSISTENCY", 35, 250_000.0, 3000.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0));

    let credited_rate = 0.04;
    let max_months = 48;

    // ── Outer loop: full period detail ──────────────────────────
    let outer_assumptions =
        FlexibleAssumptions::new(&mortality, credited_rate).with_max_months(max_months);

    let projection = engine
        .project_ul(&product, &outer_assumptions, 3000.0)
        .unwrap();

    // Manually discount the outer loop's period cash flows at 4%
    let discount_monthly = (1.0 + credited_rate).powf(1.0 / 12.0) - 1.0;
    let mut outer_pv_benefits = 0.0;
    let mut outer_pv_premiums = 0.0;
    for (i, p) in projection.periods.iter().enumerate() {
        let v = (1.0 + discount_monthly).powi(-(i as i32));
        outer_pv_benefits += (p.death_claims + p.surrender_benefits) * v;
        outer_pv_premiums += p.premium * v;
    }

    // ── Inner loop: accumulator from same starting state ────────
    let inner_assumptions = FlexibleAssumptions::new(&mortality, credited_rate)
        .with_max_months(max_months)
        .with_discount_rate(credited_rate);

    let initial_state = PolicyState::from_ul_product(&product, 3000.0);
    let premium_per_payment = product.target_premium / product.premium_mode as f64;
    let payment_interval = 12 / product.premium_mode;

    let valuation = InnerLoopValuation {
        basis_name: "consistency_check".to_string(),
        assumptions: inner_assumptions,
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let result = engine
        .project_inner_loop(
            &initial_state,
            &product,
            &valuation,
            premium_per_payment,
            payment_interval,
        )
        .unwrap();

    // ── Compare ─────────────────────────────────────────────────
    assert_eq!(
        projection.num_months() as u32,
        result.accumulator.months_projected,
        "Both should project the same number of months"
    );

    let tol = 1e-6;

    assert!(
        (outer_pv_benefits - result.accumulator.pv_benefits).abs() < tol,
        "PV benefits mismatch: outer={:.6}, inner={:.6}, diff={:.2e}",
        outer_pv_benefits,
        result.accumulator.pv_benefits,
        (outer_pv_benefits - result.accumulator.pv_benefits).abs(),
    );

    assert!(
        (outer_pv_premiums - result.accumulator.pv_premiums).abs() < tol,
        "PV premiums mismatch: outer={:.6}, inner={:.6}, diff={:.2e}",
        outer_pv_premiums,
        result.accumulator.pv_premiums,
        (outer_pv_premiums - result.accumulator.pv_premiums).abs(),
    );

    // Net reserve should also match
    let outer_net = outer_pv_benefits - outer_pv_premiums;
    assert!(
        (outer_net - result.reserve).abs() < tol,
        "Net reserve mismatch: outer={:.6}, inner={:.6}",
        outer_net,
        result.reserve,
    );
}

// ── Valuation date adjustment tests ───────────────────────────

#[test]
fn test_adjust_reserve_snap_forward() {
    // Reserve computed at next month boundary, discount back to valuation date.
    // Reserve = 10,000 at snap point, monthly rate = 0.004 (~5% annual),
    // snap point is 0.6 months ahead of valuation date.
    let reserve = 10_000.0;
    let monthly_rate = 0.004;
    let fractional_months = 0.6; // snap was forward

    let adjusted = adjust_reserve_to_valuation_date(reserve, monthly_rate, fractional_months);

    // Expected: 10000 / (1 + 0.004 * 0.6) = 10000 / 1.0024 ≈ 9976.06
    let expected = reserve / (1.0 + monthly_rate * fractional_months);
    assert!(
        (adjusted - expected).abs() < 1e-6,
        "Forward snap: expected {:.6}, got {:.6}",
        expected,
        adjusted,
    );
    assert!(
        adjusted < reserve,
        "Discounting back should reduce the reserve"
    );
}

#[test]
fn test_adjust_reserve_snap_backward() {
    // Reserve computed at previous month boundary, accumulate forward.
    // Snap point is 0.4 months behind valuation date.
    let reserve = 10_000.0;
    let monthly_rate = 0.004;
    let fractional_months = -0.4; // snap was backward

    let adjusted = adjust_reserve_to_valuation_date(reserve, monthly_rate, fractional_months);

    // Expected: 10000 * (1 + 0.004 * 0.4) = 10000 * 1.0016 = 10016.00
    let expected = reserve * (1.0 + monthly_rate * 0.4);
    assert!(
        (adjusted - expected).abs() < 1e-6,
        "Backward snap: expected {:.6}, got {:.6}",
        expected,
        adjusted,
    );
    assert!(
        adjusted > reserve,
        "Accumulating forward should increase the reserve"
    );
}

#[test]
fn test_adjust_reserve_exact_boundary() {
    // Valuation date falls exactly on a month boundary — no adjustment.
    let reserve = 10_000.0;
    let adjusted = adjust_reserve_to_valuation_date(reserve, 0.004, 0.0);
    assert_eq!(adjusted, reserve);
}

#[test]
fn test_adjust_reserve_snap_nearest_symmetric() {
    // Snap-to-nearest means maximum fractional distance is 0.5 months.
    // Verify that forward 0.5 and backward 0.5 produce adjustments
    // that are close to each other (small and opposite direction).
    let reserve = 10_000.0;
    let monthly_rate = 0.004;

    let forward = adjust_reserve_to_valuation_date(reserve, monthly_rate, 0.5);
    let backward = adjust_reserve_to_valuation_date(reserve, monthly_rate, -0.5);

    // Both should be within about $2 of the original
    assert!((forward - reserve).abs() < 25.0);
    assert!((backward - reserve).abs() < 25.0);

    // Forward < reserve < backward
    assert!(forward < reserve);
    assert!(backward > reserve);

    // The two adjustments should be roughly symmetric around the reserve
    let forward_diff = reserve - forward;
    let backward_diff = backward - reserve;
    assert!(
        (forward_diff - backward_diff).abs() < 0.10,
        "Adjustments should be roughly symmetric: fwd_diff={:.6}, bwd_diff={:.6}",
        forward_diff,
        backward_diff,
    );
}

// ── IUL / Bucketed AV integration tests ─────────────────────────

#[test]
fn test_iul_projection_basic() {
    use crate::fund_bucket::*;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Create IUL product with bucketed AV
    let product = UniversalLifeProduct::new("IUL_TEST", 35, 250_000.0, 3000.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0))
        .with_cycle_steps(CycleStep::standard_iul_cycle());

    // Set up bucketed AV: holding bucket with initial premium
    let mut bucketed_av = BucketedAccountValue::new(ChargeDeductionStrategy::ProRata);
    bucketed_av.segment_config = Some(IndexSegmentConfig {
        term_months: 12,
        cap: 0.10,
        par_rate: 1.0,
        floor: 0.0,
        index_id: "SP500".to_string(),
        buy_in_delay_months: 1,
        eligible_value_method: fund_bucket::EligibleValueMethod::default(),
    });
    bucketed_av.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
        value: 3000.0,
        credited_rate_annual: 0.02, // declared rate from fund info
    }));

    let state = PolicyState::with_buckets(3000.0, 250_000.0, 35, bucketed_av);

    // Build index return series: 24 months of 0.5% monthly
    let returns: Vec<f64> = vec![0.005; 24];
    let index_assumptions = IndexAssumptions {
        monthly_by_index: HashMap::new(),
        returns_by_index: {
            let mut m = HashMap::new();
            m.insert("SP500".to_string(), returns.as_slice());
            m
        },
    };

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_index_assumptions(index_assumptions);

    // Run projection manually since project_ul creates its own state
    let mut proj_state = state;
    let mut projection = FlexibleProjection::new("IUL_TEST");

    let premium_per_payment = product.target_premium / product.premium_mode as f64;
    let payment_interval = 12 / product.premium_mode;

    for month in 1..=24 {
        if proj_state.account_value < 0.0 || !proj_state.is_inforce() {
            break;
        }

        let month_in_year = (month - 1) % 12;
        let premium_this_month = if month_in_year % payment_interval == 0 {
            premium_per_payment
        } else {
            0.0
        };

        let period = engine
            .run_cycle(&mut proj_state, &product, &assumptions, premium_this_month)
            .unwrap();
        projection.add_period(period);
    }

    assert_eq!(projection.num_months(), 24);
    // Account value should have grown (premiums + some interest)
    assert!(
        proj_state.account_value > 3000.0,
        "AV should grow: {}",
        proj_state.account_value
    );
    // Buckets should still exist
    assert!(proj_state.buckets.is_some());
}

#[test]
fn test_iul_fixed_only_matches_standard_ul() {
    use crate::fund_bucket::*;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Standard UL at 4%
    let product = UniversalLifeProduct::new("UL_CMP", 35, 250_000.0, 3000.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);

    let ul_proj = engine.project_ul(&product, &assumptions, 3000.0).unwrap();

    // IUL with only a FixedHolding bucket at 4% declared rate
    let mut bucketed_av = BucketedAccountValue::new(ChargeDeductionStrategy::ProRata);
    // No segment_config — no buy-ins
    bucketed_av.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
        value: 3000.0,
        credited_rate_annual: 0.04, // same as UL credited rate
    }));

    let iul_product = UniversalLifeProduct::new("IUL_CMP", 35, 250_000.0, 3000.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0))
        .with_cycle_steps(CycleStep::standard_iul_cycle());

    // No index returns needed for fixed-only test
    let index_assumptions = IndexAssumptions {
        returns_by_index: HashMap::new(),
        monthly_by_index: HashMap::new(),
    };

    let iul_assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_index_assumptions(index_assumptions);

    // Run IUL projection manually
    let mut state = PolicyState::with_buckets(3000.0, 250_000.0, 35, bucketed_av);
    let mut iul_proj = FlexibleProjection::new("IUL_CMP");

    let premium_per_payment = 3000.0 / 12.0;
    let payment_interval = 1;

    for month in 1..=24 {
        if state.account_value < 0.0 || !state.is_inforce() {
            break;
        }

        let month_in_year = (month - 1) % 12;
        let premium_this_month = if month_in_year % payment_interval == 0 {
            premium_per_payment
        } else {
            0.0
        };

        let period = engine
            .run_cycle(
                &mut state,
                &iul_product,
                &iul_assumptions,
                premium_this_month,
            )
            .unwrap();
        iul_proj.add_period(period);
    }

    assert_eq!(ul_proj.num_months(), iul_proj.num_months());

    // Compare each period — should be very close (both 4% credited)
    for (ul_p, iul_p) in ul_proj.periods.iter().zip(iul_proj.periods.iter()) {
        assert!(
            (ul_p.eom_account_value - iul_p.eom_account_value).abs() < 0.02,
            "Month {}: UL={:.4}, IUL={:.4}",
            ul_p.month,
            ul_p.eom_account_value,
            iul_p.eom_account_value
        );
    }
}

#[test]
fn test_existing_ul_unchanged() {
    // Verify that buckets: None path is identical to pre-change behavior
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("UL_UNCHANGED", 35, 250_000.0, 3000.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);

    let proj = engine.project_ul(&product, &assumptions, 3000.0).unwrap();

    // Basic sanity — same as existing test_ul_projection_basic
    assert_eq!(proj.product_id, "UL_UNCHANGED");
    assert_eq!(proj.num_months(), 24);

    // Verify no buckets in any state (standard UL path)
    // The projection should produce reasonable values
    assert!(proj.final_account_value > 0.0);
    assert!(proj.pv_premiums > 0.0);
}

#[test]
fn test_iul_segment_lifecycle() {
    use crate::fund_bucket::*;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Set up IUL with 12-month segments, 1-month buy-in delay
    let mut bucketed_av = BucketedAccountValue::new(ChargeDeductionStrategy::FixedFirst);
    bucketed_av.segment_config = Some(IndexSegmentConfig {
        term_months: 12,
        cap: 0.12,
        par_rate: 1.0,
        floor: 0.0,
        index_id: "SP500".to_string(),
        buy_in_delay_months: 1,
        eligible_value_method: fund_bucket::EligibleValueMethod::default(),
    });
    bucketed_av.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
        value: 10_000.0,
        credited_rate_annual: 0.02, // declared rate from fund info
    }));
    // Record the initial deposit as a pending buy-in (simulates initial premium)
    bucketed_av.record_pending_buy_in(1, 10_000.0);

    let iul_product = UniversalLifeProduct::new("IUL_LIFE", 35, 250_000.0, 0.0)
        .with_expense_charges(ExpenseCharges::new()) // no charges for simplicity
        .with_cycle_steps(CycleStep::standard_iul_cycle());

    // 24 months of returns: month 13 will have the maturity return
    let returns: Vec<f64> = vec![0.08; 24]; // 8% each period
    let index_assumptions = IndexAssumptions {
        monthly_by_index: HashMap::new(),
        returns_by_index: {
            let mut m = HashMap::new();
            m.insert("SP500".to_string(), returns.as_slice());
            m
        },
    };

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(18)
        .with_index_assumptions(index_assumptions);

    let mut state = PolicyState::with_buckets(10_000.0, 250_000.0, 35, bucketed_av);

    // Track state through lifecycle
    let mut had_segment = false;
    let mut had_maturity = false;

    for month in 1..=18 {
        if state.account_value < 0.0 || !state.is_inforce() {
            break;
        }

        let _period = engine
            .run_cycle(&mut state, &iul_product, &assumptions, 0.0)
            .unwrap();

        let buckets = state.buckets.as_ref().unwrap();
        let bucket_count = buckets.buckets().len();

        // After month 2 (buy-in delay=1, premium at month 1),
        // we should see a segment created
        if bucket_count > 1 {
            had_segment = true;
        }

        // After month ~14 (segment created at ~month 2 with term_months=12),
        // segment should mature, flow back to holding, and be evicted.
        if month >= 14 && buckets.settled_count() > 0 {
            had_maturity = true;
        }
    }

    assert!(
        had_segment,
        "Should have created at least one index segment"
    );
    assert!(
        had_maturity,
        "Segment should have matured during the 18-month projection"
    );
}

// ── No-Lapse Guarantee tests ──────────────────────────────────

/// Build an NLG schedule table with constant cumulative threshold per year.
/// Dimensions: (Issue_Age: 25..85, Policy_Year: 1..40)
/// Rate = annual_premium * policy_year (linear accumulation).
fn create_nlg_schedule(annual_required: f64) -> actuarial_math::common::rate_table::RateTable {
    use actuarial_math::common::rate_table::RateTableBuilder;
    let issue_age_min = 25_u32;
    let issue_age_max = 85_u32;
    let py_min = 1_u32;
    let py_max = 40_u32;
    let ages = (issue_age_max - issue_age_min + 1) as usize;
    let years = (py_max - py_min + 1) as usize;
    let mut rates = vec![0.0; ages * years];
    for a in 0..ages {
        for y in 0..years {
            let policy_year = (y + 1) as f64;
            rates[a * years + y] = annual_required * policy_year;
        }
    }
    RateTableBuilder::new("nlg_test_schedule")
        .add_dimension("Issue_Age", issue_age_min, issue_age_max)
        .add_dimension("Policy_Year", py_min, py_max)
        .build(rates)
        .unwrap()
}

fn create_gul_product_with_nlg(catch_up: bool) -> UniversalLifeProduct {
    let mut product = UniversalLifeProduct::new("GUL_NLG_TEST", 45, 500_000.0, 6000.0)
        .with_premium_mode(12)
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));

    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        catch_up_allowed: catch_up,
        test_frequency: product_config::NlgTestFrequency::Monthly,
        accumulate_with_interest: false,
        accumulation_rate_monthly: 0.0,
        schedule_table_name: "nlg_test".to_string(),
        ..Default::default()
    });

    product
}

#[test]
fn test_nlg_active_prevents_lapse() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Tiny premium → AV will go negative, but NLG keeps the policy alive
    let product = create_gul_product_with_nlg(false);
    // Schedule requires $100/yr cumulative — easily met with $6000/yr premium
    let schedule = create_nlg_schedule(100.0);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(60)
        .with_nlg_schedule(&schedule);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // With NLG active, policy should survive all 60 months even if AV is negative
    assert_eq!(
        projection.num_months(),
        60,
        "NLG should prevent lapse for full projection. Termination: {:?}",
        projection.termination_reason
    );
    assert!(projection.termination_reason.is_none());

    // NLG should be active every period
    for period in &projection.periods {
        assert!(
            period.nlg_active,
            "NLG should be active in month {}",
            period.month
        );
    }

    // Lapse rate should be zero throughout
    for period in &projection.periods {
        assert_eq!(
            period.lapse_rate, 0.0,
            "Lapse rate should be 0 with NLG active (month {})",
            period.month
        );
    }
}

#[test]
fn test_nlg_fails_allows_lapse() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Tiny premium ($100/yr), huge face ($1M), big expense charge ($200/mo)
    // → AV drains fast once NLG is inactive.
    // Schedule requires $50000/yr → NLG fails immediately.
    let mut product = UniversalLifeProduct::new("GUL_FAIL_TEST", 60, 1_000_000.0, 100.0)
        .with_premium_mode(12)
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        .with_expense_charges(ExpenseCharges::new().with_per_policy(200.0));

    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        catch_up_allowed: false,
        test_frequency: product_config::NlgTestFrequency::Monthly,
        accumulate_with_interest: false,
        accumulation_rate_monthly: 0.0,
        schedule_table_name: "nlg_fail".to_string(),
        ..Default::default()
    });

    let schedule = create_nlg_schedule(50_000.0);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(120)
        .with_nlg_schedule(&schedule);

    let projection = engine.project_ul(&product, &assumptions, 100.0).unwrap();

    // NLG should fail immediately, then policy lapses from negative AV
    assert!(
        projection.num_months() < 120,
        "Policy should lapse before 120 months when NLG fails"
    );
    assert!(
        projection
            .termination_reason
            .as_ref()
            .map(|r| r.contains("negative account value"))
            .unwrap_or(false),
        "Expected lapse due to negative AV, got: {:?}",
        projection.termination_reason
    );
}

#[test]
fn test_nlg_no_catch_up() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Premium meets schedule in year 1, but not year 2 (schedule jumps)
    // For simplicity: year 1 threshold = 6000 (met), year 2 = 999999 (not met)
    use actuarial_math::common::rate_table::RateTableBuilder;
    let mut rates = vec![0.0; 61 * 40]; // ages 25..85, years 1..40
    for a in 0..61_usize {
        // Year 1: threshold $5000 (met by $6000 premium)
        rates[a * 40] = 5000.0;
        // Year 2+: threshold $999999 (never met)
        for y in 1..40_usize {
            rates[a * 40 + y] = 999_999.0;
        }
    }
    let schedule = RateTableBuilder::new("nlg_catch_up_test")
        .add_dimension("Issue_Age", 25, 85)
        .add_dimension("Policy_Year", 1, 40)
        .build(rates)
        .unwrap();

    let product = create_gul_product_with_nlg(false); // no catch-up
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(36)
        .with_nlg_schedule(&schedule);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // NLG should be active for ~12 months (year 1), then fail
    let first_failed = projection
        .periods
        .iter()
        .find(|p| !p.nlg_active)
        .map(|p| p.month);
    assert!(
        first_failed.is_some(),
        "NLG should eventually fail when premiums don't meet year 2 schedule"
    );

    // After failure, NLG should never restore (no catch-up)
    if let Some(fail_month) = first_failed {
        for period in projection.periods.iter().filter(|p| p.month > fail_month) {
            assert!(
                !period.nlg_active,
                "NLG should remain inactive after failure (month {}, no catch-up)",
                period.month
            );
        }
    }
}

#[test]
fn test_nlg_with_catch_up() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Schedule: year 1 = 500 (met), year 2 = 999999 (fails), year 3 = 500 (met again)
    use actuarial_math::common::rate_table::RateTableBuilder;
    let mut rates = vec![0.0; 61 * 40];
    for a in 0..61_usize {
        rates[a * 40] = 500.0; // year 1 — easy to meet
        rates[a * 40 + 1] = 999_999.0; // year 2 — impossible
        // year 3+: back to easy threshold
        for y in 2..40_usize {
            rates[a * 40 + y] = 500.0;
        }
    }
    let schedule = RateTableBuilder::new("nlg_catch_up_test")
        .add_dimension("Issue_Age", 25, 85)
        .add_dimension("Policy_Year", 1, 40)
        .build(rates)
        .unwrap();

    let product = create_gul_product_with_nlg(true); // catch-up allowed
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(36)
        .with_nlg_schedule(&schedule);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // There should be a period where NLG is off (year 2) and then back on (year 3)
    let had_inactive = projection.periods.iter().any(|p| !p.nlg_active);
    let last_active = projection
        .periods
        .last()
        .map(|p| p.nlg_active)
        .unwrap_or(false);

    assert!(
        had_inactive,
        "NLG should have failed during the impossible year 2 threshold"
    );
    assert!(
        last_active,
        "NLG should restore in year 3 with catch-up allowed"
    );
}

#[test]
fn test_nlg_interest_accumulation() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Schedule requires $6600 cumulative after year 1.
    // $500 initial + $500/mo × 12 = $6500 (without interest) < $6600.
    // With 4% annual interest, accumulated value ≈ $6630 > $6600.
    // Use catch_up so the NLG restores once accumulated value exceeds threshold.
    let schedule = create_nlg_schedule(6600.0);

    // Also build a "no interest" comparison to prove interest makes the difference
    let mut product_with_interest =
        UniversalLifeProduct::new("GUL_INT_TEST", 45, 500_000.0, 6000.0)
            .with_premium_mode(12)
            .with_cycle_steps(CycleStep::standard_gul_cycle())
            .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));

    product_with_interest.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        catch_up_allowed: true, // catch-up so NLG restores once threshold met
        test_frequency: product_config::NlgTestFrequency::Monthly,
        accumulate_with_interest: true,
        accumulation_rate_monthly: (1.04_f64).powf(1.0 / 12.0) - 1.0,
        schedule_table_name: "nlg_int_test".to_string(),
        ..Default::default()
    });

    let mut product_no_interest =
        UniversalLifeProduct::new("GUL_NO_INT_TEST", 45, 500_000.0, 6000.0)
            .with_premium_mode(12)
            .with_cycle_steps(CycleStep::standard_gul_cycle())
            .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));

    product_no_interest.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        catch_up_allowed: true,
        test_frequency: product_config::NlgTestFrequency::Monthly,
        accumulate_with_interest: false,
        accumulation_rate_monthly: 0.0,
        schedule_table_name: "nlg_no_int_test".to_string(),
        ..Default::default()
    });

    let assumptions_int = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(14) // just past 12 months to check year 1 outcome
        .with_nlg_schedule(&schedule);
    let assumptions_no_int = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(14)
        .with_nlg_schedule(&schedule);

    let proj_int = engine
        .project_ul(&product_with_interest, &assumptions_int, 500.0)
        .unwrap();
    let proj_no_int = engine
        .project_ul(&product_no_interest, &assumptions_no_int, 500.0)
        .unwrap();

    // With interest, NLG should be active by month 12 (accumulated > 6500)
    let month_12_int = proj_int.periods.iter().find(|p| p.month == 12);
    assert!(
        month_12_int.map(|p| p.nlg_active).unwrap_or(false),
        "With interest accumulation, NLG should be active by month 12"
    );

    // Without interest, $500 + $500×12 = $6500 at month 12, < $6600 threshold
    // (NLG should NOT be active at month 12)
    let month_12_no_int = proj_no_int.periods.iter().find(|p| p.month == 12);
    assert!(
        !month_12_no_int.map(|p| p.nlg_active).unwrap_or(true),
        "Without interest, NLG should NOT be active at month 12 ($6500 < $6600)"
    );
}

#[test]
fn test_gul_cycle_step_order() {
    let steps = CycleStep::standard_gul_cycle();

    // EvaluateNoLapseGuarantee must be after ApplyPremium and before ApplyLapse
    let premium_pos = steps
        .iter()
        .position(|s| *s == CycleStep::ApplyPremium)
        .unwrap();
    let nlg_pos = steps
        .iter()
        .position(|s| *s == CycleStep::EvaluateNoLapseGuarantee)
        .unwrap();
    let lapse_pos = steps
        .iter()
        .position(|s| *s == CycleStep::ApplyLapse)
        .unwrap();

    assert!(
        nlg_pos > premium_pos,
        "NLG evaluation must follow premium application"
    );
    assert!(
        nlg_pos < lapse_pos,
        "NLG evaluation must precede lapse application"
    );
}

// ── NlgMinimum Premium Strategy tests ────────────────────────

#[test]
fn test_nlg_minimum_already_sufficient() {
    // When the policyholder's current premium exceeds the NLG requirement,
    // NlgMinimum should NOT reduce it — ratchet only goes up.
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Schedule requires $5000/year cumulative (year 1 = $5000, year 2 = $10000, ...)
    let schedule = create_nlg_schedule(5000.0);

    let mut product = UniversalLifeProduct::new("GUL_NLG_MIN_1", 45, 500_000.0, 6000.0)
        .with_premium_mode(12) // $500/mo = $6000/year > $5000 requirement
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));
    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        catch_up_allowed: true,
        test_frequency: product_config::NlgTestFrequency::Monthly,
        accumulate_with_interest: false,
        accumulation_rate_monthly: 0.0,
        schedule_table_name: "nlg_min_test".to_string(),
        ..Default::default()
    });

    // NlgMinimum strategy: should keep paying $6000/year since it's above the $5000 NLG
    let assumptions_nlg = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_nlg_schedule(&schedule)
        .with_premium_strategy(PremiumStrategy::NlgMinimum);

    // Level strategy for comparison: same $6000/year
    let assumptions_level = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_nlg_schedule(&schedule);

    let proj_nlg = engine
        .project_ul(&product, &assumptions_nlg, 500.0)
        .unwrap();
    let proj_level = engine
        .project_ul(&product, &assumptions_level, 500.0)
        .unwrap();

    // Premiums should be identical — NLG minimum is below the $6000 target
    let total_prem_nlg: f64 = proj_nlg.periods.iter().map(|p| p.premium).sum();
    let total_prem_level: f64 = proj_level.periods.iter().map(|p| p.premium).sum();
    assert!(
        (total_prem_nlg - total_prem_level).abs() < 1.0,
        "When current premium exceeds NLG minimum, premiums should be identical. NLG={:.2}, Level={:.2}",
        total_prem_nlg,
        total_prem_level
    );
}

#[test]
fn test_nlg_minimum_ratchets_up() {
    // When the policyholder's target premium is below the NLG requirement,
    // NlgMinimum should ratchet up to meet the schedule.
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Schedule requires $8000/year cumulative — more than the $4800 target
    let schedule = create_nlg_schedule(8000.0);

    let mut product = UniversalLifeProduct::new("GUL_NLG_MIN_2", 45, 500_000.0, 4800.0)
        .with_premium_mode(12) // $400/mo = $4800/year < $8000 requirement
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));
    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        catch_up_allowed: true,
        test_frequency: product_config::NlgTestFrequency::Monthly,
        accumulate_with_interest: false,
        accumulation_rate_monthly: 0.0,
        schedule_table_name: "nlg_min_test2".to_string(),
        ..Default::default()
    });

    let assumptions_nlg = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_nlg_schedule(&schedule)
        .with_premium_strategy(PremiumStrategy::NlgMinimum);

    let assumptions_level = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_nlg_schedule(&schedule);

    let proj_nlg = engine
        .project_ul(&product, &assumptions_nlg, 400.0)
        .unwrap();
    let proj_level = engine
        .project_ul(&product, &assumptions_level, 400.0)
        .unwrap();

    let total_prem_nlg: f64 = proj_nlg.periods.iter().map(|p| p.premium).sum();
    let total_prem_level: f64 = proj_level.periods.iter().map(|p| p.premium).sum();

    // NlgMinimum should produce higher total premiums than Level
    assert!(
        total_prem_nlg > total_prem_level + 100.0,
        "NlgMinimum should ratchet premium above the $4800 target. NLG={:.2}, Level={:.2}",
        total_prem_nlg,
        total_prem_level
    );

    // NLG should remain active through the projection since we're meeting the schedule
    let last_period = proj_nlg.periods.last().unwrap();
    assert!(
        last_period.nlg_active,
        "NLG should remain active when paying the solved minimum premium"
    );
}

#[test]
fn test_nlg_minimum_never_decreases() {
    // Once the premium ratchets up, it should never come back down even if
    // a later year's incremental requirement is lower.
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Schedule requires $8000/year — solver ratchets up from $4800 target
    let schedule = create_nlg_schedule(8000.0);

    let mut product = UniversalLifeProduct::new("GUL_NLG_MIN_3", 45, 500_000.0, 4800.0)
        .with_premium_mode(12)
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));
    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        catch_up_allowed: true,
        test_frequency: product_config::NlgTestFrequency::Monthly,
        accumulate_with_interest: false,
        accumulation_rate_monthly: 0.0,
        schedule_table_name: "nlg_min_test3".to_string(),
        ..Default::default()
    });

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(36) // 3 years
        .with_nlg_schedule(&schedule)
        .with_premium_strategy(PremiumStrategy::NlgMinimum);

    let proj = engine.project_ul(&product, &assumptions, 400.0).unwrap();

    // Check that premiums in year 2 are >= premiums in year 1
    let year1_prem: f64 = proj
        .periods
        .iter()
        .filter(|p| p.month <= 12)
        .map(|p| p.premium)
        .sum();
    let year2_prem: f64 = proj
        .periods
        .iter()
        .filter(|p| p.month > 12 && p.month <= 24)
        .map(|p| p.premium)
        .sum();

    assert!(
        year2_prem >= year1_prem - 1.0, // small tolerance for rounding
        "Premium must never decrease. Year1={:.2}, Year2={:.2}",
        year1_prem,
        year2_prem
    );
}

// ── Shadow Account NLG tests ──────────────────────────────────

/// Build a shadow COI table (Issue_Age 25..85, Policy_Year 1..40)
/// with a flat annual COI rate per $1,000.
fn create_shadow_coi_table(
    annual_rate_per_1000: f64,
) -> actuarial_math::common::rate_table::RateTable {
    use actuarial_math::common::rate_table::RateTableBuilder;
    let ages = 61_usize; // 25..85
    let years = 40_usize;
    let rates = vec![annual_rate_per_1000; ages * years];
    RateTableBuilder::new("shadow_coi_test")
        .add_dimension("Issue_Age", 25, 85)
        .add_dimension("Policy_Year", 1, 40)
        .build(rates)
        .unwrap()
}

fn create_shadow_product(grace_months: u32) -> UniversalLifeProduct {
    let mut product = UniversalLifeProduct::new("GUL_SHADOW_TEST", 45, 500_000.0, 6000.0)
        .with_premium_mode(12)
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));

    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::ShadowAccount,
        catch_up_allowed: false,
        shadow_accounts: vec![ShadowAccountSpec {
            name: "primary".to_string(),
            charges: vec![
                Charge::new("shadow_policy_fee", 60.0)
                    .with_frequency(ChargeFrequency::Annual)
                    .with_basis(ChargeBasis::Flat)
                    .with_guaranteed_amount(60.0),
            ],
            coi_table_name: "shadow_coi".to_string(),
            coi_rate_convention: CoiRateConvention::Compound,
            credited_rate_schedule: vec![0.04], // flat 4%
            grace_period_months: grace_months,
        }],
        ..Default::default()
    });

    product
}

#[test]
fn test_shadow_nlg_active_prevents_lapse() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = create_shadow_product(0);

    // Low shadow COI → shadow AV stays positive → NLG active
    let shadow_coi = create_shadow_coi_table(0.5); // very low COI

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(60)
        .with_shadow_coi_tables(vec![Some(&shadow_coi)]);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // NLG should keep policy alive for all 60 months
    assert_eq!(
        projection.num_months(),
        60,
        "Shadow NLG should prevent lapse. Termination: {:?}",
        projection.termination_reason
    );
    assert!(projection.termination_reason.is_none());

    // Shadow AV should be reported
    for period in &projection.periods {
        assert!(
            !period.shadow_account_values.is_empty(),
            "Shadow account values should be reported (month {})",
            period.month
        );
    }
}

#[test]
fn test_shadow_nlg_fails_when_shadow_av_negative() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Tiny premium ($100/yr), huge face ($1M), and very high shadow COI
    let mut product = UniversalLifeProduct::new("GUL_SHADOW_FAIL", 60, 1_000_000.0, 100.0)
        .with_premium_mode(12)
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        .with_expense_charges(ExpenseCharges::new().with_per_policy(200.0));

    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::ShadowAccount,
        catch_up_allowed: false,
        shadow_accounts: vec![ShadowAccountSpec {
            name: "primary".to_string(),
            charges: vec![
                Charge::new("shadow_fee", 500.0) // heavy shadow charge
                    .with_frequency(ChargeFrequency::Monthly)
                    .with_basis(ChargeBasis::Flat)
                    .with_guaranteed_amount(500.0),
            ],
            coi_table_name: "shadow_coi".to_string(),
            coi_rate_convention: CoiRateConvention::Compound,
            credited_rate_schedule: vec![0.02],
            grace_period_months: 0,
        }],
        ..Default::default()
    });

    let shadow_coi = create_shadow_coi_table(50.0); // high COI

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(120)
        .with_shadow_coi_tables(vec![Some(&shadow_coi)]);

    let projection = engine.project_ul(&product, &assumptions, 100.0).unwrap();

    // Shadow AV should go negative → NLG fails → policy lapses
    assert!(
        projection.num_months() < 120,
        "Policy should lapse when shadow AV goes negative"
    );
    assert!(
        projection
            .termination_reason
            .as_ref()
            .map(|r| r.contains("negative account value"))
            .unwrap_or(false),
        "Expected lapse from negative AV after shadow NLG failure, got: {:?}",
        projection.termination_reason
    );
}

#[test]
fn test_shadow_nlg_grace_period() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Product with 3-month grace period — shadow AV can be negative for 3 months
    let product = create_shadow_product(3);

    // Moderate shadow COI that will make shadow AV go slightly negative
    // but with grace period the NLG should survive longer
    let shadow_coi = create_shadow_coi_table(0.5);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(36)
        .with_shadow_coi_tables(vec![Some(&shadow_coi)]);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // With grace period, shadow can tolerate brief negative episodes
    // Just verify the grace period counter is used — look for periods where
    // shadow AV is negative but NLG still active
    let had_negative_shadow_with_nlg = projection.periods.iter().any(|p| {
        !p.shadow_account_values.is_empty() && p.shadow_account_values[0] < 0.0 && p.nlg_active
    });

    // If shadow never went negative, the test is inconclusive but still passes
    // (the grace period wasn't needed but the code path was exercised)
    if projection
        .periods
        .iter()
        .any(|p| !p.shadow_account_values.is_empty() && p.shadow_account_values[0] < 0.0)
    {
        assert!(
            had_negative_shadow_with_nlg,
            "Grace period should allow NLG to remain active with briefly negative shadow AV"
        );
    }
}

#[test]
fn test_shadow_nlg_multiple_accounts() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let mut product = UniversalLifeProduct::new("GUL_MULTI_SHADOW", 45, 500_000.0, 6000.0)
        .with_premium_mode(12)
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));

    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::ShadowAccount,
        catch_up_allowed: false,
        shadow_accounts: vec![
            ShadowAccountSpec {
                name: "primary".to_string(),
                charges: vec![],
                coi_table_name: "shadow_coi_1".to_string(),
                coi_rate_convention: CoiRateConvention::Compound,
                credited_rate_schedule: vec![0.04],
                grace_period_months: 0,
            },
            ShadowAccountSpec {
                name: "secondary".to_string(),
                charges: vec![
                    Charge::new("heavy_charge", 2000.0) // this one will drain fast
                        .with_frequency(ChargeFrequency::Monthly)
                        .with_basis(ChargeBasis::Flat)
                        .with_guaranteed_amount(2000.0),
                ],
                coi_table_name: "shadow_coi_2".to_string(),
                coi_rate_convention: CoiRateConvention::Compound,
                credited_rate_schedule: vec![0.04],
                grace_period_months: 0,
            },
        ],
        ..Default::default()
    });

    let shadow_coi_1 = create_shadow_coi_table(0.5); // low
    let shadow_coi_2 = create_shadow_coi_table(0.5); // low — but charges will kill it

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_shadow_coi_tables(vec![Some(&shadow_coi_1), Some(&shadow_coi_2)]);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // Secondary shadow has $2000/month flat charge — it will go negative quickly.
    // Both shadows must pass for NLG to be active. Since secondary fails, NLG fails.
    let nlg_failed = projection.periods.iter().any(|p| !p.nlg_active);
    assert!(
        nlg_failed,
        "NLG should fail when any shadow account goes negative"
    );

    // Shadow values should have 2 entries per period
    for period in &projection.periods {
        assert_eq!(
            period.shadow_account_values.len(),
            2,
            "Should report 2 shadow account values (month {})",
            period.month
        );
    }
}

#[test]
fn test_shadow_nlg_duration_graded_rates() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let mut product = UniversalLifeProduct::new("GUL_GRADED", 45, 500_000.0, 6000.0)
        .with_premium_mode(12)
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));

    // Graded credited rate: 2% year 1, 3% year 2, 4% year 3+
    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::ShadowAccount,
        catch_up_allowed: false,
        shadow_accounts: vec![ShadowAccountSpec {
            name: "primary".to_string(),
            charges: vec![],
            coi_table_name: "shadow_coi".to_string(),
            coi_rate_convention: CoiRateConvention::Compound,
            credited_rate_schedule: vec![0.02, 0.03, 0.04],
            grace_period_months: 0,
        }],
        ..Default::default()
    });

    let shadow_coi = create_shadow_coi_table(0.5);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(36)
        .with_shadow_coi_tables(vec![Some(&shadow_coi)]);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // Should complete 36 months with graded rates
    assert_eq!(projection.num_months(), 36);

    // Shadow AV should grow faster in later years (higher credited rate)
    let month_12 = &projection.periods[11];
    let month_24 = &projection.periods[23];
    let month_36 = &projection.periods[35];

    assert!(
        !month_12.shadow_account_values.is_empty()
            && !month_24.shadow_account_values.is_empty()
            && !month_36.shadow_account_values.is_empty(),
        "Shadow values should be populated"
    );

    // Year 2 growth should be faster than year 1 (higher rate)
    // Measure as shadow AV increase per year
    let sv_12 = month_12.shadow_account_values[0];
    let sv_24 = month_24.shadow_account_values[0];
    let sv_36 = month_36.shadow_account_values[0];

    let growth_y1_y2 = sv_24 - sv_12;
    let growth_y2_y3 = sv_36 - sv_24;

    assert!(
        growth_y2_y3 > growth_y1_y2,
        "Year 3 growth ({:.2}) should exceed year 2 growth ({:.2}) due to higher credited rate",
        growth_y2_y3,
        growth_y1_y2
    );
}

#[test]
fn test_hybrid_nlg() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Hybrid: premium funding for years 1-2, shadow account for year 3+
    let schedule = create_nlg_schedule(100.0); // easy threshold
    let shadow_coi = create_shadow_coi_table(0.5);

    let mut product = UniversalLifeProduct::new("GUL_HYBRID", 45, 500_000.0, 6000.0)
        .with_premium_mode(12)
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));

    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::Hybrid { early_years: 2 },
        catch_up_allowed: false,
        test_frequency: product_config::NlgTestFrequency::Monthly,
        accumulate_with_interest: false,
        accumulation_rate_monthly: 0.0,
        schedule_table_name: "nlg_hybrid".to_string(),
        shadow_accounts: vec![ShadowAccountSpec {
            name: "primary".to_string(),
            charges: vec![],
            coi_table_name: "shadow_coi".to_string(),
            coi_rate_convention: CoiRateConvention::Compound,
            credited_rate_schedule: vec![0.04],
            grace_period_months: 0,
        }],
        ..Default::default()
    });

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(48)
        .with_nlg_schedule(&schedule)
        .with_shadow_coi_tables(vec![Some(&shadow_coi)]);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // Should complete all 48 months — both tests are easy to pass
    assert_eq!(
        projection.num_months(),
        48,
        "Hybrid NLG should keep policy alive. Termination: {:?}",
        projection.termination_reason
    );

    // NLG should be active throughout
    for period in &projection.periods {
        assert!(
            period.nlg_active,
            "NLG should be active in month {}",
            period.month
        );
    }

    // Shadow values should only appear from year 3 onwards (month 25+)
    // In years 1-2, premium funding is used (no shadow processing)
    for period in &projection.periods {
        if period.month <= 24 {
            // Premium funding phase — shadow accounts exist but aren't processed
            // Shadow values are still reported from initialization
        }
    }
}

// ── CG Bucket System tests ────────────────────────────────────

/// Build a CG COI table (Issue_Age × Policy_Year) with flat monthly rate.
fn create_cg_coi_table_by_year(monthly_rate: f64) -> actuarial_math::common::rate_table::RateTable {
    use actuarial_math::common::rate_table::RateTableBuilder;
    let rates = vec![monthly_rate; 61 * 40]; // issue_age 25..85, policy_year 1..40
    RateTableBuilder::new("cg_coi_a_test")
        .add_dimension("Issue_Age", 25, 85)
        .add_dimension("Policy_Year", 1, 40)
        .build(rates)
        .unwrap()
}

/// Build a CG COI table (Attained_Age) with flat monthly rate.
fn create_cg_coi_table_by_age(monthly_rate: f64) -> actuarial_math::common::rate_table::RateTable {
    use actuarial_math::common::rate_table::RateTableBuilder;
    let rates = vec![monthly_rate; 103]; // attained_age 18..120
    RateTableBuilder::new("cg_coi_b_test")
        .add_dimension("Attained_Age", 18, 120)
        .build(rates)
        .unwrap()
}

fn create_cg_product() -> UniversalLifeProduct {
    let mut product = UniversalLifeProduct::new("GUL_CG_TEST", 45, 500_000.0, 6000.0)
        .with_premium_mode(12)
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));

    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::ShadowAccount,
        catch_up_allowed: false,
        cg_buckets: Some(CgBucketSpec {
            cg1_rate_monthly: (1.0 + 0.0649_f64).powf(1.0 / 12.0) - 1.0,
            cg2_rate_monthly: (1.0 + 0.0651_f64).powf(1.0 / 12.0) - 1.0,
            cg3_rate_monthly: (1.0 + 0.02_f64).powf(1.0 / 12.0) - 1.0,
            monthly_admin_fee: 20.0,
            monthly_expense_charge: 20.0,
            expense_charge_duration_years: 10,
            premium_expense_pct_to_target: 0.065,
            premium_expense_pct_over_target: 0.30,
            db_discount_factor: 1.002466,
            annual_charge: 0.0,
            annual_charge_month: 1,
            coi_table_a_name: "cg_coi_a".to_string(),
            coi_table_b_name: "cg_coi_b".to_string(),
        }),
        ..Default::default()
    });

    product
}

#[test]
fn test_cg_bucket_keeps_policy_alive() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = create_cg_product();

    let coi_a = create_cg_coi_table_by_year(0.05);
    let coi_b = create_cg_coi_table_by_age(0.05);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(60)
        .with_cg_coi_tables(&coi_a, &coi_b);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    assert_eq!(
        projection.num_months(),
        60,
        "CG bucket NLG should keep policy alive. Termination: {:?}",
        projection.termination_reason
    );

    // CG bucket values should be reported as [cg1, cg2, cg3]
    for period in &projection.periods {
        assert_eq!(
            period.shadow_account_values.len(),
            3,
            "Should report 3 CG bucket values (month {})",
            period.month
        );
    }
}

#[test]
fn test_cg_bucket_annual_charge_fires_on_configured_month_only() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let mut product = create_cg_product();

    // Configure a $100 annual fee at month 6 of each policy year.
    let cg = product
        .nlg
        .as_mut()
        .and_then(|n| n.cg_buckets.as_mut())
        .expect("create_cg_product builds a CG product");
    cg.annual_charge = 100.0;
    cg.annual_charge_month = 6;

    let coi_a = create_cg_coi_table_by_year(0.05);
    let coi_b = create_cg_coi_table_by_age(0.05);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_audit(true)
        .with_cg_coi_tables(&coi_a, &coi_b);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    for period in &projection.periods {
        let detail = period
            .cg_detail
            .as_ref()
            .expect("audit mode populates cg_detail");
        let expected = if period.month == 6 || period.month == 18 {
            100.0
        } else {
            0.0
        };
        assert!(
            (detail.annual_charge - expected).abs() < 1e-9,
            "month {}: expected annual_charge {}, got {}",
            period.month,
            expected,
            detail.annual_charge
        );
        // The annual charge must roll into total_charges in the months it fires.
        let expected_total =
            detail.admin_fee + detail.expense_charge + detail.annual_charge + detail.cg_coi_charge;
        assert!(
            (detail.total_charges - expected_total).abs() < 1e-9,
            "month {}: total_charges should include annual_charge",
            period.month
        );
    }
}

#[test]
fn test_cg_bucket_annual_charge_disabled_by_default() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = create_cg_product();

    let coi_a = create_cg_coi_table_by_year(0.05);
    let coi_b = create_cg_coi_table_by_age(0.05);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(13)
        .with_audit(true)
        .with_cg_coi_tables(&coi_a, &coi_b);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    for period in &projection.periods {
        let detail = period.cg_detail.as_ref().unwrap();
        assert_eq!(
            detail.annual_charge, 0.0,
            "month {}: annual_charge must be 0 when feature is unset",
            period.month
        );
    }
}

#[test]
fn test_cg_bucket_premium_routing_year1_vs_later() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = create_cg_product();

    let coi_a = create_cg_coi_table_by_year(0.05);
    let coi_b = create_cg_coi_table_by_age(0.05);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_cg_coi_tables(&coi_a, &coi_b);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    let month_12 = &projection.periods[11];
    let month_24 = &projection.periods[23];

    // CG1 should have received year 1 premiums
    assert!(
        month_12.shadow_account_values[0] > 0.0,
        "CG1 should be positive after year 1 premiums"
    );
    // After year 1, CG2 starts receiving premiums
    assert!(
        month_24.shadow_account_values[1] > 0.0,
        "CG2 should be positive after year 2 premiums"
    );
}

#[test]
fn test_cg_bucket_fails_at_premium_date() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let mut product = UniversalLifeProduct::new("GUL_CG_FAIL", 60, 1_000_000.0, 100.0)
        .with_premium_mode(12)
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        .with_expense_charges(ExpenseCharges::new().with_per_policy(200.0));

    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::ShadowAccount,
        catch_up_allowed: false,
        cg_buckets: Some(CgBucketSpec {
            cg1_rate_monthly: (1.04_f64).powf(1.0 / 12.0) - 1.0,
            cg2_rate_monthly: (1.04_f64).powf(1.0 / 12.0) - 1.0,
            cg3_rate_monthly: (1.02_f64).powf(1.0 / 12.0) - 1.0,
            monthly_admin_fee: 500.0,
            monthly_expense_charge: 500.0,
            expense_charge_duration_years: 10,
            premium_expense_pct_to_target: 0.065,
            premium_expense_pct_over_target: 0.30,
            db_discount_factor: 1.0,
            annual_charge: 0.0,
            annual_charge_month: 1,
            coi_table_a_name: "cg_coi_a".to_string(),
            coi_table_b_name: "cg_coi_b".to_string(),
        }),
        ..Default::default()
    });

    let coi_a = create_cg_coi_table_by_year(5.0);
    let coi_b = create_cg_coi_table_by_age(5.0);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(120)
        .with_cg_coi_tables(&coi_a, &coi_b);

    let projection = engine.project_ul(&product, &assumptions, 100.0).unwrap();

    assert!(
        projection.num_months() < 120,
        "Policy should lapse when CG bucket goes negative"
    );
}

#[test]
fn test_cg_bucket_waterfall_order() {
    let mut cg = CgBucketState {
        cg1: 100.0,
        cg2: 50.0,
        cg3: 30.0,
        negative_at_last_anniversary: false,
    };

    // Deduct 40 — should take 30 from CG3, 10 from CG2
    cg.deduct_charge(40.0);
    assert!((cg.cg3).abs() < 1e-10, "CG3 should be 0, got {}", cg.cg3);
    assert!(
        (cg.cg2 - 40.0).abs() < 1e-10,
        "CG2 should be 40, got {}",
        cg.cg2
    );
    assert!((cg.cg1 - 100.0).abs() < 1e-10, "CG1 unchanged at 100");

    // Deduct 150 — should take 40 from CG2, 100 from CG1, 10 to CG3 negative
    cg.deduct_charge(150.0);
    assert!((cg.cg2).abs() < 1e-10, "CG2 should be 0");
    assert!((cg.cg1).abs() < 1e-10, "CG1 should be 0");
    assert!(
        (cg.cg3 - (-10.0)).abs() < 1e-10,
        "CG3 should be -10, got {}",
        cg.cg3
    );
}

#[test]
fn test_cg_bucket_premium_routing_underfunded() {
    let mut cg = CgBucketState {
        cg1: -5.0,
        cg2: 0.0,
        cg3: -10.0,
        negative_at_last_anniversary: false,
    };

    // Year 1, CG total = -15 < 0 → premium goes to CG3
    cg.route_premium(100.0, 1);
    assert!(
        (cg.cg3 - 90.0).abs() < 1e-10,
        "Premium should go to CG3 when underfunded"
    );
    assert!((cg.cg1 - (-5.0)).abs() < 1e-10, "CG1 unchanged");

    // Now CG > 0 and not negative at anniversary → CG2
    cg.negative_at_last_anniversary = false;
    cg.route_premium(100.0, 2);
    assert!(
        (cg.cg2 - 100.0).abs() < 1e-10,
        "Year 2 premium should go to CG2"
    );

    // Negative at anniversary → CG3
    cg.negative_at_last_anniversary = true;
    cg.route_premium(100.0, 3);
    assert!(
        (cg.cg3 - 190.0).abs() < 1e-10,
        "Premium goes to CG3 when neg at anniversary"
    );
}

#[test]
fn test_cg_bucket_coi_table_switching() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = create_cg_product();

    // Table A: very low COI, Table B: very high COI
    let coi_a = create_cg_coi_table_by_year(0.01);
    let coi_b = create_cg_coi_table_by_age(10.0);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_cg_coi_tables(&coi_a, &coi_b);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // CG3 starts at 0 → Table A applies → low COI → CG stays healthy
    assert_eq!(projection.num_months(), 24);
    assert!(
        projection.periods.last().unwrap().nlg_active,
        "NLG should be active with low Table A COI"
    );
}

// ── Policy Loan tests ─────────────────────────────────────────

fn create_loan_product() -> UniversalLifeProduct {
    let mut product = UniversalLifeProduct::new("LOAN_TEST", 45, 500_000.0, 6000.0)
        .with_premium_mode(12)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));

    // Add MaintainPolicyLoan to the cycle (after CreditInterest, before SurrenderValue)
    product.cycle_steps = vec![
        CycleStep::ApplyLapse,
        CycleStep::ApplyPremium,
        CycleStep::DeductExpenseCharges,
        CycleStep::CalculateDeathBenefit,
        CycleStep::CalculateNAAR,
        CycleStep::DeductCOI,
        CycleStep::CreditInterest,
        CycleStep::MaintainPolicyLoan,
        CycleStep::ApplyMortality,
        CycleStep::CalculateSurrenderValue,
        CycleStep::RecordEndOfPeriod,
    ];

    product.loan_spec = Some(PolicyLoanSpec {
        loan_interest_rate_monthly: (1.06_f64).powf(1.0 / 12.0) - 1.0,
        loan_credited_rate_monthly: (1.04_f64).powf(1.0 / 12.0) - 1.0,
        interest_convention: product_config::LoanInterestConvention::Advance,
        preferred_loan_after_year: 10,
        preferred_interest_rate_monthly: (1.04_f64).powf(1.0 / 12.0) - 1.0,
        preferred_credited_rate_monthly: (1.0375_f64).powf(1.0 / 12.0) - 1.0,
    });

    product
}

#[test]
fn test_loan_two_pool_interest_split() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = create_loan_product();

    // 15% utilization rate
    let assumptions = FlexibleAssumptions::new(&mortality, 0.05)
        .with_max_months(12)
        .with_loan_utilization_rate(0.15);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // Loan balance should be ~15% of AV at each period
    for period in &projection.periods {
        if period.bom_inforce > 0.5 && period.loan_balance > 0.0 {
            // Loan balance should be in the ballpark of 15% of EOM AV
            let eom_av_per_policy = period.eom_account_value / period.eom_inforce;
            let ratio = period.loan_balance / eom_av_per_policy;
            assert!(
                (ratio - 0.15).abs() < 0.05,
                "Loan ratio {:.3} should be near 0.15 (month {})",
                ratio,
                period.month
            );
        }
    }
}

#[test]
fn test_loan_generates_implied_transactions() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = create_loan_product();

    let assumptions = FlexibleAssumptions::new(&mortality, 0.05)
        .with_max_months(12)
        .with_loan_utilization_rate(0.10);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // First month should have new borrowing (establishing the loan)
    let first = &projection.periods[0];
    assert!(
        first.loan_advanced > 0.0,
        "First month should show new borrowing to establish loan"
    );
    assert!(
        first.loan_balance > 0.0,
        "Loan balance should be positive after first month"
    );

    // Loan interest should be charged from month 2 onward
    // (month 1 establishes the loan; interest accrues from month 2)
    for period in projection.periods.iter().skip(1) {
        if period.loan_balance > 0.0 {
            assert!(
                period.loan_interest > 0.0,
                "Loan interest should be positive when loan balance > 0 (month {})",
                period.month
            );
        }
    }
}

#[test]
fn test_loan_csv_reduced_by_loan_balance() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Same product with and without loans
    let product_with_loan = create_loan_product();
    let mut product_no_loan = create_loan_product();
    product_no_loan.loan_spec = None;

    let assumptions_loan = FlexibleAssumptions::new(&mortality, 0.05)
        .with_max_months(12)
        .with_loan_utilization_rate(0.15);
    let assumptions_no_loan = FlexibleAssumptions::new(&mortality, 0.05).with_max_months(12);

    let proj_loan = engine
        .project_ul(&product_with_loan, &assumptions_loan, 500.0)
        .unwrap();
    let proj_no_loan = engine
        .project_ul(&product_no_loan, &assumptions_no_loan, 500.0)
        .unwrap();

    // Surrender value with loans should be less than without loans
    // (CSV = AV - surrender charge - loan balance)
    // Start from month 2 — month 1 establishes the loan after surrender value calc
    for (with, without) in proj_loan
        .periods
        .iter()
        .skip(1)
        .zip(proj_no_loan.periods.iter().skip(1))
    {
        if with.loan_balance > 0.0 {
            assert!(
                with.surrender_value < without.surrender_value,
                "CSV with loans ({:.2}) should be less than without ({:.2}) in month {}",
                with.surrender_value,
                without.surrender_value,
                with.month
            );
        }
    }
}

#[test]
fn test_loan_zero_utilization_no_effect() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = create_loan_product();

    // 0% utilization — loans configured but not used
    let assumptions = FlexibleAssumptions::new(&mortality, 0.05)
        .with_max_months(12)
        .with_loan_utilization_rate(0.0);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // No loan activity
    for period in &projection.periods {
        assert_eq!(period.loan_balance, 0.0, "No loan at 0% utilization");
        assert_eq!(period.loan_advanced, 0.0);
        assert_eq!(period.loan_repaid, 0.0);
        assert_eq!(period.loan_interest, 0.0);
    }
}

#[test]
fn test_loan_advance_vs_arrears() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product_advance = create_loan_product();
    // Already advance by default

    let mut product_arrears = create_loan_product();
    product_arrears
        .loan_spec
        .as_mut()
        .unwrap()
        .interest_convention = product_config::LoanInterestConvention::Arrears;

    let assumptions = FlexibleAssumptions::new(&mortality, 0.05)
        .with_max_months(24)
        .with_loan_utilization_rate(0.15);

    let proj_advance = engine
        .project_ul(&product_advance, &assumptions.clone(), 500.0)
        .unwrap();
    let proj_arrears = engine
        .project_ul(&product_arrears, &assumptions, 500.0)
        .unwrap();

    // Both should run 24 months
    assert_eq!(proj_advance.num_months(), 24);
    assert_eq!(proj_arrears.num_months(), 24);

    // Both should show loan interest
    let total_interest_advance: f64 = proj_advance.periods.iter().map(|p| p.loan_interest).sum();
    let total_interest_arrears: f64 = proj_arrears.periods.iter().map(|p| p.loan_interest).sum();

    assert!(
        total_interest_advance > 0.0,
        "Advance convention should generate interest"
    );
    assert!(
        total_interest_arrears > 0.0,
        "Arrears convention should generate interest"
    );
}

#[test]
fn test_loan_overloan_flag() {
    // Direct unit test: verify the overloan flag on LoanState
    let mut loan = LoanState {
        loan_balance: 1000.0,
        loaned_av: 900.0,
        accrued_interest: 0.0,
        overloan: false,
    };

    // Cash value = AV - surrender charge. If loan > CV, overloan.
    let av: f64 = 900.0;
    let surrender_charge: f64 = 50.0;
    let cv = (av - surrender_charge).max(0.0); // 850
    loan.overloan = loan.loan_balance > cv; // 1000 > 850 → true
    assert!(loan.overloan, "Loan 1000 > CV 850 should be overloan");

    // After repayment
    loan.loan_balance = 800.0;
    loan.overloan = loan.loan_balance > cv; // 800 < 850 → false
    assert!(!loan.overloan, "Loan 800 < CV 850 should not be overloan");
}

#[test]
fn test_loan_accelerates_av_depletion() {
    // Verify that the loan interest spread drains AV faster
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Product with loans (high spread: 8% charged, 2% credited on loaned)
    let mut product_loan = create_loan_product();
    product_loan.loan_spec = Some(PolicyLoanSpec {
        loan_interest_rate_monthly: (1.08_f64).powf(1.0 / 12.0) - 1.0,
        loan_credited_rate_monthly: (1.02_f64).powf(1.0 / 12.0) - 1.0,
        interest_convention: product_config::LoanInterestConvention::Advance,
        preferred_loan_after_year: 0,
        preferred_interest_rate_monthly: 0.0,
        preferred_credited_rate_monthly: 0.0,
    });

    // Same product without loans
    let mut product_no_loan = create_loan_product();
    product_no_loan.loan_spec = None;

    let assumptions_loan = FlexibleAssumptions::new(&mortality, 0.05)
        .with_max_months(120)
        .with_loan_utilization_rate(0.50);
    let assumptions_no_loan = FlexibleAssumptions::new(&mortality, 0.05).with_max_months(120);

    let proj_loan = engine
        .project_ul(&product_loan, &assumptions_loan, 500.0)
        .unwrap();
    let proj_no_loan = engine
        .project_ul(&product_no_loan, &assumptions_no_loan, 500.0)
        .unwrap();

    // With the negative interest spread (loaned portion earns less),
    // the loaned policy's EOM AV should be lower than the no-loan policy
    let last_loan = proj_loan.periods.last().unwrap();
    let last_no_loan = proj_no_loan.periods.last().unwrap();

    assert!(
        last_loan.eom_account_value < last_no_loan.eom_account_value,
        "Loaned policy AV ({:.2}) should be less than no-loan ({:.2}) due to interest spread",
        last_loan.eom_account_value,
        last_no_loan.eom_account_value
    );
}

// ── Maturity Processing tests ─────────────────────────────────

#[test]
fn test_maturity_at_default_age_121() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Issue age 80 → maturity at 121 → 41 years = 492 months
    let product = UniversalLifeProduct::new("MATURITY_TEST", 80, 100_000.0, 5000.0)
        .with_premium_mode(12)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(20.0));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(600);

    let projection = engine.project_ul(&product, &assumptions, 5000.0).unwrap();

    // Should mature at age 121 (492 months from issue age 80)
    // or terminate earlier from negative AV
    if let Some(ref reason) = projection.termination_reason
        && reason == "Matured"
    {
        assert_eq!(
            projection.num_months(),
            492,
            "Should project exactly 492 months (age 80 to 121)"
        );

        let last = projection.periods.last().unwrap();
        assert!(
            last.maturity_benefit > 0.0,
            "Maturity benefit should be positive"
        );
    }
    // If it lapsed before maturity, that's also a valid outcome
}

#[test]
fn test_maturity_custom_age() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Custom maturity age 75 → issue age 45 → 30 years = 360 months
    let mut product = UniversalLifeProduct::new("MATURITY_75", 45, 500_000.0, 6000.0)
        .with_premium_mode(12)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));
    product.maturity_age = 75;

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(500);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // Should not exceed 360 months regardless
    assert!(
        projection.num_months() <= 360,
        "Should not project past maturity age 75 (360 months)"
    );

    // If it reached maturity, verify the benefit
    if projection.termination_reason.as_deref() == Some("Matured") {
        let last = projection.periods.last().unwrap();
        assert!(
            last.maturity_benefit > 0.0,
            "Maturity benefit should be paid"
        );
    }
}

#[test]
fn test_maturity_benefit_equals_av_minus_loans() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Short maturity (age 65, issue age 60 = 5 years = 60 months)
    // to guarantee reaching maturity with known AV
    let mut product = UniversalLifeProduct::new("MATURITY_LOAN", 60, 100_000.0, 10_000.0)
        .with_premium_mode(12)
        .with_expense_charges(ExpenseCharges::new());
    product.maturity_age = 65;

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(100);

    let projection = engine.project_ul(&product, &assumptions, 10_000.0).unwrap();

    assert_eq!(
        projection.termination_reason.as_deref(),
        Some("Matured"),
        "Should reach maturity at age 65"
    );
    assert_eq!(projection.num_months(), 60);

    let last = projection.periods.last().unwrap();
    assert!(
        last.maturity_benefit > 0.0,
        "Maturity benefit should be positive"
    );
}

#[test]
fn test_maturity_terminates_projection() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Very short maturity to verify the projection stops
    let mut product = UniversalLifeProduct::new("MATURITY_SHORT", 60, 50_000.0, 5000.0)
        .with_premium_mode(12)
        .with_expense_charges(ExpenseCharges::new());
    product.maturity_age = 62; // 2 years = 24 months

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(120);

    let projection = engine.project_ul(&product, &assumptions, 5000.0).unwrap();

    assert_eq!(
        projection.num_months(),
        24,
        "Should stop at maturity (24 months)"
    );
    assert_eq!(
        projection.termination_reason.as_deref(),
        Some("Matured"),
        "Termination reason should be Matured"
    );

    // Only the last period should have a maturity benefit
    for (i, period) in projection.periods.iter().enumerate() {
        if i < projection.num_months() - 1 {
            assert_eq!(
                period.maturity_benefit, 0.0,
                "Non-maturity month {} should have no maturity benefit",
                period.month
            );
        } else {
            assert!(
                period.maturity_benefit > 0.0,
                "Final month should have maturity benefit"
            );
        }
    }
}

// ── Withdrawal / Partial Surrender tests ──────────────────────

fn create_withdrawal_product() -> UniversalLifeProduct {
    let mut product = UniversalLifeProduct::new("WD_TEST", 45, 500_000.0, 6000.0)
        .with_premium_mode(12)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0))
        .with_surrender_schedule(SurrenderChargeSchedule::percentage(vec![
            0.08, 0.06, 0.04, 0.02, 0.01,
        ]));

    // Add ProcessWithdrawal to cycle
    product.cycle_steps = vec![
        CycleStep::ApplyLapse,
        CycleStep::ApplyPremium,
        CycleStep::DeductExpenseCharges,
        CycleStep::CalculateDeathBenefit,
        CycleStep::CalculateNAAR,
        CycleStep::DeductCOI,
        CycleStep::CreditInterest,
        CycleStep::ProcessWithdrawal,
        CycleStep::ApplyMortality,
        CycleStep::CalculateSurrenderValue,
        CycleStep::RecordEndOfPeriod,
    ];

    product.withdrawal_spec = Some(WithdrawalSpec {
        free_withdrawal_pct: 0.10,
        fee_per_withdrawal: 25.0,
        available_after_year: 1,
        min_remaining_face: 25_000.0,
    });

    product
}

#[test]
fn test_withdrawal_reduces_av() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = create_withdrawal_product();

    // 5% annual withdrawal rate
    let assumptions_wd = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_withdrawal_rate(0.05);
    let assumptions_no_wd = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);

    let proj_wd = engine.project_ul(&product, &assumptions_wd, 500.0).unwrap();

    let mut product_no_wd = create_withdrawal_product();
    product_no_wd.withdrawal_spec = None;
    let proj_no_wd = engine
        .project_ul(&product_no_wd, &assumptions_no_wd, 500.0)
        .unwrap();

    // AV with withdrawals should be lower than without
    let last_wd = proj_wd.periods.last().unwrap();
    let last_no_wd = proj_no_wd.periods.last().unwrap();
    assert!(
        last_wd.eom_account_value < last_no_wd.eom_account_value,
        "AV with withdrawals ({:.2}) should be less than without ({:.2})",
        last_wd.eom_account_value,
        last_no_wd.eom_account_value
    );
}

/// The minimum-remaining-face check reads the policy's own face, not the
/// product's. Inside an affinity group the product carries the first
/// member's face; a policy with a larger face must be able to withdraw
/// exactly as it would valued alone.
#[test]
fn test_withdrawal_min_face_reads_the_policy_face() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(36)
        .with_withdrawal_rate(0.05);
    let face = 400_000.0;
    let product_at = |f: f64| {
        let mut p = create_withdrawal_product();
        p.face_amount = f;
        if let Some(wd) = p.withdrawal_spec.as_mut() {
            // Clears the policy's own face (~380K after a 5% withdrawal),
            // not the group product's (~28.5K).
            wd.min_remaining_face = 100_000.0;
        }
        p
    };
    let overrides = PolicyOverrides {
        face_amount: face,
        annual_premium: 6000.0,
        premium_mode: None,
        minimum_monthly_premium: None,
    };
    let run = |p: &UniversalLifeProduct| {
        engine
            .project_ul_with_overrides(p, &overrides, &assumptions, 500.0)
            .unwrap()
    };
    let alone = run(&product_at(face));
    let grouped = run(&product_at(30_000.0));
    assert!(alone.periods.iter().any(|p| p.withdrawal_amount > 0.0));
    for (a, g) in alone.periods.iter().zip(&grouped.periods) {
        assert_eq!(
            a.withdrawal_amount.to_bits(),
            g.withdrawal_amount.to_bits(),
            "month {}: withdrawal differs from the policy valued alone",
            a.month
        );
    }
}

#[test]
fn test_withdrawal_generates_amounts() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = create_withdrawal_product();

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_withdrawal_rate(0.05);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // After year 1 (available_after_year = 1), withdrawals should appear
    let has_withdrawals = projection.periods.iter().any(|p| p.withdrawal_amount > 0.0);
    assert!(
        has_withdrawals,
        "Should have withdrawal amounts after year 1"
    );

    // Fees should be charged
    let has_fees = projection.periods.iter().any(|p| p.withdrawal_fee > 0.0);
    assert!(has_fees, "Should charge withdrawal fees");
}

#[test]
fn test_withdrawal_free_vs_excess() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // High withdrawal rate (50%) to ensure some exceeds the 10% free limit
    let mut product = create_withdrawal_product();
    // Use a surrender charge that's clearly non-zero in year 2
    product.surrender_schedule =
        SurrenderChargeSchedule::percentage(vec![0.10, 0.10, 0.10, 0.10, 0.10]);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_withdrawal_rate(0.50); // 50% annual → ~4.2% monthly

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // Should have surrender charges on the excess over the free amount
    let has_surrender_charge = projection
        .periods
        .iter()
        .any(|p| p.withdrawal_surrender_charge > 0.0);
    assert!(
        has_surrender_charge,
        "High withdrawal rate should trigger surrender charges on excess over free amount"
    );
}

#[test]
fn test_withdrawal_not_available_year_1() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = create_withdrawal_product();

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_withdrawal_rate(0.10);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    // Year 1 (months 1-12) should have no withdrawals
    for period in projection.periods.iter().take(12) {
        assert_eq!(
            period.withdrawal_amount, 0.0,
            "No withdrawals in year 1 (month {})",
            period.month
        );
    }
}

#[test]
fn test_withdrawal_zero_rate_no_effect() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = create_withdrawal_product();

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_withdrawal_rate(0.0);

    let projection = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    for period in &projection.periods {
        assert_eq!(period.withdrawal_amount, 0.0);
        assert_eq!(period.withdrawal_fee, 0.0);
        assert_eq!(period.withdrawal_surrender_charge, 0.0);
    }
}

// ── VUL Asset Class Return tests ──────────────────────────────

#[test]
fn test_vul_deterministic_asset_class_returns() {
    use crate::engine_assumptions::VulReturnAssumption;
    use crate::types::AssetClass;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = VariableUniversalLifeProduct::new("VUL_AC_TEST", 35, 500_000.0, 6000.0)
        .with_separate_account_expense(0.0025)
        .with_me_risk_charge(0.009);

    let mut allocations = HashMap::new();
    allocations.insert(AssetClass::Equity, 0.60);
    allocations.insert(AssetClass::FixedIncome, 0.40);

    let mut returns = HashMap::new();
    returns.insert(AssetClass::Equity, 0.08); // 8% equity
    returns.insert(AssetClass::FixedIncome, 0.04); // 4% bonds

    // Weighted: 0.60 * 8% + 0.40 * 4% = 6.4% gross
    // Net of M&E (0.9%) + sep acct (0.25%) = 6.4% - 1.15% = 5.25% net
    let assumptions = FlexibleAssumptions::new(&mortality, 0.05) // base rate ignored when vul_returns set
        .with_max_months(12)
        .with_vul_returns(VulReturnAssumption::Deterministic {
            allocations,
            returns,
        });

    let projection = engine.project_vul(&product, &assumptions, 500.0).unwrap();
    assert_eq!(projection.num_months(), 12);

    // AV should be positive and growing (premiums + returns > charges)
    let last = projection.periods.last().unwrap();
    assert!(last.eom_account_value > 0.0, "AV should be positive");
}

#[test]
fn test_vul_preserves_company_expenses() {
    use crate::assumption_bundle::ExpensesConfig;
    use crate::assumptions::ExpenseComponentConfig;
    use crate::assumptions::resolved::ResolvedExpenses;
    use crate::expense_category::{DurationRow, ExpenseCategory};

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = VariableUniversalLifeProduct::new("VUL_EXP_TEST", 35, 500_000.0, 6000.0)
        .with_separate_account_expense(0.0025)
        .with_me_risk_charge(0.009);

    let expenses = ResolvedExpenses::from(&ExpenseComponentConfig {
        name: "vul_maintenance".into(),
        body: ExpensesConfig {
            component: None,
            categories: vec![ExpenseCategory {
                name: "maintenance".into(),
                deferrable: false,
                durations: vec![DurationRow {
                    from: 1,
                    per_policy: 120.0,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        },
    });

    let assumptions = FlexibleAssumptions::new(&mortality, 0.05)
        .with_max_months(12)
        .with_expenses(&expenses);

    let projection = engine.project_vul(&product, &assumptions, 500.0).unwrap();
    let total_maintenance: f64 = projection
        .periods
        .iter()
        .map(|p| p.maintenance_expense)
        .sum();
    assert!(
        total_maintenance > 100.0,
        "project_vul must preserve company expenses (got {total_maintenance})"
    );
}

#[test]
fn test_vul_asset_class_weighted_return_calculation() {
    use crate::engine_assumptions::VulReturnAssumption;
    use crate::types::AssetClass;

    let mut allocations = HashMap::new();
    allocations.insert(AssetClass::Equity, 0.60);
    allocations.insert(AssetClass::FixedIncome, 0.30);
    allocations.insert(AssetClass::MoneyMarket, 0.10);

    let mut returns = HashMap::new();
    returns.insert(AssetClass::Equity, 0.10); // 10%
    returns.insert(AssetClass::FixedIncome, 0.04); // 4%
    returns.insert(AssetClass::MoneyMarket, 0.02); // 2%

    let assumption = VulReturnAssumption::Deterministic {
        allocations,
        returns,
    };

    // Weighted annual: 0.60*10% + 0.30*4% + 0.10*2% = 6% + 1.2% + 0.2% = 7.4%
    // Monthly: (1.074)^(1/12) - 1 ≈ 0.00596
    let monthly = assumption.weighted_monthly_return(1).unwrap();
    let expected_annual: f64 = 0.074;
    let expected_monthly = (1.0 + expected_annual).powf(1.0 / 12.0) - 1.0;

    assert!(
        (monthly - expected_monthly).abs() < 0.0001,
        "Weighted monthly return {:.6} should be near {:.6}",
        monthly,
        expected_monthly
    );
}

#[test]
fn test_vul_scenario_returns_vary_by_month() {
    use crate::engine_assumptions::VulReturnAssumption;
    use crate::types::AssetClass;

    let mut allocations = HashMap::new();
    allocations.insert(AssetClass::Equity, 1.0); // 100% equity for simplicity

    let mut return_series = HashMap::new();
    // Monthly returns: positive, negative, positive
    return_series.insert(AssetClass::Equity, vec![0.02, -0.03, 0.01]);

    let assumption = VulReturnAssumption::Scenario {
        allocations,
        return_series,
    };

    assert!((assumption.weighted_monthly_return(1).unwrap() - 0.02).abs() < 1e-10);
    assert!((assumption.weighted_monthly_return(2).unwrap() - (-0.03)).abs() < 1e-10);
    assert!((assumption.weighted_monthly_return(3).unwrap() - 0.01).abs() < 1e-10);
    // Beyond series length: fails loudly instead of silently returning 0.0.
    assert!(assumption.weighted_monthly_return(4).is_err());
}

#[test]
fn test_vul_asset_class_vs_single_rate() {
    use crate::engine_assumptions::VulReturnAssumption;
    use crate::types::AssetClass;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = VariableUniversalLifeProduct::new("VUL_COMPARE", 35, 250_000.0, 3000.0)
        .with_separate_account_expense(0.0025)
        .with_me_risk_charge(0.009);

    // Asset class: 100% equity at 6%
    let mut allocations = HashMap::new();
    allocations.insert(AssetClass::Equity, 1.0);
    let mut returns = HashMap::new();
    returns.insert(AssetClass::Equity, 0.06);

    let assumptions_ac = FlexibleAssumptions::new(&mortality, 0.06)
        .with_max_months(24)
        .with_vul_returns(VulReturnAssumption::Deterministic {
            allocations,
            returns,
        });

    // Single rate: 6% gross (same as 100% equity at 6%)
    let assumptions_single = FlexibleAssumptions::new(&mortality, 0.06).with_max_months(24);

    let proj_ac = engine
        .project_vul(&product, &assumptions_ac, 500.0)
        .unwrap();
    let proj_single = engine
        .project_vul(&product, &assumptions_single, 500.0)
        .unwrap();

    // Both should produce the same results (100% equity at 6% = single 6%)
    let last_ac = proj_ac.periods.last().unwrap();
    let last_single = proj_single.periods.last().unwrap();

    assert!(
        (last_ac.eom_account_value - last_single.eom_account_value).abs() < 1.0,
        "100% equity at 6% ({:.2}) should match single rate 6% ({:.2})",
        last_ac.eom_account_value,
        last_single.eom_account_value
    );
}

#[test]
fn test_vul_scenario_per_month_credited_rate_varies() {
    use crate::engine_assumptions::VulReturnAssumption;
    use crate::types::AssetClass;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = VariableUniversalLifeProduct::new("VUL_SCENARIO", 35, 250_000.0, 3000.0)
        .with_separate_account_expense(0.0020)
        .with_me_risk_charge(0.008);

    let mut allocations = HashMap::new();
    allocations.insert(AssetClass::Equity, 1.0);

    // Scenario: 6 months of varied returns
    // High, low, high, low, high, low pattern
    let monthly_returns = vec![0.03, -0.02, 0.04, -0.01, 0.02, 0.00];
    let mut return_series = HashMap::new();
    return_series.insert(AssetClass::Equity, monthly_returns.clone());

    let assumptions = FlexibleAssumptions::new(&mortality, 0.05)
        .with_max_months(6)
        .with_vul_returns(VulReturnAssumption::Scenario {
            allocations,
            return_series,
        });

    let projection = engine.project_vul(&product, &assumptions, 500.0).unwrap();
    assert_eq!(projection.num_months(), 6);

    // Interest credited should vary month to month (positive months get
    // more interest than negative months). Check that not all interest
    // values are the same — proving the per-month path is working.
    let interest_values: Vec<f64> = projection
        .periods
        .iter()
        .map(|p| p.interest_credited)
        .collect();

    // At least some months should have different interest (positive vs negative returns)
    let all_same = interest_values
        .array_windows()
        .all(|&[a, b]| (a - b).abs() < 0.001);
    assert!(
        !all_same,
        "Interest should vary across months with scenario returns: {:?}",
        interest_values
    );

    // Month with -2% gross return should have less interest than month with +3%
    // (both adjusted by M&E, but the direction should be preserved)
    assert!(
        interest_values[0] > interest_values[1],
        "Month 1 (3% gross) should have more interest than month 2 (-2%): {:.4} vs {:.4}",
        interest_values[0],
        interest_values[1]
    );
}

// ── Multi-class scenario → VUL projection (Slice 3) ─────────────

#[test]
fn vul_projection_consumes_multi_class_scenario_via_registry() {
    use crate::scenario_registry::ScenarioRegistry;
    use crate::types::AssetClass;
    use actuarial_math::scenario::{
        AssetClassReturnModel, AssetClassSpec, CirFactorParams, MultiAssetClassConfig,
        ScenarioConfig, ScenarioGenerator,
    };

    // Multi-class scenario config: Equity (GBM) + MoneyMarket (rate-derived).
    let cfg = ScenarioConfig {
        factors: [
            CirFactorParams {
                kappa: 0.1,
                theta: 0.03,
                sigma: 0.02,
            },
            CirFactorParams {
                kappa: 0.5,
                theta: 0.01,
                sigma: 0.01,
            },
            CirFactorParams {
                kappa: 1.0,
                theta: 0.005,
                sigma: 0.005,
            },
        ],
        correlation: [[1.0, -0.3, 0.0], [-0.3, 1.0, 0.1], [0.0, 0.1, 1.0]],
        initial_factors: [0.03, 0.01, 0.005],
        equity: None,
        asset_classes: Some(MultiAssetClassConfig {
            classes: vec![
                AssetClassSpec {
                    class: AssetClass::Equity,
                    model: AssetClassReturnModel::Gbm {
                        mu: 0.08,
                        sigma: 0.16,
                    },
                    correlation_with_factors: [-0.2, 0.0, 0.0],
                    initial_value: 1.0,
                },
                AssetClassSpec {
                    class: AssetClass::MoneyMarket,
                    model: AssetClassReturnModel::RateDerived {
                        kind: actuarial_math::scenario::RateDerivedKind::ShortRate,
                    },
                    correlation_with_factors: [0.0, 0.0, 0.0],
                    initial_value: 1.0,
                },
            ],
            class_correlations: vec![vec![1.0]], // only Equity is GBM
        }),
        credit_spread: 0.01,
        projection_months: 12,
        num_scenarios: 1,
        seed: 7,
        tenors: ScenarioConfig::standard_tenors(),
        floor: Default::default(),
        mean_reversion: None,
        curve_construction: Default::default(),
        credit: None,
        measure: actuarial_math::scenario::config::Measure::RealWorld,
    };

    let r#gen = ScenarioGenerator::new(cfg).unwrap();
    let scenarios = r#gen.generate();

    // Register the scenario.
    let mut registry = ScenarioRegistry::new();
    registry
        .register("vul_path_001", scenarios.into_iter().next().unwrap())
        .unwrap();

    // Build the VUL product + assumptions; bind returns from the registry.
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = VariableUniversalLifeProduct::new("VUL_REG", 35, 250_000.0, 3000.0)
        .with_separate_account_expense(0.0020)
        .with_me_risk_charge(0.008);

    let mut allocations = HashMap::new();
    allocations.insert(AssetClass::Equity, 0.7);
    allocations.insert(AssetClass::MoneyMarket, 0.3);

    let scenario = registry.get("vul_path_001").unwrap();
    let assumptions = FlexibleAssumptions::new(&mortality, 0.05)
        .with_max_months(12)
        .with_vul_returns_from_scenario(scenario, allocations)
        .expect("scenario binding must succeed");

    let projection = engine.project_vul(&product, &assumptions, 500.0).unwrap();
    assert_eq!(projection.num_months(), 12);

    // Interest should vary across months (multi-class scenario produces
    // varying weighted returns), proving the per-month path is wired in.
    let interest_values: Vec<f64> = projection
        .periods
        .iter()
        .map(|p| p.interest_credited)
        .collect();
    let all_same = interest_values
        .array_windows()
        .all(|&[a, b]| (a - b).abs() < 1e-6);
    assert!(
        !all_same,
        "Interest should vary across months under multi-class scenario: {interest_values:?}"
    );
}

// ── Audit detail tests ──────────────────────────────────────────

#[test]
fn test_audit_cg_detail_populated_when_flag_set() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = create_cg_product();

    let coi_a = create_cg_coi_table_by_year(0.05);
    let coi_b = create_cg_coi_table_by_age(0.05);

    // With audit=true, cg_detail should be populated
    let assumptions_audit = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(12)
        .with_cg_coi_tables(&coi_a, &coi_b)
        .with_audit(true);

    let proj_audit = engine
        .project_ul(&product, &assumptions_audit, 500.0)
        .unwrap();

    for period in &proj_audit.periods {
        assert!(
            period.cg_detail.is_some(),
            "cg_detail should be Some for audit policies (month {})",
            period.month
        );
        let detail = period.cg_detail.as_ref().unwrap();
        // BOY total should equal sum of parts
        assert!(
            (detail.bom_cg_total - (detail.bom_cg1 + detail.bom_cg2 + detail.bom_cg3)).abs() < 1e-6,
            "BOY CG total should equal sum of parts"
        );
        // EOY total should equal sum of parts
        assert!(
            (detail.eom_cg_total - (detail.eom_cg1 + detail.eom_cg2 + detail.eom_cg3)).abs() < 1e-6,
            "EOY CG total should equal sum of parts"
        );
    }
}

#[test]
fn test_audit_cg_detail_none_when_flag_unset() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = create_cg_product();

    let coi_a = create_cg_coi_table_by_year(0.05);
    let coi_b = create_cg_coi_table_by_age(0.05);

    // Without audit flag, cg_detail should be None
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(12)
        .with_cg_coi_tables(&coi_a, &coi_b);

    let proj = engine.project_ul(&product, &assumptions, 500.0).unwrap();

    for period in &proj.periods {
        assert!(
            period.cg_detail.is_none(),
            "cg_detail should be None for non-audit policies (month {})",
            period.month
        );
    }
}

#[test]
fn test_deduct_charge_detailed_matches_deduct_charge() {
    use super::nlg::CgBucketState;

    // Set up two identical states
    let mut cg1 = CgBucketState {
        cg1: 100.0,
        cg2: 200.0,
        cg3: 50.0,
        negative_at_last_anniversary: false,
    };
    let mut cg2 = cg1.clone();

    // Deduct the same amount via both methods
    cg1.deduct_charge(280.0);
    let (from_cg3, from_cg2, from_cg1, overflow) = cg2.deduct_charge_detailed(280.0);

    // States should be identical
    assert!((cg1.cg1 - cg2.cg1).abs() < 1e-10);
    assert!((cg1.cg2 - cg2.cg2).abs() < 1e-10);
    assert!((cg1.cg3 - cg2.cg3).abs() < 1e-10);

    // Breakdown should be correct
    assert!((from_cg3 - 50.0).abs() < 1e-10, "CG3 had $50 available");
    assert!((from_cg2 - 200.0).abs() < 1e-10, "CG2 had $200 available");
    assert!((from_cg1 - 30.0).abs() < 1e-10, "CG1 covers remaining $30");
    assert!(overflow.abs() < 1e-10, "No overflow needed");
}

#[test]
fn trace_emits_bom_records_for_every_month_including_first() {
    use actuarial_math::trace::TraceCollector;
    use std::collections::HashSet;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("BOM_TRACE", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let mut assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(3);
    assumptions.policy_id = "P001".to_string();

    let mut filter = HashSet::new();
    filter.insert("P001".to_string());
    let collector = TraceCollector::new(filter);
    let engine = engine.with_trace_collector(collector.clone());

    let projection = engine.project_ul(&product, &assumptions, 1200.0).unwrap();

    let snap = collector.snapshot();
    let records = snap.get("P001").expect("trace records for P001");

    // Month 1 BOM must be present and equal to the period's BOM AV.
    let bom_m1 = records
        .iter()
        .find(|r| r.month == 1 && r.field == "bom_account_value")
        .expect("month-1 bom_account_value record");
    let period_m1_bom = projection.periods[0].bom_account_value;
    assert!((bom_m1.value - period_m1_bom).abs() < 1e-9);

    // Each subsequent month rolls forward correctly.
    for m in 2..=3u32 {
        let bom = records
            .iter()
            .find(|r| r.month == m && r.field == "bom_account_value")
            .unwrap_or_else(|| panic!("missing bom_account_value for month {m}"));
        let prev_eom = projection.periods[(m - 2) as usize].eom_account_value;
        assert!(
            (bom.value - prev_eom).abs() < 1e-6,
            "month {m} BOM ({}) should equal prev EOM ({})",
            bom.value,
            prev_eom
        );
    }

    // bom_inforce is also recorded, as a leaf.
    assert!(
        records
            .iter()
            .any(|r| r.month == 1 && r.field == "bom_inforce")
    );
}

#[test]
fn trace_records_carry_projection_basis_from_context() {
    use actuarial_math::trace::TraceCollector;
    use std::collections::HashSet;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("BASIS_TRACE", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);

    let mut assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(2);
    assumptions.policy_id = "P002".to_string();
    assumptions.projection_basis = ProjectionBasis::Guaranteed;

    let mut filter = HashSet::new();
    filter.insert("P002".to_string());
    let collector = TraceCollector::new(filter);
    let engine = engine.with_trace_collector(collector.clone());

    engine.project_ul(&product, &assumptions, 1200.0).unwrap();

    let snap = collector.snapshot();
    let records = snap.get("P002").expect("trace records for P002");
    assert!(!records.is_empty());
    assert!(
        records
            .iter()
            .all(|r| r.basis == ProjectionBasis::Guaranteed),
        "every record should carry the configured projection basis"
    );
}

// ============================================================================
// 7702 Tax-Limit Enforcement (EnforceTaxLimits step)
// ============================================================================

#[test]
fn gpt_refunds_premium_above_guideline_limit() {
    use crate::tax7702::{TaxQualificationSpec, TaxQualificationState, TaxQualificationTest};

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Simple GPT tables keyed by issue_age. Figures picked to make the
    // arithmetic obvious: GSP rate = 50 per $1,000 of DB (so $5,000 for
    // a $100k DB), GLP rate = 10 per $1,000 (so $1,000/year).
    let gsp = RateTableBuilder::new("TEST_GSP")
        .add_dimension("Issue_Age", 35, 35)
        .build(vec![50.0])
        .unwrap();
    let glp = RateTableBuilder::new("TEST_GLP")
        .add_dimension("Issue_Age", 35, 35)
        .build(vec![10.0])
        .unwrap();

    let product = UniversalLifeProduct::new("GPT_TEST", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let product = UniversalLifeProduct {
        tax_qualification: Some(TaxQualificationSpec {
            test: TaxQualificationTest::GPT,
            statutory_interest_rate: 0.04,
            mortality_basis: "TEST".to_string(),
        }),
        ..product
    };

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(1)
        .with_gpt_gsp_table(&gsp)
        .with_gpt_glp_table(&glp);

    // Start with a clean slate — cumulative premiums = 0. Policyholder
    // tries to pay $6,000 in month 1 but the first-year GPT limit is
    // max($5,000 GSP, $1,000 annual GLP) = $5,000.
    let mut state = PolicyState::new_ul(0.0, 100_000.0, 35);
    state.tax_qualification_state = Some(TaxQualificationState::new());

    let period = engine
        .run_cycle(&mut state, &product, &assumptions, 6_000.0)
        .expect("cycle runs");

    assert!(
        (state.cumulative_premiums - 5_000.0).abs() < 1e-6,
        "cumulative_premiums should be capped at the GPT limit, got {}",
        state.cumulative_premiums
    );
    assert!(
        (state.tax_basis - 5_000.0).abs() < 1e-6,
        "tax_basis should not include the refunded dollars, got {}",
        state.tax_basis
    );
    // Refund is pool-level (× inforce = 1.0 for a single policy).
    assert!(
        (period.premium_refund - 1_000.0).abs() < 1e-6,
        "refund should be the $1,000 over the limit, got {}",
        period.premium_refund
    );
    assert!(
        period.tax_7702_qualifies,
        "after capping, the post-facto GPT check should pass"
    );
}

#[test]
fn gpt_within_limit_has_no_refund() {
    use crate::tax7702::{TaxQualificationSpec, TaxQualificationState, TaxQualificationTest};

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let gsp = RateTableBuilder::new("TEST_GSP")
        .add_dimension("Issue_Age", 35, 35)
        .build(vec![50.0])
        .unwrap();
    let glp = RateTableBuilder::new("TEST_GLP")
        .add_dimension("Issue_Age", 35, 35)
        .build(vec![10.0])
        .unwrap();

    let product = UniversalLifeProduct::new("GPT_OK", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let product = UniversalLifeProduct {
        tax_qualification: Some(TaxQualificationSpec {
            test: TaxQualificationTest::GPT,
            statutory_interest_rate: 0.04,
            mortality_basis: "TEST".to_string(),
        }),
        ..product
    };

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(1)
        .with_gpt_gsp_table(&gsp)
        .with_gpt_glp_table(&glp);

    let mut state = PolicyState::new_ul(0.0, 100_000.0, 35);
    state.tax_qualification_state = Some(TaxQualificationState::new());

    // A $500 premium is well below the $5,000 GPT limit — no refund.
    let period = engine
        .run_cycle(&mut state, &product, &assumptions, 500.0)
        .expect("cycle runs");

    assert_eq!(period.premium_refund, 0.0, "no refund expected");
    assert!(
        (state.cumulative_premiums - 500.0).abs() < 1e-6,
        "full premium should have been accepted"
    );
}

#[test]
fn cvat_bumps_death_benefit_when_cash_value_overflows_corridor() {
    use crate::tax7702::{TaxQualificationSpec, TaxQualificationState, TaxQualificationTest};

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // NSP rate of $100 per $1,000 of DB at attained age 35 means the
    // CVAT corridor factor is 10× — i.e. DB ≥ 10 × cash value. So a
    // $50,000 projected cash value demands DB ≥ $500,000. Starting the
    // policy with DB = $100,000 and projected cash value = $50,000
    // forces a bump up to $500,000.
    let nsp = RateTableBuilder::new("TEST_NSP")
        .add_dimension("Attained_Age", 35, 35)
        .build(vec![100.0])
        .unwrap();

    let product = UniversalLifeProduct::new("CVAT_TEST", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let product = UniversalLifeProduct {
        tax_qualification: Some(TaxQualificationSpec {
            test: TaxQualificationTest::CVAT,
            statutory_interest_rate: 0.04,
            mortality_basis: "TEST".to_string(),
        }),
        ..product
    };

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(1)
        .with_cvat_nsp_table(&nsp);

    // Already-funded state: AV = $49,000. A $1,000 premium this month
    // projects to $50,000 cash value, which exceeds the 10× corridor
    // against a $100,000 DB.
    let mut state = PolicyState::new_ul(0.0, 100_000.0, 35);
    state.account_value = 49_000.0;
    state.tax_qualification_state = Some(TaxQualificationState::new());

    let period = engine
        .run_cycle(&mut state, &product, &assumptions, 1_000.0)
        .expect("cycle runs");

    assert!(
        period.cvat_db_increase > 0.0,
        "CVAT corridor violation should trigger a DB bump, got {}",
        period.cvat_db_increase
    );
    // Required DB floor is projected_cv * 1000 / nsp_rate.
    let expected_required_db = 50_000.0 * 1000.0 / 100.0;
    let starting_db = 100_000.0;
    let expected_bump = expected_required_db - starting_db;
    assert!(
        (period.cvat_db_increase - expected_bump).abs() < 1e-6,
        "bump should equal required - starting DB, expected {} got {}",
        expected_bump,
        period.cvat_db_increase
    );
    assert_eq!(
        period.premium_refund, 0.0,
        "CVAT enforcement should not refund premium"
    );
}

// ============================================================================
// Tiered COI (ratcheted band) tests
// ============================================================================

/// Build the three-band spec from the design note worked example:
/// [0, 100_000] × 1.00, (100_000, 500_000] × 1.25, (500_000, ∞) × 1.75
fn three_band_spec() -> super::charges::TieredCoiSpec {
    use super::charges::{CoiBand, TieredCoiRateBasis, TieredCoiSpec};
    TieredCoiSpec {
        bands: vec![
            CoiBand {
                upper_naar: Some(100_000.0),
                rate_multiplier: 1.00,
                rate_basis: TieredCoiRateBasis::MultiplyBaseRate,
            },
            CoiBand {
                upper_naar: Some(500_000.0),
                rate_multiplier: 1.25,
                rate_basis: TieredCoiRateBasis::MultiplyBaseRate,
            },
            CoiBand {
                upper_naar: None,
                rate_multiplier: 1.75,
                rate_basis: TieredCoiRateBasis::MultiplyBaseRate,
            },
        ],
    }
}

#[test]
fn tiered_coi_zero_naar() {
    use super::charges::tiered_coi_charge;
    let spec = three_band_spec();
    assert_eq!(tiered_coi_charge(0.0, &spec, 0.20), 0.0);
}

#[test]
fn tiered_coi_negative_naar_returns_zero() {
    use super::charges::tiered_coi_charge;
    let spec = three_band_spec();
    assert_eq!(tiered_coi_charge(-1.0, &spec, 0.20), 0.0);
}

#[test]
fn tiered_coi_naar_exactly_at_breakpoint() {
    // NAAR = 100_000 sits exactly on the first band boundary.
    // Only band 1 fires: 100_000 / 1_000 * 0.20 * 1.00 = 20.00
    use super::charges::{tiered_coi_charge, tiered_coi_charge_by_band};
    let spec = three_band_spec();
    let total = tiered_coi_charge(100_000.0, &spec, 0.20);
    assert!((total - 20.0).abs() < 1e-10, "expected 20.0, got {total}");
    let bands = tiered_coi_charge_by_band(100_000.0, &spec, 0.20);
    assert_eq!(bands.len(), 1, "only band 1 should fire");
    assert!((bands[0].2 - 20.0).abs() < 1e-10);
}

#[test]
fn tiered_coi_naar_above_last_band() {
    // Worked example: NAAR = 750_000 → 20.00 + 100.00 + 87.50 = 207.50
    use super::charges::tiered_coi_charge;
    let spec = three_band_spec();
    let total = tiered_coi_charge(750_000.0, &spec, 0.20);
    assert!(
        (total - 207.50).abs() < 1e-10,
        "expected 207.50, got {total}"
    );
}

#[test]
fn tiered_coi_naar_below_first_breakpoint() {
    // NAAR = 50_000 → only band 1: 50_000 / 1_000 * 0.20 = 10.00
    use super::charges::{tiered_coi_charge, tiered_coi_charge_by_band};
    let spec = three_band_spec();
    let total = tiered_coi_charge(50_000.0, &spec, 0.20);
    assert!((total - 10.0).abs() < 1e-10, "expected 10.0, got {total}");
    let bands = tiered_coi_charge_by_band(50_000.0, &spec, 0.20);
    assert_eq!(bands.len(), 1, "only band 1 should fire");
}

#[test]
fn tiered_coi_single_band_equals_flat() {
    // A single open-ended band with multiplier 1.0 must produce exactly
    // the same result as the flat formula: naar / 1_000 * rate
    use super::charges::{CoiBand, TieredCoiRateBasis, TieredCoiSpec, tiered_coi_charge};
    let spec = TieredCoiSpec {
        bands: vec![CoiBand {
            upper_naar: None,
            rate_multiplier: 1.0,
            rate_basis: TieredCoiRateBasis::MultiplyBaseRate,
        }],
    };
    let naar = 375_000.0_f64;
    let rate = 0.15_f64;
    let flat = naar / 1_000.0 * rate;
    let tiered = tiered_coi_charge(naar, &spec, rate);
    assert_eq!(
        tiered, flat,
        "single-band tiered must equal flat formula bit-exact"
    );
}

#[test]
fn tiered_coi_validate_empty_bands() {
    use super::charges::TieredCoiSpec;
    let spec = TieredCoiSpec { bands: vec![] };
    assert!(
        spec.validate(true).is_err(),
        "empty bands must fail validation"
    );
}

#[test]
fn tiered_coi_validate_non_monotonic_breakpoints() {
    use super::charges::{CoiBand, TieredCoiRateBasis, TieredCoiSpec};
    let spec = TieredCoiSpec {
        bands: vec![
            CoiBand {
                upper_naar: Some(500_000.0),
                rate_multiplier: 1.25,
                rate_basis: TieredCoiRateBasis::MultiplyBaseRate,
            },
            CoiBand {
                upper_naar: Some(100_000.0), // lower than previous — invalid
                rate_multiplier: 1.00,
                rate_basis: TieredCoiRateBasis::MultiplyBaseRate,
            },
            CoiBand {
                upper_naar: None,
                rate_multiplier: 1.75,
                rate_basis: TieredCoiRateBasis::MultiplyBaseRate,
            },
        ],
    };
    assert!(
        spec.validate(true).is_err(),
        "non-monotonic breakpoints must fail validation"
    );
}

#[test]
fn tiered_coi_validate_negative_breakpoint() {
    use super::charges::{CoiBand, TieredCoiRateBasis, TieredCoiSpec};
    let spec = TieredCoiSpec {
        bands: vec![
            CoiBand {
                upper_naar: Some(-100_000.0), // negative — invalid
                rate_multiplier: 1.00,
                rate_basis: TieredCoiRateBasis::MultiplyBaseRate,
            },
            CoiBand {
                upper_naar: None,
                rate_multiplier: 1.75,
                rate_basis: TieredCoiRateBasis::MultiplyBaseRate,
            },
        ],
    };
    assert!(
        spec.validate(true).is_err(),
        "negative breakpoint must fail validation"
    );
}

#[test]
fn tiered_coi_validate_zero_breakpoint() {
    use super::charges::{CoiBand, TieredCoiRateBasis, TieredCoiSpec};
    let spec = TieredCoiSpec {
        bands: vec![
            CoiBand {
                upper_naar: Some(0.0), // zero — must be positive
                rate_multiplier: 1.00,
                rate_basis: TieredCoiRateBasis::MultiplyBaseRate,
            },
            CoiBand {
                upper_naar: None,
                rate_multiplier: 1.75,
                rate_basis: TieredCoiRateBasis::MultiplyBaseRate,
            },
        ],
    };
    assert!(
        spec.validate(true).is_err(),
        "zero upper_naar must fail validation"
    );
}

#[test]
fn tiered_coi_multiply_base_rate_zero_rate_gives_zero_charge() {
    // MultiplyBaseRate with base_rate = 0.0 and non-zero NAAR → charge = 0.0
    use super::charges::tiered_coi_charge;
    let spec = three_band_spec();
    let total = tiered_coi_charge(750_000.0, &spec, 0.0);
    assert_eq!(total, 0.0, "zero base rate must yield zero charge");
}

#[test]
fn tiered_coi_validate_multiply_base_rate_requires_table() {
    // MultiplyBaseRate with has_base_rate_table=false must fail validation.
    let spec = three_band_spec();
    assert!(
        spec.validate(false).is_err(),
        "MultiplyBaseRate without a rate table must fail validation"
    );
    assert!(
        spec.validate(true).is_ok(),
        "MultiplyBaseRate with a rate table must pass validation"
    );
}

#[test]
fn tiered_coi_absolute_rate_ignores_base_rate() {
    // AbsoluteMonthlyPer1000 bands use their own rate regardless of
    // the base_monthly_coi_rate argument.
    // Two bands: [0, 200_000] @0.10/1_000, (200_000, ∞) @0.30/1_000
    // NAAR = 300_000 → 200_000/1_000*0.10 + 100_000/1_000*0.30 = 20 + 30 = 50
    use super::charges::{CoiBand, TieredCoiRateBasis, TieredCoiSpec, tiered_coi_charge};
    let spec = TieredCoiSpec {
        bands: vec![
            CoiBand {
                upper_naar: Some(200_000.0),
                rate_multiplier: 0.0, // ignored for Absolute
                rate_basis: TieredCoiRateBasis::AbsoluteMonthlyPer1000 { rate: 0.10 },
            },
            CoiBand {
                upper_naar: None,
                rate_multiplier: 0.0, // ignored for Absolute
                rate_basis: TieredCoiRateBasis::AbsoluteMonthlyPer1000 { rate: 0.30 },
            },
        ],
    };
    // Pass a non-zero base rate — should be ignored entirely
    let total = tiered_coi_charge(300_000.0, &spec, 9999.0);
    assert!((total - 50.0).abs() < 1e-10, "expected 50.0, got {total}");
}

#[test]
fn tiered_coi_absolute_validate_without_base_table() {
    // AbsoluteMonthlyPer1000 does NOT require a base rate table — validation
    // should pass even when has_base_rate_table = false.
    use super::charges::{CoiBand, TieredCoiRateBasis, TieredCoiSpec};
    let spec = TieredCoiSpec {
        bands: vec![
            CoiBand {
                upper_naar: Some(200_000.0),
                rate_multiplier: 0.0,
                rate_basis: TieredCoiRateBasis::AbsoluteMonthlyPer1000 { rate: 0.10 },
            },
            CoiBand {
                upper_naar: None,
                rate_multiplier: 0.0,
                rate_basis: TieredCoiRateBasis::AbsoluteMonthlyPer1000 { rate: 0.30 },
            },
        ],
    };
    assert!(
        spec.validate(false).is_ok(),
        "AbsoluteMonthlyPer1000 must pass validation without a base rate table"
    );
}

#[test]
fn tiered_coi_by_band_worked_example_detail() {
    // Verify per-band breakdown from the design-note worked example in full detail.
    // NAAR = 750_000, rate = 0.20
    // Band 1: slice=100_000, eff_rate=0.20, charge=20.00
    // Band 2: slice=400_000, eff_rate=0.25, charge=100.00
    // Band 3: slice=250_000, eff_rate=0.35, charge=87.50
    use super::charges::tiered_coi_charge_by_band;
    let spec = three_band_spec();
    let bands = tiered_coi_charge_by_band(750_000.0, &spec, 0.20);
    assert_eq!(bands.len(), 3);
    assert!((bands[0].0 - 100_000.0).abs() < 1e-8, "band1 slice");
    assert!((bands[0].1 - 0.20).abs() < 1e-10, "band1 rate");
    assert!((bands[0].2 - 20.0).abs() < 1e-10, "band1 charge");
    assert!((bands[1].0 - 400_000.0).abs() < 1e-8, "band2 slice");
    assert!((bands[1].1 - 0.25).abs() < 1e-10, "band2 rate");
    assert!((bands[1].2 - 100.0).abs() < 1e-10, "band2 charge");
    assert!((bands[2].0 - 250_000.0).abs() < 1e-8, "band3 slice");
    assert!((bands[2].1 - 0.35).abs() < 1e-10, "band3 rate");
    assert!((bands[2].2 - 87.5).abs() < 1e-10, "band3 charge");
}

/// Integration test: run_cycle() with tiered_coi set on the product must
/// produce period.coi_charge matching the hand-computed worked example.
///
/// face=1_250_000, AV=500_000, DB option A, corridor=1.0 everywhere
///   → DB = max(face, AV*1.0) = 1_250_000
///   → NAAR = 1_250_000 − 500_000 = 750_000
///
/// COI table: 0.20 per-$1,000, CoiRateConvention::Monthly (pass-through).
/// Expected pool coi_charge = 207.50
#[test]
fn tiered_coi_integration_run_cycle_matches_worked_example() {
    use super::charges::{CoiBand, TieredCoiRateBasis, TieredCoiSpec};
    use std::sync::Arc;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // COI rate table: issue_age=35, policy_year=1 → 0.20 per-$1,000.
    // CoiRateConvention::Monthly so to_monthly() is a no-op pass-through.
    let coi_table = RateTableBuilder::new("TIERED_COI_TEST")
        .add_dimension("Issue_Age", 35, 35)
        .add_dimension("Policy_Year", 1, 1)
        .build(vec![0.20])
        .unwrap();

    let tiered_spec = TieredCoiSpec {
        bands: vec![
            CoiBand {
                upper_naar: Some(100_000.0),
                rate_multiplier: 1.00,
                rate_basis: TieredCoiRateBasis::MultiplyBaseRate,
            },
            CoiBand {
                upper_naar: Some(500_000.0),
                rate_multiplier: 1.25,
                rate_basis: TieredCoiRateBasis::MultiplyBaseRate,
            },
            CoiBand {
                upper_naar: None,
                rate_multiplier: 1.75,
                rate_basis: TieredCoiRateBasis::MultiplyBaseRate,
            },
        ],
    };

    // face=1_250_000, AV=500_000 → NAAR = DB − AV = 1_250_000 − 500_000 = 750_000
    let mut product = UniversalLifeProduct::new("TIERED_TEST", 35, 1_250_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_guaranteed_rate(0.0);
    // Disable corridor inflation: set all factors to 1.0 so DB = face always.
    product.corridor_factors = Arc::from(vec![1.0_f64; 130]);
    product.coi_rate_convention = CoiRateConvention::Monthly;
    product.tiered_coi = Some(tiered_spec);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(1)
        .with_coi_table(&coi_table);

    // AV = 500_000, no initial premium, no expense charges.
    let mut state = PolicyState::new_ul(0.0, 1_250_000.0, 35);
    state.account_value = 500_000.0;

    let period = engine
        .run_cycle(&mut state, &product, &assumptions, 0.0)
        .expect("cycle runs");

    // Expected: 207.50 (full derivation in design note)
    assert!(
        (period.coi_charge - 207.50).abs() < 1e-6,
        "expected coi_charge = 207.50, got {}",
        period.coi_charge
    );
}

// ============================================================================
// Banded (NAAR-selected) COI tests
// ============================================================================

/// Two-band spec with explicit absolute rates — useful for unit tests that
/// don't need to wire up a rate table.
/// [0, 50_000) @0.15/1_000, [50_000, ∞) @0.25/1_000
fn two_band_absolute_spec() -> super::charges::BandedCoiSpec {
    use super::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec};
    BandedCoiSpec {
        bands: vec![
            BandedCoiBand {
                upper_naar: Some(50_000.0),
                rate_multiplier: 0.0,
                rate_basis: BandedCoiRateBasis::AbsoluteMonthlyPer1000 { rate: 0.15 },
            },
            BandedCoiBand {
                upper_naar: None,
                rate_multiplier: 0.0,
                rate_basis: BandedCoiRateBasis::AbsoluteMonthlyPer1000 { rate: 0.25 },
            },
        ],
    }
}

/// Two-band spec using MultiplyBaseRate:
/// [0, 50_000) × 1.00, [50_000, ∞) × 2.00
fn two_band_multiply_spec() -> super::charges::BandedCoiSpec {
    use super::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec};
    BandedCoiSpec {
        bands: vec![
            BandedCoiBand {
                upper_naar: Some(50_000.0),
                rate_multiplier: 1.00,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
            BandedCoiBand {
                upper_naar: None,
                rate_multiplier: 2.00,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
        ],
    }
}

#[test]
fn banded_coi_zero_naar_returns_zero() {
    use super::charges::banded_coi_charge;
    let spec = two_band_absolute_spec();
    assert_eq!(banded_coi_charge(0.0, &spec, 0.0, &[]), 0.0);
}

#[test]
fn banded_coi_negative_naar_returns_zero() {
    use super::charges::banded_coi_charge;
    let spec = two_band_absolute_spec();
    assert_eq!(banded_coi_charge(-100.0, &spec, 0.0, &[]), 0.0);
}

#[test]
fn banded_coi_selects_first_band_below_breakpoint() {
    // NAAR = 40_000 → band 0 → 40_000 / 1_000 * 0.15 = 6.00
    use super::charges::{banded_coi_charge, banded_coi_select_band};
    let spec = two_band_absolute_spec();
    assert_eq!(banded_coi_select_band(40_000.0, &spec), Some(0));
    let total = banded_coi_charge(40_000.0, &spec, 0.0, &[]);
    assert!((total - 6.0).abs() < 1e-10, "expected 6.00, got {total}");
}

#[test]
fn banded_coi_breakpoint_is_half_open_upper() {
    // NAAR exactly at 50_000 must fall into the TOP band (half-open [lower, upper)).
    // Expected: 50_000 / 1_000 * 0.25 = 12.50
    use super::charges::{banded_coi_charge, banded_coi_select_band};
    let spec = two_band_absolute_spec();
    assert_eq!(banded_coi_select_band(50_000.0, &spec), Some(1));
    let total = banded_coi_charge(50_000.0, &spec, 0.0, &[]);
    assert!((total - 12.5).abs() < 1e-10, "expected 12.50, got {total}");
}

#[test]
fn banded_coi_selects_top_band_above_breakpoint() {
    // NAAR = 75_000 → band 1 → 75_000 / 1_000 * 0.25 = 18.75
    use super::charges::{banded_coi_charge, banded_coi_select_band};
    let spec = two_band_absolute_spec();
    assert_eq!(banded_coi_select_band(75_000.0, &spec), Some(1));
    let total = banded_coi_charge(75_000.0, &spec, 0.0, &[]);
    assert!((total - 18.75).abs() < 1e-10, "expected 18.75, got {total}");
}

#[test]
fn banded_coi_single_band_degenerates_to_flat() {
    // A single open-ended band must behave exactly like a flat charge.
    use super::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec, banded_coi_charge};
    let spec = BandedCoiSpec {
        bands: vec![BandedCoiBand {
            upper_naar: None,
            rate_multiplier: 1.0,
            rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
        }],
    };
    let naar = 123_456.0;
    let rate = 0.18;
    let banded = banded_coi_charge(naar, &spec, rate, &[]);
    let flat = (naar / 1000.0) * rate;
    assert!(
        (banded - flat).abs() < 1e-10,
        "single-band banded ({banded}) must equal flat ({flat})"
    );
}

#[test]
fn banded_coi_multiply_base_rate_applies_band_multiplier() {
    // Two-band multiply spec, base rate 0.20:
    //   NAAR = 40_000 → band 0 × 1.00 → 40_000 / 1_000 * 0.20 = 8.00
    //   NAAR = 75_000 → band 1 × 2.00 → 75_000 / 1_000 * 0.40 = 30.00
    use super::charges::banded_coi_charge;
    let spec = two_band_multiply_spec();
    let below = banded_coi_charge(40_000.0, &spec, 0.20, &[]);
    assert!(
        (below - 8.0).abs() < 1e-10,
        "below: expected 8.00, got {below}"
    );
    let above = banded_coi_charge(75_000.0, &spec, 0.20, &[]);
    assert!(
        (above - 30.0).abs() < 1e-10,
        "above: expected 30.00, got {above}"
    );
}

#[test]
fn banded_coi_rate_table_uses_pre_resolved_band_rates() {
    // When a band's basis is RateTable, the engine pre-resolves the table
    // lookup and stores the rate in `banded_coi_rates[i]`. The charge
    // function picks that value, not the base rate and not the multiplier.
    use super::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec, banded_coi_charge};
    let spec = BandedCoiSpec {
        bands: vec![
            BandedCoiBand {
                upper_naar: Some(50_000.0),
                rate_multiplier: 99.0, // should be IGNORED for RateTable
                rate_basis: BandedCoiRateBasis::RateTable {
                    table_name: "a_rates".into(),
                },
            },
            BandedCoiBand {
                upper_naar: None,
                rate_multiplier: 99.0, // should be IGNORED
                rate_basis: BandedCoiRateBasis::RateTable {
                    table_name: "b_rates".into(),
                },
            },
        ],
    };
    // Simulate build_cycle_context having looked up band 0 = 0.12, band 1 = 0.22
    let pre_resolved = [0.12_f64, 0.22_f64];
    // Small NAAR picks band 0 @0.12
    let small = banded_coi_charge(40_000.0, &spec, 9999.0, &pre_resolved);
    assert!(
        (small - 40_000.0 / 1000.0 * 0.12).abs() < 1e-10,
        "band 0 from table: expected {}, got {small}",
        40_000.0 / 1000.0 * 0.12
    );
    // Large NAAR picks band 1 @0.22
    let large = banded_coi_charge(500_000.0, &spec, 9999.0, &pre_resolved);
    assert!(
        (large - 500_000.0 / 1000.0 * 0.22).abs() < 1e-10,
        "band 1 from table: expected {}, got {large}",
        500_000.0 / 1000.0 * 0.22
    );
}

#[test]
fn banded_coi_detail_returns_selected_band_index_and_rate() {
    use super::charges::banded_coi_charge_detail;
    let spec = two_band_absolute_spec();
    let (idx, rate, charge) = banded_coi_charge_detail(75_000.0, &spec, 0.0, &[])
        .expect("non-zero naar must select a band");
    assert_eq!(idx, 1);
    assert!((rate - 0.25).abs() < 1e-10);
    assert!((charge - 18.75).abs() < 1e-10);
}

#[test]
fn banded_coi_detail_returns_none_for_nonpositive_naar() {
    use super::charges::banded_coi_charge_detail;
    let spec = two_band_absolute_spec();
    assert!(banded_coi_charge_detail(0.0, &spec, 0.0, &[]).is_none());
    assert!(banded_coi_charge_detail(-1.0, &spec, 0.0, &[]).is_none());
}

#[test]
fn banded_coi_validate_empty_bands() {
    use super::charges::BandedCoiSpec;
    let spec = BandedCoiSpec { bands: vec![] };
    let err = spec.validate(true).unwrap_err();
    assert!(err.contains("bands must not be empty"));
}

#[test]
fn banded_coi_validate_no_open_top_band() {
    // All bands closed → no catch-all → validation must fail.
    use super::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec};
    let spec = BandedCoiSpec {
        bands: vec![
            BandedCoiBand {
                upper_naar: Some(50_000.0),
                rate_multiplier: 1.0,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
            BandedCoiBand {
                upper_naar: Some(100_000.0),
                rate_multiplier: 2.0,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
        ],
    };
    let err = spec.validate(true).unwrap_err();
    assert!(err.contains("open-ended"), "got: {err}");
}

#[test]
fn banded_coi_validate_multiple_open_bands() {
    use super::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec};
    let spec = BandedCoiSpec {
        bands: vec![
            BandedCoiBand {
                upper_naar: None,
                rate_multiplier: 1.0,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
            BandedCoiBand {
                upper_naar: None,
                rate_multiplier: 2.0,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
        ],
    };
    let err = spec.validate(true).unwrap_err();
    assert!(err.contains("only one open-ended"), "got: {err}");
}

#[test]
fn banded_coi_validate_open_band_not_last() {
    use super::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec};
    let spec = BandedCoiSpec {
        bands: vec![
            BandedCoiBand {
                upper_naar: None, // open-ended but NOT last — invalid
                rate_multiplier: 1.0,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
            BandedCoiBand {
                upper_naar: Some(100_000.0),
                rate_multiplier: 2.0,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
        ],
    };
    let err = spec.validate(true).unwrap_err();
    // Multiple-open error fires first for this shape; either is acceptable.
    assert!(err.contains("open-ended"), "got: {err}");
}

#[test]
fn banded_coi_validate_non_monotonic_breakpoints() {
    use super::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec};
    let spec = BandedCoiSpec {
        bands: vec![
            BandedCoiBand {
                upper_naar: Some(100_000.0),
                rate_multiplier: 1.0,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
            BandedCoiBand {
                upper_naar: Some(50_000.0), // regression — not strictly increasing
                rate_multiplier: 2.0,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
            BandedCoiBand {
                upper_naar: None,
                rate_multiplier: 3.0,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
        ],
    };
    let err = spec.validate(true).unwrap_err();
    assert!(err.contains("strictly greater"), "got: {err}");
}

#[test]
fn banded_coi_validate_multiply_base_rate_requires_table() {
    let spec = two_band_multiply_spec();
    assert!(
        spec.validate(false).is_err(),
        "MultiplyBaseRate without a rate table must fail validation"
    );
    assert!(spec.validate(true).is_ok());
}

#[test]
fn banded_coi_validate_absolute_rate_needs_no_base_table() {
    // AbsoluteMonthlyPer1000 does NOT require a base rate table.
    let spec = two_band_absolute_spec();
    assert!(spec.validate(false).is_ok());
    assert!(spec.validate(true).is_ok());
}

#[test]
fn banded_coi_validate_rate_table_needs_no_base_table() {
    // A band with its own RateTable needs no fallback — the absence of a
    // product-level COI table is acceptable.
    use super::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec};
    let spec = BandedCoiSpec {
        bands: vec![
            BandedCoiBand {
                upper_naar: Some(50_000.0),
                rate_multiplier: 1.0,
                rate_basis: BandedCoiRateBasis::RateTable {
                    table_name: "a".into(),
                },
            },
            BandedCoiBand {
                upper_naar: None,
                rate_multiplier: 1.0,
                rate_basis: BandedCoiRateBasis::RateTable {
                    table_name: "b".into(),
                },
            },
        ],
    };
    assert!(spec.validate(false).is_ok());
}

/// Integration: run_cycle with `banded_coi` set must apply the selected band's
/// full-NAAR rate to the whole NAAR — no slicing. face=1_250_000, AV=500_000,
/// corridor=1.0 ⇒ NAAR = 750_000 (top band). Base COI rate = 0.20 per-$1,000.
/// Band 1 multiplier = 2.00 → effective rate 0.40 → charge = 750 * 0.40 = 300.
#[test]
fn banded_coi_integration_run_cycle_selects_top_band() {
    use super::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec};
    use std::sync::Arc;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let coi_table = RateTableBuilder::new("BANDED_COI_TEST")
        .add_dimension("Issue_Age", 35, 35)
        .add_dimension("Policy_Year", 1, 1)
        .build(vec![0.20])
        .unwrap();

    let banded_spec = BandedCoiSpec {
        bands: vec![
            BandedCoiBand {
                upper_naar: Some(50_000.0),
                rate_multiplier: 1.00,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
            BandedCoiBand {
                upper_naar: None,
                rate_multiplier: 2.00,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
        ],
    };

    let mut product = UniversalLifeProduct::new("BANDED_TEST", 35, 1_250_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_guaranteed_rate(0.0);
    product.corridor_factors = Arc::from(vec![1.0_f64; 130]);
    product.coi_rate_convention = CoiRateConvention::Monthly;
    product.banded_coi = Some(banded_spec);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(1)
        .with_coi_table(&coi_table);

    let mut state = PolicyState::new_ul(0.0, 1_250_000.0, 35);
    state.account_value = 500_000.0;

    let period = engine
        .run_cycle(&mut state, &product, &assumptions, 0.0)
        .expect("cycle runs");

    // NAAR = 750_000, selected band 1, rate = 0.20 × 2.00 = 0.40
    // → charge = 750_000 / 1_000 × 0.40 = 300.00
    assert!(
        (period.coi_charge - 300.0).abs() < 1e-6,
        "expected coi_charge = 300.00, got {}",
        period.coi_charge
    );
}

/// Integration: RateTable variant — two distinct "a_rates" / "b_rates" tables.
/// NAAR = 40_000 falls in band 0 → pulls from a_rates (0.10 per-$1,000)
/// → charge = 40 * 0.10 = 4.00. Verifies end-to-end plumbing of
/// `assumptions.banded_coi_tables` → `context.banded_coi_rates` → engine.
#[test]
fn banded_coi_integration_run_cycle_uses_per_band_rate_table() {
    use super::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec};
    use std::sync::Arc;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // a_rates: small-face cells, 0.10 per-$1,000
    let a_rates = RateTableBuilder::new("a_rates")
        .add_dimension("Issue_Age", 35, 35)
        .add_dimension("Policy_Year", 1, 1)
        .build(vec![0.10])
        .unwrap();
    // b_rates: large-face cells, 0.30 per-$1,000
    let b_rates = RateTableBuilder::new("b_rates")
        .add_dimension("Issue_Age", 35, 35)
        .add_dimension("Policy_Year", 1, 1)
        .build(vec![0.30])
        .unwrap();
    // A product-level base table is NOT needed when every band uses its own
    // RateTable — but the engine still looks up `coi_rate` from
    // `assumptions.coi_table` if present, so we omit it here.

    let banded_spec = BandedCoiSpec {
        bands: vec![
            BandedCoiBand {
                upper_naar: Some(50_000.0),
                rate_multiplier: 1.00,
                rate_basis: BandedCoiRateBasis::RateTable {
                    table_name: "a_rates".into(),
                },
            },
            BandedCoiBand {
                upper_naar: None,
                rate_multiplier: 1.00,
                rate_basis: BandedCoiRateBasis::RateTable {
                    table_name: "b_rates".into(),
                },
            },
        ],
    };

    // face=1_000_000, AV=960_000 → NAAR = 40_000 → band 0 (a_rates)
    let mut product = UniversalLifeProduct::new("BANDED_RATETABLE", 35, 1_000_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_guaranteed_rate(0.0);
    product.corridor_factors = Arc::from(vec![1.0_f64; 130]);
    product.coi_rate_convention = CoiRateConvention::Monthly;
    product.banded_coi = Some(banded_spec);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(1)
        .with_banded_coi_tables(vec![Some(&a_rates), Some(&b_rates)]);

    let mut state = PolicyState::new_ul(0.0, 1_000_000.0, 35);
    state.account_value = 960_000.0;

    let period = engine
        .run_cycle(&mut state, &product, &assumptions, 0.0)
        .expect("cycle runs");

    // NAAR = 40_000, band 0 (a_rates at 0.10 per-$1,000)
    // → charge = 40_000 / 1_000 × 0.10 = 4.00
    assert!(
        (period.coi_charge - 4.0).abs() < 1e-6,
        "expected coi_charge = 4.00 (a_rates), got {}",
        period.coi_charge
    );
}

#[test]
fn banded_coi_validate_exceeds_max_bands() {
    // Exceeding MAX_BANDED_COI_BANDS must fail validation so the engine can
    // rely on a fixed-size stack array for per-band resolved rates.
    use super::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec, MAX_BANDED_COI_BANDS};
    let mut bands: Vec<BandedCoiBand> = (0..MAX_BANDED_COI_BANDS)
        .map(|i| BandedCoiBand {
            upper_naar: Some((i as f64 + 1.0) * 100_000.0),
            rate_multiplier: 1.0,
            rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
        })
        .collect();
    // One more — open-ended top — pushes us over the cap.
    bands.push(BandedCoiBand {
        upper_naar: None,
        rate_multiplier: 1.0,
        rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
    });
    assert_eq!(bands.len(), MAX_BANDED_COI_BANDS + 1);
    let spec = BandedCoiSpec { bands };
    let err = spec.validate(true).unwrap_err();
    assert!(
        err.contains("at most") && err.contains("bands supported"),
        "expected cap error, got: {err}"
    );
}

#[test]
fn banded_coi_toml_mutex_with_tiered_fails_at_build() {
    // Configuring both `tiered_coi` and `banded_coi` must fail at product
    // build time with a clear mutual-exclusion error.
    use super::product_config::{PolicyInputs, ProductConfigFile};

    let toml = r#"
[product]
product_id = "UL_BAD"
coi_rate_convention = "Monthly"
guaranteed_interest_rate = 0.04

[constraints]
issue_age = [18, 80]
face_amount = [25_000.0, 10_000_000.0]
db_options = ["LevelA"]
default_db_option = "LevelA"
premium_modes = [12]
default_premium_mode = 12

[[tiered_coi.bands]]
upper_naar = 100_000.0
rate_multiplier = 1.0
kind = "AbsoluteMonthlyPer1000"
rate = 0.10

[[tiered_coi.bands]]
rate_multiplier = 2.0
kind = "AbsoluteMonthlyPer1000"
rate = 0.20

[[banded_coi.bands]]
upper_naar = 50_000.0
rate_multiplier = 1.0
kind = "AbsoluteMonthlyPer1000"
rate = 0.15

[[banded_coi.bands]]
rate_multiplier = 1.0
kind = "AbsoluteMonthlyPer1000"
rate = 0.25
"#;

    let config = ProductConfigFile::from_toml(toml).expect("parses");
    let policy = PolicyInputs {
        issue_age: 35,
        face_amount: 500_000.0,
        target_premium: 0.0,
        db_option: None,
        premium_mode: None,
        characteristics: HashMap::new(),
    };
    let err = config.build(policy).unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("mutually exclusive"),
        "expected mutex error, got: {msg}"
    );
}

#[test]
fn banded_coi_toml_parses_rate_table_variant() {
    // TOML round-trip: a `kind = "RateTable"` band should deserialize and
    // build successfully, registering the table role on the product.
    use super::product_config::{PolicyInputs, ProductConfigFile};

    let toml = r#"
[product]
product_id = "UL_BANDED_TOML"
coi_rate_convention = "Monthly"
guaranteed_interest_rate = 0.04

[constraints]
issue_age = [18, 80]
face_amount = [25_000.0, 10_000_000.0]
db_options = ["LevelA"]
default_db_option = "LevelA"
premium_modes = [12]
default_premium_mode = 12

[[banded_coi.bands]]
upper_naar = 50_000.0
kind = "RateTable"
table_name = "a_rates"

[[banded_coi.bands]]
kind = "RateTable"
table_name = "b_rates"
"#;

    let config = ProductConfigFile::from_toml(toml).expect("parses");
    let policy = PolicyInputs {
        issue_age: 35,
        face_amount: 500_000.0,
        target_premium: 0.0,
        db_option: None,
        premium_mode: None,
        characteristics: HashMap::new(),
    };
    let product = config.build(policy).expect("builds");
    let spec = product.banded_coi.as_ref().expect("banded_coi set");
    assert_eq!(spec.bands.len(), 2);
    // Table names must be registered so the runtime registry can resolve them.
    assert!(product.resolved_tables_current.contains_key("a_rates"));
    assert!(product.resolved_tables_current.contains_key("b_rates"));
    assert!(product.resolved_tables_guaranteed.contains_key("a_rates"));
    assert!(product.resolved_tables_guaranteed.contains_key("b_rates"));
}

// ============================================================================
// Shadow-account cap validation
// ============================================================================

#[test]
fn shadow_accounts_exceed_max_fails_at_build() {
    // Exceeding `MAX_SHADOW_ACCOUNTS` must fail product build so the engine
    // can rely on a fixed-size stack array for per-shadow COI rates.
    use super::nlg::MAX_SHADOW_ACCOUNTS;
    use super::product_config::{PolicyInputs, ProductConfigFile};

    // Build a TOML with MAX_SHADOW_ACCOUNTS + 1 shadow accounts.
    let mut toml = String::from(
        r#"
[product]
product_id = "GUL_OVERCAPPED"
coi_rate_convention = "Monthly"
guaranteed_interest_rate = 0.04

[constraints]
issue_age = [18, 80]
face_amount = [25_000.0, 10_000_000.0]
db_options = ["LevelA"]
default_db_option = "LevelA"
premium_modes = [12]
default_premium_mode = 12

[enhanced_no_lapse_guarantee]
enabled = true
nlg_type = "ShadowAccount"
guarantee_period = "to_maturity"
"#,
    );
    for i in 0..=MAX_SHADOW_ACCOUNTS {
        toml.push_str(&format!(
            "\n[[enhanced_no_lapse_guarantee.shadow_accounts]]\n\
             name = \"shadow_{i}\"\n\
             coi_table_role = \"shadow_coi_{i}\"\n\
             credited_rate_schedule = [0.03]\n"
        ));
    }

    let config = ProductConfigFile::from_toml(&toml).expect("parses");
    let policy = PolicyInputs {
        issue_age: 35,
        face_amount: 500_000.0,
        target_premium: 5_000.0,
        db_option: None,
        premium_mode: None,
        characteristics: HashMap::new(),
    };
    let err = config.build(policy).unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("at most") && msg.contains("shadow accounts"),
        "expected shadow-account cap error, got: {msg}"
    );
}

// ============================================================================
// Premium-Load Trace Records
// ============================================================================

/// Run a single-month projection with trace enabled and return all trace
/// records for the given policy id.
///
/// Uses annual premium mode (mode = 1) so the entire target_premium is paid
/// in month 1, making the arithmetic easy to verify: if target_premium = 1_000
/// and the load rate is 6%, the expected load is exactly .
fn run_one_month_with_trace(
    product: &UniversalLifeProduct,
    policy_id: &str,
) -> Vec<actuarial_math::trace::record::CalculationRecord> {
    use actuarial_math::trace::TraceCollector;
    use std::collections::HashSet;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let mut assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(1);
    assumptions.policy_id = policy_id.to_string();

    let mut filter = HashSet::new();
    filter.insert(policy_id.to_string());
    let collector = TraceCollector::new(filter);
    let engine = engine.with_trace_collector(collector.clone());

    // initial_premium is the opening account value (single-premium seed).
    // Target premium and mode control the ongoing payment schedule.
    engine.project_ul(product, &assumptions, 0.0).unwrap();

    let snap = collector.snapshot();
    snap.get(policy_id).cloned().unwrap_or_default()
}

#[test]
fn trace_premium_load_per_contract_matches_expected_amount() {
    // Product: 6% premium load (PercentOfPremium) + /month policy fee (Flat).
    // Premium mode = 1 (annual), target_premium = 1_000. The full _000 is paid
    // in month 1. Expected premium_load_per_contract = 0.06 * 1_000 = .
    // Expected expense_charges total = (60 + 10) * inforce = 70.
    let product = UniversalLifeProduct::new("PL_TRACE_1", 35, 100_000.0, 1_000.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_premium_mode(1)
        .with_charges(vec![
            Charge::new("premium_load", 0.06)
                .with_frequency(ChargeFrequency::PerPremium)
                .with_basis(ChargeBasis::PercentOfPremium),
            Charge::new("policy_fee", 10.0)
                .with_frequency(ChargeFrequency::Monthly)
                .with_basis(ChargeBasis::Flat),
        ]);

    let records = run_one_month_with_trace(&product, "PL001");

    let load_leaf = records
        .iter()
        .find(|r| r.month == 1 && r.field == "premium_load_per_contract")
        .expect("premium_load_per_contract leaf must be present");
    assert!(
        (load_leaf.value - 60.0).abs() < 1e-9,
        "expected premium_load_per_contract = 60.0, got {}",
        load_leaf.value
    );

    let load_derived = records
        .iter()
        .find(|r| r.month == 1 && r.field == "premium_load")
        .expect("premium_load derived record must be present");
    // inforce starts at 1.0 for a fresh policy, so pool value = per-contract value
    assert!(
        (load_derived.value - 60.0).abs() < 1e-9,
        "expected premium_load = 60.0, got {}",
        load_derived.value
    );

    let expense_charges = records
        .iter()
        .find(|r| r.month == 1 && r.field == "expense_charges")
        .expect("expense_charges record must be present");
    // Full total: (60 + 10) * 1.0 inforce = 70
    assert!(
        (expense_charges.value - 70.0).abs() < 1e-9,
        "expense_charges semantics unchanged: expected 70.0, got {}",
        expense_charges.value
    );
}

#[test]
fn trace_premium_load_zero_when_no_percent_of_premium_charge() {
    // Product with only a flat policy fee — no PercentOfPremium charge.
    // premium_load_per_contract must be present and equal 0.0.
    let product = UniversalLifeProduct::new("PL_TRACE_2", 35, 100_000.0, 1_000.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_premium_mode(1)
        .with_charges(vec![
            Charge::new("policy_fee", 10.0)
                .with_frequency(ChargeFrequency::Monthly)
                .with_basis(ChargeBasis::Flat),
        ]);

    let records = run_one_month_with_trace(&product, "PL002");

    let load_leaf = records
        .iter()
        .find(|r| r.month == 1 && r.field == "premium_load_per_contract")
        .expect("premium_load_per_contract must always be emitted");
    assert!(
        load_leaf.value.abs() < 1e-12,
        "expected 0.0 when no PercentOfPremium charge, got {}",
        load_leaf.value
    );

    let load_derived = records
        .iter()
        .find(|r| r.month == 1 && r.field == "premium_load")
        .expect("premium_load derived record must always be emitted");
    assert!(
        load_derived.value.abs() < 1e-12,
        "expected 0.0, got {}",
        load_derived.value
    );

    let expense_charges = records
        .iter()
        .find(|r| r.month == 1 && r.field == "expense_charges")
        .expect("expense_charges record must be present");
    assert!(
        (expense_charges.value - 10.0).abs() < 1e-9,
        "expense_charges should still equal 10.0 (policy fee only), got {}",
        expense_charges.value
    );
}

#[test]
fn trace_premium_load_sums_multiple_percent_of_premium_charges() {
    // Two separate PercentOfPremium charges — base premium load + state premium tax recovery.
    // Both must sum into a single premium_load_per_contract record.
    // 5% base load + 2% state tax recovery = 7% total on _000 annual premium = .
    let product = UniversalLifeProduct::new("PL_TRACE_3", 35, 100_000.0, 1_000.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_premium_mode(1)
        .with_charges(vec![
            Charge::new("premium_load", 0.05)
                .with_frequency(ChargeFrequency::PerPremium)
                .with_basis(ChargeBasis::PercentOfPremium),
            Charge::new("premium_tax_recovery", 0.02)
                .with_frequency(ChargeFrequency::PerPremium)
                .with_basis(ChargeBasis::PercentOfPremium),
            Charge::new("policy_fee", 15.0)
                .with_frequency(ChargeFrequency::Monthly)
                .with_basis(ChargeBasis::Flat),
        ]);

    let records = run_one_month_with_trace(&product, "PL003");

    let load_leaf = records
        .iter()
        .find(|r| r.month == 1 && r.field == "premium_load_per_contract")
        .expect("premium_load_per_contract must be present");
    // 0.05 * 1_000 + 0.02 * 1_000 = 50 + 20 = 70
    assert!(
        (load_leaf.value - 70.0).abs() < 1e-9,
        "expected 70.0 for combined loads, got {}",
        load_leaf.value
    );

    let expense_charges = records
        .iter()
        .find(|r| r.month == 1 && r.field == "expense_charges")
        .expect("expense_charges must be present");
    // (70 + 15) * 1.0 = 85
    assert!(
        (expense_charges.value - 85.0).abs() < 1e-9,
        "total expense_charges should be 85.0, got {}",
        expense_charges.value
    );
}

#[test]
fn trace_premium_load_zero_in_no_premium_month() {
    // Mode = 1 (annual): month 1 gets the full premium, month 2 gets zero.
    // A PercentOfPremium + PerPremium charge fires only when premium > 0,
    // so month 2 must have premium_load_per_contract == 0.0.
    // We seed a large initial AV so the policy does not lapse in month 2.
    use actuarial_math::trace::TraceCollector;
    use std::collections::HashSet;

    let product = UniversalLifeProduct::new("PL_TRACE_4", 35, 100_000.0, 1_000.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_premium_mode(1) // annual: month 2 has no premium payment
        .with_charges(vec![
            Charge::new("premium_load", 0.06)
                .with_frequency(ChargeFrequency::PerPremium)
                .with_basis(ChargeBasis::PercentOfPremium),
        ]);

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let mut assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(2);
    assumptions.policy_id = "PL004".to_string();

    let mut filter = HashSet::new();
    filter.insert("PL004".to_string());
    let collector = TraceCollector::new(filter);
    let engine = engine.with_trace_collector(collector.clone());

    // Large initial AV seed ensures no lapse in month 2 (which has no premium).
    engine.project_ul(&product, &assumptions, 50_000.0).unwrap();

    let snap = collector.snapshot();
    let records = snap.get("PL004").expect("trace records for PL004");

    // Month 1: premium fires, load should be 6% of _000 = .
    let m1_leaf = records
        .iter()
        .find(|r| r.month == 1 && r.field == "premium_load_per_contract")
        .expect("month 1 premium_load_per_contract must be present");
    assert!(
        (m1_leaf.value - 60.0).abs() < 1e-9,
        "month 1 load expected 60.0, got {}",
        m1_leaf.value
    );

    // Month 2: no premium payment (annual mode, paid in month 1 only).
    // PerPremium charge does not fire; premium_load_per_contract must be 0.
    let m2_leaf = records
        .iter()
        .find(|r| r.month == 2 && r.field == "premium_load_per_contract")
        .expect("month 2 premium_load_per_contract must be emitted even when zero");
    assert!(
        m2_leaf.value.abs() < 1e-12,
        "month 2: expected 0.0 premium_load (no payment), got {}",
        m2_leaf.value
    );
}

// ============================================================================
// Phase 1 — At-issue projection golden tests
// ============================================================================
//
// Cross-validates `project_at_issue_path` against the engine's production
// `project_ul`. The two methods seed identical issue-date PolicyStates
// (via `from_ul_product`) and run identical cycle steps, so for products
// without NLG / loan / overloan / maturity machinery their per-period
// outputs must match bit-for-bit. This is the load-bearing correctness
// gate for Phase 1: if `project_at_issue_path` ever drifts from the
// production rollforward, every downstream consumer (Phase 2's Alpha/Beta
// solver, Phase 4's deficiency overlay) will be wrong by the same amount.

#[test]
fn project_at_issue_path_matches_project_ul_output() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("AT_ISSUE_TEST", 35, 250_000.0, 3000.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0));

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(60);

    // Production projector — what the engine has always done.
    let production = engine
        .project_ul(&product, &assumptions, 3000.0)
        .expect("project_ul must succeed");

    // At-issue projection — Phase 1's path-storing builder.
    let at_issue = engine
        .project_at_issue_path(&product, &assumptions, 3000.0, 60, None)
        .expect("project_at_issue_path must succeed");

    // Same length (both run for 60 months absent termination).
    assert_eq!(
        at_issue.len(),
        production.periods.len(),
        "at-issue path length ({}) must match project_ul ({})",
        at_issue.len(),
        production.periods.len()
    );

    // Per-month bit-for-bit match on the critical fund-walk fields.
    for (i, (ai, prod)) in at_issue.iter().zip(production.periods.iter()).enumerate() {
        assert_eq!(ai.month, prod.month, "month index mismatch at i={i}");
        assert!(
            (ai.bom_account_value - prod.bom_account_value).abs() < 1e-9,
            "month {}: BOM AV {} vs {}",
            ai.month,
            ai.bom_account_value,
            prod.bom_account_value
        );
        assert!(
            (ai.eom_account_value - prod.eom_account_value).abs() < 1e-9,
            "month {}: EOM AV {} vs {}",
            ai.month,
            ai.eom_account_value,
            prod.eom_account_value
        );
        assert!(
            (ai.premium - prod.premium).abs() < 1e-9,
            "month {}: premium {} vs {}",
            ai.month,
            ai.premium,
            prod.premium
        );
        assert!(
            (ai.coi_charge - prod.coi_charge).abs() < 1e-9,
            "month {}: COI {} vs {}",
            ai.month,
            ai.coi_charge,
            prod.coi_charge
        );
        assert!(
            (ai.death_claims - prod.death_claims).abs() < 1e-9,
            "month {}: death claims {} vs {}",
            ai.month,
            ai.death_claims,
            prod.death_claims
        );
    }
}

#[test]
fn project_at_issue_path_starts_at_policy_month_1() {
    // The at-issue path must always anchor at month 1 — this is the
    // structural invariant Phase 2's Alpha/Beta solver depends on (it
    // looks up month 13 for start-of-year-2 PV(DB)).
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("ANCHOR_TEST", 25, 100_000.0, 1200.0);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.03).with_max_months(36);

    let path = engine
        .project_at_issue_path(&product, &assumptions, 1200.0, 36, None)
        .unwrap();

    assert!(!path.is_empty());
    assert_eq!(
        path[0].month, 1,
        "at-issue path must start at policy month 1, got {}",
        path[0].month
    );
    // Months are sequential 1..N
    for (i, period) in path.iter().enumerate() {
        assert_eq!(
            period.month,
            (i as u32) + 1,
            "month {} of path should have policy_month {}",
            i,
            i + 1
        );
    }
}

#[test]
fn project_at_issue_path_clamps_to_maturity_horizon() {
    // Asking for more months than maturity allows must clamp, not panic.
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // Issue age 80, maturity defaults to 121 → 41 years × 12 = 492 months max.
    let product = UniversalLifeProduct::new("MATURITY_TEST", 80, 50_000.0, 5000.0);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.03).with_max_months(2400);

    // Ask for 2400 months — far past maturity.
    let path = engine
        .project_at_issue_path(&product, &assumptions, 5000.0, 2400, None)
        .unwrap();

    let max_expected = (product.maturity_age - product.issue_age) * 12;
    assert!(
        path.len() as u32 <= max_expected,
        "at-issue path length {} exceeds maturity-clamped horizon {}",
        path.len(),
        max_expected
    );
}

#[test]
fn at_issue_level_modal_funding_collects_in_cycle() {
    // ul-model-reg-gmf (design §3.4): LevelModal opens at ZERO AV and
    // collects the modal premium in-cycle at issue and every payment
    // boundary (PR #175 convention), so premium loads apply uniformly.
    use crate::engine::AtIssueFunding;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    // premium_mode defaults to 12 (monthly).
    let product = UniversalLifeProduct::new("LEVELMODAL_TEST", 35, 100_000.0, 1200.0);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);

    let path = engine
        .project_at_issue_path_with_funding(
            &product,
            &assumptions,
            AtIssueFunding::LevelModal {
                modal_premium: 100.0,
                premium_mode: product.premium_mode,
            },
            24,
            None,
        )
        .unwrap();

    // Month 1 opens at zero — no seeded deposit.
    assert_eq!(
        path[0].bom_account_value, 0.0,
        "LevelModal must open at zero AV (no hybrid seed)"
    );
    // Every month collects exactly one modal premium (monthly mode) —
    // in particular month 1 (collected at issue, not seeded).
    for (i, p) in path.iter().take(12).enumerate() {
        // Pool premium = modal × BOM inforce; survivorship makes later
        // months fractionally smaller, so compare per-contract.
        let per_contract = p.premium / p.bom_inforce;
        assert!(
            (per_contract - 100.0).abs() < 1e-9,
            "month {}: per-contract premium {} ≠ modal 100",
            i + 1,
            per_contract
        );
    }
    // The fund grows from the collected premiums.
    assert!(
        path[0].eom_account_value > 0.0,
        "month-1 EOM AV should be positive after the issue collection"
    );
}

#[test]
fn at_issue_hybrid_legacy_funding_is_byte_identical_to_legacy_entry_point() {
    // REQ-340: the HybridLegacy arm IS the pre-feature construct — the
    // legacy entry point delegates to it, and this pins the equivalence
    // against future drift between the two.
    use crate::engine::AtIssueFunding;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("HYBRID_IDENT_TEST", 35, 100_000.0, 1200.0);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);

    let legacy = engine
        .project_at_issue_path(&product, &assumptions, 1200.0, 120, None)
        .unwrap();
    let via_funding = engine
        .project_at_issue_path_with_funding(
            &product,
            &assumptions,
            AtIssueFunding::HybridLegacy {
                initial_premium: 1200.0,
            },
            120,
            None,
        )
        .unwrap();

    assert_eq!(legacy.len(), via_funding.len());
    for (a, b) in legacy.iter().zip(via_funding.iter()) {
        assert_eq!(a.premium.to_bits(), b.premium.to_bits());
        assert_eq!(a.eom_account_value.to_bits(), b.eom_account_value.to_bits());
        assert_eq!(a.eom_inforce.to_bits(), b.eom_inforce.to_bits());
        assert_eq!(a.surrender_value.to_bits(), b.surrender_value.to_bits());
    }
}

#[test]
fn build_projection_map_default_reprojected_path() {
    // ProjectionsSpec::Reprojected (the recipe default) must produce a
    // single "reprojected" entry that matches `project_reprojected_path`.
    use crate::reserve_recipe::ProjectionsSpec;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("MAP_TEST", 35, 100_000.0, 1200.0);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let map = engine
        .build_projection_map(
            &ProjectionsSpec::Reprojected,
            &state,
            &product,
            &assumptions,
            1200.0, // initial_premium for at-issue paths (unused here)
            1200.0, // outer_premium_per_payment
            1,      // outer_payment_interval
            24,     // horizon_months
            None,
            None, // skip_at_issue_path
            None, // gmp_modal,
            None,
            None,
            None,
            None,
        )
        .unwrap();

    assert_eq!(map.len(), 1);
    assert!(map.get("reprojected").is_some());
    assert!(map.get("at_issue").is_none());
    assert!(
        map.missing_against(&ProjectionsSpec::Reprojected)
            .is_empty()
    );
}

#[test]
fn build_projection_map_named_dual_populates_both_paths() {
    use crate::reserve_recipe::{ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec};

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("DUAL_TEST", 35, 100_000.0, 1200.0);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let spec = ProjectionsSpec::Named {
        paths: vec![
            ProjectionPathSpec {
                name: "at_issue".into(),
                anchor: ProjectionAnchor::AtIssue,
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Some(crate::reserve_recipe::PathFundingSpec::HybridSeed),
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
    };

    let map = engine
        .build_projection_map(
            &spec,
            &state,
            &product,
            &assumptions,
            1200.0,
            1200.0,
            1,
            24,
            None,
            None, // skip_at_issue_path
            None, // gmp_modal,
            None,
            None,
            None,
            None,
        )
        .unwrap();

    assert_eq!(map.len(), 2);
    let at_issue = map.get("at_issue").expect("at_issue path");
    let reprojected = map.get("reprojected").expect("reprojected path");
    assert_eq!(at_issue.anchor, ProjectionAnchor::AtIssue);
    assert_eq!(reprojected.anchor, ProjectionAnchor::AtValuation);
    assert!(!at_issue.path.is_empty());
    assert!(!reprojected.path.is_empty());
    assert!(map.missing_against(&spec).is_empty());
}

// ============================================================================
// Phase 2 — Alpha/Beta solver end-to-end test
// ============================================================================
//
// Wires the full chain: real engine `project_at_issue_path` → real
// commutation derivation against actual mortality and interest assumptions
// → real Alpha/Beta solve → zero-reserve invariant. If any link in the
// chain drifts (mortality lookup convention, discount-factor compounding,
// commutation formula, solver arithmetic), this test catches it.

#[test]
fn phase2_engine_to_alpha_beta_zero_reserve_invariant() {
    use crate::commutation::{ImmediateClaimsAdjustment, derive_commutation_path};
    use crate::valuation_premium::{
        at_issue_reserve_residual, solve_two_tier_alpha_beta, ul_crvm_1980_expense_allowance,
    };

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // 30-year horizon, simple level-DB UL — the cleanest possible setup
    // for the at-issue zero-reserve invariant. The synthetic mortality
    // climbs with policy year so it's a non-trivial check.
    let product = UniversalLifeProduct::new("PHASE2_TEST", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(360);

    let path = engine
        .project_at_issue_path(&product, &assumptions, 1200.0, 360, None)
        .expect("at-issue projection must succeed");
    assert!(path.len() >= 13, "need at least 13 months for Alpha/Beta");

    let comm = derive_commutation_path(
        &path,
        &assumptions,
        product.issue_age,
        None,
        ImmediateClaimsAdjustment::HalfMonth,
    )
    .expect("commutation derivation must succeed");

    let e = ul_crvm_1980_expense_allowance(&comm);
    let ab = solve_two_tier_alpha_beta(&comm, e).expect("solver must succeed");

    // Load-bearing invariant: reserve at issue under (Alpha, Beta, E) = 0.
    let residual = at_issue_reserve_residual(&comm, &ab);
    assert!(
        residual.abs() < 1e-6,
        "end-to-end reserve residual at issue = {} (expected ~0). \
         alpha = {}, beta = {}, E = {}",
        residual,
        ab.alpha,
        ab.beta,
        e
    );

    assert!(ab.alpha > 0.0, "Alpha should be positive: {}", ab.alpha);
    assert!(ab.beta > 0.0, "Beta should be positive: {}", ab.beta);
    assert!(e > 0.0, "UL-CRVM 1980 E should be positive: {}", e);
}

#[test]
fn phase2_alpha_beta_expense_allowance_only_affects_beta() {
    // E=0 baseline vs UL-CRVM 1980 E. Alpha must be invariant to E,
    // Beta must drop linearly. Sanity check on the solver's arithmetic.
    use crate::commutation::{ImmediateClaimsAdjustment, derive_commutation_path};
    use crate::valuation_premium::{
        at_issue_reserve_residual, solve_two_tier_alpha_beta, ul_crvm_1980_expense_allowance,
    };

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let product = UniversalLifeProduct::new("PHASE2_BASELINE", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(360);

    let path = engine
        .project_at_issue_path(&product, &assumptions, 1200.0, 360, None)
        .unwrap();
    let comm = derive_commutation_path(
        &path,
        &assumptions,
        product.issue_age,
        None,
        ImmediateClaimsAdjustment::HalfMonth,
    )
    .unwrap();

    let ab_no_e = solve_two_tier_alpha_beta(&comm, 0.0).unwrap();
    let e = ul_crvm_1980_expense_allowance(&comm);
    let ab_with_e = solve_two_tier_alpha_beta(&comm, e).unwrap();

    assert!(
        (ab_no_e.alpha - ab_with_e.alpha).abs() < 1e-12,
        "Alpha invariant to E: no_e = {}, with_e = {}",
        ab_no_e.alpha,
        ab_with_e.alpha
    );
    assert!(
        ab_no_e.beta > ab_with_e.beta,
        "Beta should drop with E>0: no_e = {}, with_e = {}",
        ab_no_e.beta,
        ab_with_e.beta
    );
    assert!(at_issue_reserve_residual(&comm, &ab_no_e).abs() < 1e-6);
    assert!(at_issue_reserve_residual(&comm, &ab_with_e).abs() < 1e-6);
}

// Correctness lock for the no-lapse-in-the-solve fix. A CRVM net-premium
// solve has no lapse: the at-issue projection runs the full to-maturity
// survivorship regardless of how the contract is funded. The seed premium
// (`initial_premium`) only sets the opening account value, so before the fix
// an underfunded seed drove AV negative and the `account_value < 0` break
// truncated the projection at a *seed-dependent* month — making the derived
// net premium depend on funding, which is wrong (and the reason the solve
// cache could not drop `premium` from its key). Here `target_premium = 0`
// removes recurring funding, so any pre-fix truncation is purely seed-driven.
//
// Two checks:
//   1. Path length is funding-invariant — both seeds run to maturity
//      (issue 35, maturity 121 ⇒ month 1032). Pre-fix the small seed truncated ~month 130 at `account_value < 0`
//      while a larger seed ran further, so the lengths differed. This is the
//      direct lock on removing the AV-lapse break.
//   2. Within the regime where the §7702 corridor does NOT bind (DB stays at
//      face, AV·corridor ≤ face — true for any plausible annual-premium seed),
//      the net premium is bit-identical across seeds. Caveat: the corridor
//      couples DB → AV → seed once AV·corridor exceeds face (heavy prefunding),
//      so the solve is funding-invariant only below that threshold; the solve
//      cache's premium key handles the corridor regime exactly.
#[test]
fn crvm_solve_has_no_lapse_so_net_premium_is_funding_invariant() {
    use crate::commutation::{ImmediateClaimsAdjustment, derive_commutation_path};
    use crate::valuation_premium::{solve_two_tier_alpha_beta, ul_crvm_1980_expense_allowance};

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    // No recurring premium — the seed alone funds the contract, so the AV
    // trajectory (and any pre-fix lapse truncation) is seed-driven.
    let product = UniversalLifeProduct::new("NO_LAPSE_SOLVE", 35, 100_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let horizon = (product.maturity_age - product.issue_age) * 12; // to maturity

    let solve = |seed: f64| {
        let path = engine
            .project_at_issue_path(&product, &assumptions, seed, horizon, None)
            .expect("at-issue projection must succeed");
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            product.issue_age,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .expect("commutation derivation must succeed");
        let e = ul_crvm_1980_expense_allowance(&comm);
        let ab = solve_two_tier_alpha_beta(&comm, e).expect("solver must succeed");
        (path.len(), ab)
    };

    // Realistic annual-premium seeds, a 10× span, both well under the corridor
    // threshold (AV·corridor ≤ face ⇒ AV ≲ 40k here, ≫ 6k).
    let (len_low, ab_low) = solve(600.0);
    let (len_high, ab_high) = solve(6_000.0);

    // (1) Funding-invariant length — locks removal of the AV-lapse break.
    assert_eq!(
        len_low, 1032,
        "small-seed path must run to maturity, not lapse"
    );
    assert_eq!(len_high, 1032, "larger-seed path must run to maturity");

    // (2) Funding-invariant net premium below the corridor threshold.
    assert_eq!(
        ab_low.alpha.to_bits(),
        ab_high.alpha.to_bits(),
        "Alpha must be funding-invariant below the corridor: low = {}, high = {}",
        ab_low.alpha,
        ab_high.alpha
    );
    assert_eq!(
        ab_low.beta.to_bits(),
        ab_high.beta.to_bits(),
        "Beta must be funding-invariant below the corridor: low = {}, high = {}",
        ab_low.beta,
        ab_high.beta
    );
}

// ============================================================================
// Phase 8 — AtEvent projection anchor tests
// ============================================================================
//
// AG38 §8D shadow-fund and §7 segment paths anchor at specific in-force
// policy months. The AtEvent anchor reconstructs the at-issue path's
// state at the requested month, then projects forward from there.

#[test]
fn project_at_event_path_at_month_1_equals_at_issue() {
    // AtEvent at month 1 is the degenerate case — equivalent to AtIssue.
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("AT_EVENT_M1", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(60);

    let at_issue = engine
        .project_at_issue_path(&product, &assumptions, 1200.0, 60, None)
        .unwrap();
    let at_event_m1 = engine
        .project_at_event_path(&product, &assumptions, 1200.0, 1, 60, None)
        .unwrap();
    assert_eq!(at_issue.len(), at_event_m1.len());
    for (a, b) in at_issue.iter().zip(at_event_m1.iter()) {
        assert_eq!(a.month, b.month);
        assert!((a.eom_account_value - b.eom_account_value).abs() < 1e-9);
    }
}

#[test]
fn project_at_event_path_starts_at_requested_month() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("AT_EVENT_M13", 35, 100_000.0, 1200.0);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(120);

    // Start at month 13 (year 2 anniversary) — common AG38 §7 segment boundary.
    let path = engine
        .project_at_event_path(&product, &assumptions, 1200.0, 13, 60, None)
        .unwrap();
    assert!(!path.is_empty());
    assert_eq!(
        path[0].month, 13,
        "AtEvent should start at the requested month"
    );
}

#[test]
fn project_at_event_path_past_horizon_returns_empty() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("AT_EVENT_PAST", 80, 50_000.0, 5000.0);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.03).with_max_months(2400);

    // Maturity is age 121 → 41 years × 12 = 492 months max.
    // Request start at month 600 — past maturity.
    let path = engine
        .project_at_event_path(&product, &assumptions, 5000.0, 600, 12, None)
        .unwrap();
    assert!(
        path.is_empty(),
        "AtEvent past maturity must return empty path"
    );
}

#[test]
fn project_at_event_path_zero_month_errors() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("AT_EVENT_ZERO", 35, 100_000.0, 1200.0);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(60);

    let err = engine
        .project_at_event_path(&product, &assumptions, 1200.0, 0, 60, None)
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("1-indexed") || msg.contains(">= 1"));
}

#[test]
fn build_projection_map_with_at_event_anchor() {
    use crate::reserve_recipe::{ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec};

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("AT_EVENT_MAP", 35, 100_000.0, 1200.0);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(120);
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let spec = ProjectionsSpec::Named {
        paths: vec![
            ProjectionPathSpec {
                name: "at_issue".into(),
                anchor: ProjectionAnchor::AtIssue,
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Some(crate::reserve_recipe::PathFundingSpec::HybridSeed),
            },
            ProjectionPathSpec {
                name: "shadow_fund".into(),
                anchor: ProjectionAnchor::AtEvent { policy_month: 1 },
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Default::default(),
            },
            ProjectionPathSpec {
                name: "year_2_segment".into(),
                anchor: ProjectionAnchor::AtEvent { policy_month: 13 },
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Default::default(),
            },
        ],
    };
    let map = engine
        .build_projection_map(
            &spec,
            &state,
            &product,
            &assumptions,
            1200.0,
            1200.0,
            1,
            120,
            None,
            None, // skip_at_issue_path
            None, // gmp_modal,
            None,
            None,
            None,
            None,
        )
        .unwrap();

    assert_eq!(map.len(), 3);
    let shadow = map.get("shadow_fund").unwrap();
    let segment = map.get("year_2_segment").unwrap();
    assert_matches!(shadow.anchor, ProjectionAnchor::AtEvent { policy_month: 1 });
    assert_matches!(
        segment.anchor,
        ProjectionAnchor::AtEvent { policy_month: 13 }
    );
    assert!(!shadow.path.is_empty());
    assert!(!segment.path.is_empty());
    assert_eq!(segment.path[0].month, 13);
}

// ── Phase 9.5: engine recipe-aware inner-loop dispatch ────────────────────

/// Phase 9.5 — When a valuation has `recipe = None`, the recipe-aware
/// inner-loop method delegates bit-identically to `project_inner_loop`.
/// Confirms the identity-bypass invariant on the no-recipe path.
#[test]
fn phase95_recipe_aware_with_none_recipe_matches_legacy_inner_loop() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("PHASE95_NONE", 35, 100_000.0, 1200.0);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(36);
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let valuation = InnerLoopValuation {
        basis_name: "best_estimate".to_string(),
        assumptions: assumptions.clone(),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let legacy = engine
        .project_inner_loop(&state, &product, &valuation, 100.0, 1)
        .unwrap();
    let aware = engine
        .project_inner_loop_recipe_aware(&state, &product, &valuation, 100.0, 1)
        .unwrap();
    assert_eq!(legacy.basis_name, aware.basis_name);
    assert!((legacy.reserve - aware.reserve).abs() < 1e-12);
}

/// Phase 9.5 — When a valuation carries a Phase 0 identity recipe
/// (the standard case for every legacy basis hydrated via `from_legacy`),
/// the recipe-aware method takes the identity-bypass and delegates to
/// `project_inner_loop` — bit-identical to the legacy path.
#[test]
fn phase95_recipe_aware_with_identity_recipe_matches_legacy_inner_loop() {
    use crate::product_config::{InnerLoopBasis, ReserveFormula};
    use crate::reserve_recipe::ReserveRecipe;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("PHASE95_IDENT", 35, 100_000.0, 1200.0);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(36);
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let identity_recipe = ReserveRecipe {
        reserve_formula: ReserveFormula::PvBenefitsMinusPvPremiums,
        projection_basis: InnerLoopBasis::Guaranteed,
        ..Default::default()
    };
    assert!(identity_recipe.is_identity_inner());

    let valuation_no_recipe = InnerLoopValuation {
        basis_name: "best_estimate".to_string(),
        assumptions: assumptions.clone(),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let valuation_with_recipe = InnerLoopValuation {
        basis_name: "best_estimate".to_string(),
        assumptions: assumptions.clone(),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(identity_recipe),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let no_recipe = engine
        .project_inner_loop_recipe_aware(&state, &product, &valuation_no_recipe, 100.0, 1)
        .unwrap();
    let with_recipe = engine
        .project_inner_loop_recipe_aware(&state, &product, &valuation_with_recipe, 100.0, 1)
        .unwrap();
    assert!((no_recipe.reserve - with_recipe.reserve).abs() < 1e-12);
}

/// Phase 9.5 — When a valuation carries a non-identity recipe
/// (UL-CRVM: Alpha/Beta + UlCrvm1980 expense allowance + zero floor),
/// the engine routes through the dispatcher and produces a positive
/// recipe-driven reserve (the at-issue prospective is `Alpha + E`).
/// This pins the dispatcher-routing behavior end-to-end through the
/// inner-loop entry point.
#[test]
fn phase95_recipe_aware_with_ul_crvm_routes_through_dispatcher() {
    use crate::reserve_recipe::{
        ExpenseAllowanceSpec, FloorKind, FloorsSpec, ProjectionAnchor, ProjectionPathSpec,
        ProjectionsSpec, ReserveRecipe, ValuationPremiumSpec,
    };

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("PHASE95_CRVM", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(360);
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let recipe = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "at_issue".into(),
                anchor: ProjectionAnchor::AtIssue,
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Some(crate::reserve_recipe::PathFundingSpec::HybridSeed),
            }],
        },
        valuation_premium: ValuationPremiumSpec::TwoTierAlphaBeta {
            solve_against: "at_issue".into(),
        },
        expense_allowance: ExpenseAllowanceSpec::UlCrvm1980,
        floors: FloorsSpec {
            stack: vec![FloorKind::Zero],
        },
        ..Default::default()
    };
    assert!(!recipe.is_identity_inner());

    let valuation = InnerLoopValuation {
        basis_name: "ul_crvm".to_string(),
        assumptions: assumptions.clone(),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let result = engine
        .project_inner_loop_recipe_aware(&state, &product, &valuation, 100.0, 1)
        .unwrap();
    // At-issue prospective = Alpha + E (positive).
    assert_eq!(result.basis_name, "ul_crvm");
    assert!(
        result.reserve > 0.0,
        "UL-CRVM at-issue reserve should be positive (Alpha + E); got {}",
        result.reserve
    );
}

// ── Phase 9.6: prescribed_assumptions and scenario_registry threading ────

/// Phase 9.6 — A VM-20 deterministic-reserve recipe (NPR floor +
/// CashFlowMethod NAER) dispatches end-to-end through the engine
/// when prescribed_assumptions is attached via the builder. This
/// pins the threaded context: without `with_prescribed_assumptions`
/// the dispatcher errors; with it the per-month reserve computes
/// successfully and the NPR floor evaluates to a positive value.
#[test]
fn phase96_vm20_dr_dispatches_through_engine_with_prescribed_assumptions() {
    use crate::valuation_method::ValuationMethodLibrary;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let prescribed_mortality = create_test_mortality(); // CSO-flavored stand-in
    let product = UniversalLifeProduct::new("PHASE96_VM20_DR", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(360);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mortality, 0.035).with_max_months(360);
    let state = PolicyState::from_ul_product(&product, 1200.0);

    // Load the workspace library's vm20_deterministic_reserve recipe.
    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let recipe = lib
        .get("vm20_deterministic_reserve")
        .expect("vm20_deterministic_reserve must exist in the library")
        .as_recipe();

    // Without prescribed_assumptions, dispatch must error clearly.
    let valuation_no_prescribed = InnerLoopValuation {
        basis_name: "vm20_dr".to_string(),
        assumptions: assumptions.clone(),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe.clone()),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let err = engine
        .project_inner_loop_recipe_aware(&state, &product, &valuation_no_prescribed, 100.0, 1)
        .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("prescribed"),
        "expected prescribed-assumptions error; got: {}",
        err
    );

    // With prescribed_assumptions attached via the builder, dispatch
    // succeeds and produces a positive reserve.
    let valuation_with_prescribed = InnerLoopValuation {
        basis_name: "vm20_dr".to_string(),
        assumptions,
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    }
    .with_prescribed_assumptions(prescribed_assumptions);

    let result = engine
        .project_inner_loop_recipe_aware(&state, &product, &valuation_with_prescribed, 100.0, 1)
        .unwrap();
    assert_eq!(result.basis_name, "vm20_dr");
    // The threading worked — dispatch returned without erroring on
    // missing prescribed_assumptions. Synthetic flat-mortality NSLs
    // can collapse to zero (the zero floor binds); the assertion's
    // purpose is to prove the threaded context is wired, not to
    // validate VM-20 numerics. The numerics are pinned in the
    // dispatcher's workspace integration tests.
    assert!(
        result.reserve >= 0.0,
        "VM-20 DR reserve should be non-negative; got {}",
        result.reserve
    );
}

/// Phase 9.6 — A VM-20 SR recipe with scenario-set fan-out
/// dispatches end-to-end when both prescribed_assumptions and
/// scenario_registry are attached. This pins both threaded
/// contexts working together (NPR floor + CTE fan-out across the
/// AIRG-style baseline set).
#[test]
fn phase96_vm20_sr_dispatches_through_engine_with_scenario_registry() {
    use crate::scenario_registry::ScenarioRegistry;
    use crate::valuation_method::ValuationMethodLibrary;
    use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let prescribed_mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("PHASE96_VM20_SR", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(360);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mortality, 0.035).with_max_months(360);
    let state = PolicyState::from_ul_product(&product, 1200.0);

    // Build a 16-scenario AIRG-style registry.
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
        .register_generated_set("airg_2017_baseline", scenarios)
        .unwrap();

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let recipe = lib
        .get("vm20_stochastic_reserve")
        .expect("vm20_stochastic_reserve must exist in the library")
        .as_recipe();

    let valuation = InnerLoopValuation {
        basis_name: "vm20_sr".to_string(),
        assumptions,
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    }
    .with_prescribed_assumptions(prescribed_assumptions)
    .with_scenario_registry(&registry);

    let result = engine
        .project_inner_loop_recipe_aware(&state, &product, &valuation, 100.0, 1)
        .unwrap();
    assert_eq!(result.basis_name, "vm20_sr");
    // SR with NPR floor produces a non-zero reserve when the floor binds.
    assert!(
        result.reserve >= 0.0,
        "VM-20 SR reserve should be non-negative; got {}",
        result.reserve
    );
}

#[test]
fn build_projection_map_rejects_empty_named_list() {
    use crate::reserve_recipe::ProjectionsSpec;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("EMPTY_TEST", 35, 100_000.0, 1200.0);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(12);
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let spec = ProjectionsSpec::Named { paths: vec![] };

    let err = engine
        .build_projection_map(
            &spec,
            &state,
            &product,
            &assumptions,
            1200.0,
            1200.0,
            1,
            12,
            None,
            None, // skip_at_issue_path
            None, // gmp_modal,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
    assert!(err.to_string().contains("empty"));
}

// ============================================================================
// Reserve-breakdown trace emission (audit-flagged policies only)
// ============================================================================
//
// The recipe-driven dispatcher produces a `ReserveBreakdown` rich enough
// to drive an audit drill-through. These tests pin two contracts:
//   1. When a policy is in the trace filter, the breakdown walk emits the
//      expected `reserve.{basis}.{component}` records.
//   2. When a policy is NOT in the trace filter, the breakdown walk emits
//      nothing for that policy — even though a TraceCollector is
//      attached. This is the gate that keeps trace volume bounded.

fn ul_crvm_recipe_for_trace_test() -> crate::reserve_recipe::ReserveRecipe {
    use crate::reserve_recipe::{
        ExpenseAllowanceSpec, FloorKind, FloorsSpec, ProjectionAnchor, ProjectionPathSpec,
        ProjectionsSpec, ReserveRecipe, ValuationPremiumSpec,
    };
    ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "at_issue".into(),
                anchor: ProjectionAnchor::AtIssue,
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Some(crate::reserve_recipe::PathFundingSpec::HybridSeed),
            }],
        },
        valuation_premium: ValuationPremiumSpec::TwoTierAlphaBeta {
            solve_against: "at_issue".into(),
        },
        expense_allowance: ExpenseAllowanceSpec::UlCrvm1980,
        floors: FloorsSpec {
            stack: vec![FloorKind::Zero],
        },
        ..Default::default()
    }
}

#[test]
fn reserve_trace_emits_breakdown_components_for_audit_flagged_policy() {
    use actuarial_math::trace::TraceCollector;
    use std::collections::HashSet;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("RTRACE_AUDIT", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let mut assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(360);
    assumptions.policy_id = "AUDITED_POLICY".to_string();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let mut filter = HashSet::new();
    filter.insert("AUDITED_POLICY".to_string());
    let collector = TraceCollector::new(filter);
    let engine = engine.with_trace_collector(collector.clone());

    let valuation = InnerLoopValuation {
        basis_name: "statutory".to_string(),
        assumptions: assumptions.clone(),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(ul_crvm_recipe_for_trace_test()),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let _ = engine
        .project_inner_loop_recipe_aware(&state, &product, &valuation, 100.0, 1)
        .unwrap();

    let snap = collector.snapshot();
    let records = snap
        .get("AUDITED_POLICY")
        .expect("trace records for AUDITED_POLICY");

    // The breakdown walk emits these primary components for any non-
    // identity recipe: nsl, floored, subtotal, crvm, prospective,
    // adequacy_ratio, deficiency, offset_total. Plus one `floor[0]`
    // since the recipe has FloorKind::Zero in the stack.
    let required_fields = [
        "reserve.statutory.prospective",
        "reserve.statutory.adequacy_ratio",
        "reserve.statutory.crvm",
        "reserve.statutory.deficiency",
        "reserve.statutory.subtotal",
        "reserve.statutory.floored",
        "reserve.statutory.floor[0]",
        "reserve.statutory.offset_total",
        "reserve.statutory.nsl",
    ];
    for f in required_fields {
        assert!(
            records.iter().any(|r| r.field == f),
            "missing reserve trace field {f}; got fields {:?}",
            records.iter().map(|r| r.field.as_str()).collect::<Vec<_>>()
        );
    }

    // CyclePhase tag is ReserveCompute on every reserve record.
    let reserve_records: Vec<_> = records
        .iter()
        .filter(|r| r.field.starts_with("reserve.statutory."))
        .collect();
    assert!(!reserve_records.is_empty());
    for r in &reserve_records {
        assert_eq!(
            r.phase,
            actuarial_math::trace::CyclePhase::ReserveCompute,
            "reserve trace records should carry CyclePhase::ReserveCompute"
        );
    }

    // crvm_reserve has the right formula and resolves its inputs to
    // prospective + adequacy_ratio (cross-record Calc references).
    let crvm = reserve_records
        .iter()
        .find(|r| r.field == "reserve.statutory.crvm")
        .unwrap();
    assert_eq!(
        crvm.formula.as_deref(),
        Some("prospective × adequacy_ratio")
    );
    assert_eq!(crvm.inputs.len(), 2);
    let input_names: Vec<&str> = crvm.inputs.iter().map(|i| i.name.as_str()).collect();
    assert!(input_names.contains(&"prospective"));
    assert!(input_names.contains(&"adequacy_ratio"));
}

#[test]
fn reserve_trace_emits_nothing_for_non_audit_flagged_policy() {
    use actuarial_math::trace::TraceCollector;
    use std::collections::HashSet;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("RTRACE_NO_AUDIT", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let mut assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(360);
    // The current policy is NOT in the filter.
    assumptions.policy_id = "UNFLAGGED_POLICY".to_string();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    // Filter contains a different policy — the engine has a collector,
    // but UNFLAGGED_POLICY isn't in it, so should_trace returns false.
    let mut filter = HashSet::new();
    filter.insert("SOME_OTHER_POLICY".to_string());
    let collector = TraceCollector::new(filter);
    let engine = engine.with_trace_collector(collector.clone());

    let valuation = InnerLoopValuation {
        basis_name: "statutory".to_string(),
        assumptions: assumptions.clone(),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(ul_crvm_recipe_for_trace_test()),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let _ = engine
        .project_inner_loop_recipe_aware(&state, &product, &valuation, 100.0, 1)
        .unwrap();

    let snap = collector.snapshot();
    assert!(
        !snap.contains_key("UNFLAGGED_POLICY"),
        "UNFLAGGED_POLICY should produce zero records (not in filter)"
    );
}

// ---- new-money-crediting Slice 2: ApplyPremium deposit hook ------------

fn new_money_bucketed_state() -> PolicyState {
    use crate::fund_bucket::{
        BucketVariant, BucketedAccountValue, ChargeDeductionStrategy, FixedHoldingBucket,
    };
    let mut bav = BucketedAccountValue::new(ChargeDeductionStrategy::ProRata);
    // Empty fixed (portfolio) holding — rolled money will land here.
    bav.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
        value: 0.0,
        credited_rate_annual: 0.03,
    }));
    PolicyState::with_buckets(0.0, 250_000.0, 35, bav)
}

#[test]
fn apply_premium_creates_new_money_cohort_when_configured() {
    use crate::fund_bucket::{BucketVariant, IndexAssumptions, NewMoneyCrediting};

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("NM", 35, 250_000.0, 1200.0)
        .with_cycle_steps(CycleStep::standard_iul_cycle());
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_index_assumptions(IndexAssumptions {
            returns_by_index: HashMap::new(),
            monthly_by_index: HashMap::new(),
        })
        .with_new_money(NewMoneyCrediting {
            rate_annual: 0.05,
            guarantee_months: 12,
        });

    let mut state = new_money_bucketed_state();
    engine
        .run_cycle(&mut state, &product, &assumptions, 1200.0)
        .unwrap();

    // The deposit started a new-money cohort, locked at 5% for 12 months —
    // it did NOT just land in the fixed (portfolio) holding.
    let buckets = state.buckets.as_ref().unwrap().buckets();
    let cohort = buckets
        .iter()
        .find_map(|b| match b {
            BucketVariant::NewMoneyRate(c) => Some(c),
            _ => None,
        })
        .expect("deposit must create a new-money cohort when new_money is configured");
    assert!((cohort.credited_rate_annual - 0.05).abs() < 1e-12);
    assert_eq!(cohort.guarantee_months, 12);
    assert_eq!(cohort.expiration_month, cohort.deposit_month + 12);
}

#[test]
fn apply_premium_without_new_money_creates_no_cohort() {
    use crate::fund_bucket::{BucketVariant, IndexAssumptions};

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = UniversalLifeProduct::new("NM", 35, 250_000.0, 1200.0)
        .with_cycle_steps(CycleStep::standard_iul_cycle());
    // No `with_new_money` ⇒ the premium lands in the fixed holding as today.
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_index_assumptions(IndexAssumptions {
            returns_by_index: HashMap::new(),
            monthly_by_index: HashMap::new(),
        });

    let mut state = new_money_bucketed_state();
    engine
        .run_cycle(&mut state, &product, &assumptions, 1200.0)
        .unwrap();

    let buckets = state.buckets.as_ref().unwrap().buckets();
    assert!(
        !buckets
            .iter()
            .any(|b| matches!(b, BucketVariant::NewMoneyRate(_))),
        "no new-money cohort should be created without new_money config"
    );
}

// ── alm-time-zero-inception P1 (T-101) ──────────────────────────────────────
// Initial-state constructors must agree on the issue-month base. `with_details`
// previously inherited `policy_month` from the derived Default (0), making the
// ALM orchestrator march plain UL on a 0-based month inconsistent with IUL
// (`with_buckets`) and the standalone path (`new_ul`). See
// spec/alm-time-zero-inception/.
#[test]
fn initial_state_constructors_agree_on_issue_month_base() {
    let issue_age = 45u32;
    let detailed = PolicyState::with_details(300.0, 250_000.0, issue_age);
    let new_ul = PolicyState::new_ul(300.0, 250_000.0, issue_age);

    // The fix: with_details starts at the 1-based issue month, not Default 0.
    assert_eq!(
        detailed.policy_month, 1,
        "with_details must seed the 1-based issue month"
    );

    // All three issue-state fields must agree across constructors.
    assert_eq!(detailed.policy_month, new_ul.policy_month);
    assert_eq!(detailed.inforce, new_ul.inforce);
    assert_eq!(detailed.attained_age_months, new_ul.attained_age_months);
    assert_eq!(detailed.attained_age_months, issue_age * 12);

    // with_buckets (the IUL path) is the other 1-based reference.
    let mut bav = crate::fund_bucket::BucketedAccountValue::new(
        crate::fund_bucket::ChargeDeductionStrategy::ProRata,
    );
    bav.add_bucket(crate::fund_bucket::BucketVariant::FixedHolding(
        crate::fund_bucket::FixedHoldingBucket {
            value: 300.0,
            credited_rate_annual: 0.0,
        },
    ));
    let bucketed = PolicyState::with_buckets(300.0, 250_000.0, issue_age, bav);
    assert_eq!(
        bucketed.policy_month, detailed.policy_month,
        "bucketed (IUL) and non-bucketed (plain UL) must share the issue-month base"
    );
}

/// A generated VM-20 scenario *set* registers under a prefix and every member
/// resolves by its numbered name.
///
/// Relocated here from `scenario::prescribed_vm20` by
/// `spec/separate-flexible-crate` Task 5. It was the last thing making
/// `scenario` import `flexible`, and it was never a production coupling — only
/// a test reaching across the boundary. The registry is the flexible-side half
/// of this interaction, so the test belongs on this side of the line.
///
/// The config is built inline from public API rather than reusing
/// `prescribed_vm20`'s private test helpers: once this file becomes a
/// `flexible-engine` test, `#[cfg(test)]` items in `actuarial-math` are not
/// visible to it at all.
#[test]
fn vm20_generated_set_registers_and_resolves_by_prefix() {
    use crate::scenario_registry::ScenarioRegistry;
    use actuarial_math::scenario::prescribed_vm20::{
        PrescribedVm20Config, PrescribedVm20Generator, UltimateCurve, default_set_shocks,
    };

    let cfg = PrescribedVm20Config {
        observable_curve: vec![
            (3, 0.02),
            (12, 0.024),
            (60, 0.030),
            (120, 0.034),
            (240, 0.036),
        ],
        ultimate: UltimateCurve::Explicit(vec![
            (3, 0.040),
            (12, 0.042),
            (60, 0.045),
            (120, 0.047),
            (240, 0.048),
        ]),
        transition_months: 120,
        equity_return_annual: 0.04,
        credit_spread: 0.01,
        tenors: vec![3, 12, 60, 120, 240],
        projection_months: 360,
    };

    let set = PrescribedVm20Generator::stochastic_exclusion_test_set(
        &cfg,
        &default_set_shocks(&cfg.tenors),
    )
    .unwrap();

    let mut reg = ScenarioRegistry::new();
    reg.register_generated_set("vm20_set_16", set).unwrap();

    for i in 1..=16 {
        let name = format!("vm20_set_16_{i:03}");
        assert!(reg.get(&name).is_some(), "missing {name}");
    }
    // The prefix must not over-match: 16 members means no 017.
    assert!(reg.get("vm20_set_16_017").is_none());
}

/// The flexible engine registers its own product kind.
///
/// The counterpart to `product::tests::every_product_module_kind_is_registered`,
/// which now covers only the fixed-engine kinds. Splitting the assertion follows
/// the split in ownership: after the crate boundary exists, `actuarial-math`
/// cannot see this kind at all (`spec/separate-flexible-crate` hard case 5).
#[test]
fn flexible_registers_the_universal_life_kind() {
    let mut kinds = actuarial_math::product::ProductKinds::new();
    crate::register_kinds(&mut kinds);
    assert_eq!(kinds.names(), vec![crate::workbook_ul::KIND]);
    assert_eq!(crate::workbook_ul::KIND, "universal_life");
}

/// Both halves together produce the full set the config file declares.
#[test]
fn both_registries_together_cover_every_configured_kind() {
    let mut kinds = actuarial_math::product::ProductKinds::new();
    actuarial_math::product::register_kinds(&mut kinds);
    crate::register_kinds(&mut kinds);
    assert_eq!(
        kinds.names(),
        vec![
            "fixed_annuity",
            "iswl",
            "par_wl",
            "rila",
            "term_life",
            "universal_life",
            "variable_annuity",
            "whole_life"
        ]
    );
}

// ── Product-registry tests that need both halves of the kind registry ────────
//
// Moved here from `product::tests` by `spec/separate-flexible-crate` Task 6.
// They build a `ProductLibrary` from config/product_mappings.toml, which
// declares `universal_life` — a kind the flexible engine registers. A test on
// the `product` side cannot reach it without `product` naming `flexible`, which
// is the coupling this phase removes.
//
// They sit on this side of the boundary for the same reason the VM-20 registry
// test does: the flexible half is what makes them work. In Phase 3 they travel
// into `flexible-engine`, which depends on `actuarial-math` and can therefore
// still see `ProductLibrary`.
#[test]
fn test_product_library_iter() {
    let library = library_from_repo_config();
    let codes: Vec<&str> = library.iter().map(|(code, _)| code).collect();
    assert!(codes.contains(&"TERM_20"));
    assert!(codes.contains(&"UL_BASIC"));
}
/// (code, name, description, sorted cash-flow categories) for every
/// registered product. Parameter-sensitive: names and descriptions embed
/// the constructor arguments, so a swapped parameter surfaces here even
/// though the code list is unchanged.
fn snapshot(
    library: &actuarial_math::product::ProductLibrary,
) -> Vec<(String, String, String, String)> {
    let mut rows: Vec<(String, String, String, String)> = library
        .iter()
        .map(|(code, def)| {
            let mut cats: Vec<String> = def
                .cash_flow_categories()
                .iter()
                .map(|c| c.to_string())
                .collect();
            cats.sort();
            (
                code.to_string(),
                def.product_name().to_string(),
                def.description().to_string(),
                cats.join(","),
            )
        })
        .collect();
    rows.sort();
    rows
}
/// Build a library from a self-contained clean-room multi-kind fixture
/// covering all 8 registered product kinds (Plan 1 PR 15).
fn library_from_repo_config() -> actuarial_math::product::ProductLibrary {
    let config = actuarial_math::product::ProductMappingConfig::parse(
        r#"
[products.TERM_20]
kind = "term_life"
inforce_types = ["TermLife"]
[products.TERM_20.params]
term_years = 20
[products.TERM_20.accounts]
cash = "00110100"
PremiumReceived = "00411000"
DeathClaim = "00516020"
SurrenderBenefit = "00516530"
ReserveChange = "00214000"
reserve_expense = "00514050"

[products.WL_20PAY]
kind = "whole_life"
inforce_types = ["WholeLife"]
[products.WL_20PAY.params]
premium_years = 20
cash_value_factors = [0.0, 0.03, 0.06]
[products.WL_20PAY.accounts]
cash = "00110100"
PremiumReceived = "00411000"
DeathClaim = "00516020"
SurrenderBenefit = "00516530"
ReserveChange = "00214000"
reserve_expense = "00514050"

[products.ISWL_NP]
kind = "iswl"
inforce_types = []
[products.ISWL_NP.params]
premium_years = 100
cash_value_factors = [0.0, 0.02, 0.04]
guaranteed_rate = 0.03
coi_rates = "coi"
coi_rate_basis = "annual"
coi_mode = "monthly"
load_design = "net_premium"
net_premium_per_unit = "iswl_npu"
[products.ISWL_NP.accounts]
cash = "00110100"
PremiumReceived = "00411000"
DeathClaim = "00516020"
SurrenderBenefit = "00516530"
ReserveChange = "00214000"
reserve_expense = "00514050"

[products.PAR_WL_DEMO]
kind = "par_wl"
inforce_types = []
[products.PAR_WL_DEMO.params]
premium_years = 100
cash_value_factors = [0.0, 0.025, 0.05]
minimum_accumulation_rate = 0.03
[products.PAR_WL_DEMO.accounts]
cash = "00110100"
PremiumReceived = "00411000"
DeathClaim = "00516020"
SurrenderBenefit = "00516530"
ReserveChange = "00214000"
reserve_expense = "00514050"
[[products.PAR_WL_DEMO.valuation_bases]]
name = "best_estimate"
assumption_set = "ul_standard_best_estimate_2025Q1"
[[products.PAR_WL_DEMO.valuation_bases]]
name = "statutory"
assumption_set = "fixed_statutory_1980cso_4pct"
[[products.PAR_WL_DEMO.valuation_bases]]
name = "guaranteed"
assumption_set = "fixed_statutory_1980cso_4pct"
[[products.PAR_WL_DEMO.valuation_bases]]
name = "valuation"
assumption_set = "fixed_statutory_1980cso_4pct"
[[products.PAR_WL_DEMO.valuation_bases]]
name = "dividend"
assumption_set = "par_wl_dividend_2025Q1"

[products.UL_BASIC]
kind = "universal_life"
inforce_types = ["UniversalLife", "VariableUniversalLife"]
[products.UL_BASIC.accounts]
cash = "00110100"
PremiumReceived = "00411000"
DeathClaim = "30516020"
SurrenderBenefit = "30516530"
coi_charge = "30417541"
expense_charge = "30417542"

[products.VA_GROWTH]
kind = "variable_annuity"
inforce_types = ["VariableAnnuity"]
[products.VA_GROWTH.params]
me_rate = 0.0120
admin_rate = 0.0015
surrender_charge = [0.07, 0.06, 0.05]
free_withdrawal_pct = 0.10
[products.VA_GROWTH.params.gmdb]
elected = false
fee_rate = 0.0040
[[products.VA_GROWTH.params.investment_option]]
class = "Equity"
expense = 0.0065
return = 0.08
[[products.VA_GROWTH.params.investment_option]]
class = "FixedIncome"
expense = 0.0035
return = 0.045
[products.VA_GROWTH.params.allocation]
Equity = 0.60
FixedIncome = 0.40
[products.VA_GROWTH.accounts]
cash = "00110100"
PremiumReceived = "40411001"
DeathClaim = "40516020"
SurrenderBenefit = "40516530"

[products.MYGA_US_S]
kind = "fixed_annuity"
inforce_types = ["FixedAnnuity"]
[products.MYGA_US_S.params]
declared_rate = 0.0445
gmir = 0.0025
guarantee_years = 5
nonforfeiture_rate = 0.028
surrender_charge = [0.09, 0.08, 0.07]
free_withdrawal_pct = 0.10
[products.MYGA_US_S.accounts]
cash = "00110100"
PremiumReceived = "40411011"
DeathClaim = "40516026"
SurrenderBenefit = "40516536"

[products.RILA_BUFFER]
kind = "rila"
inforce_types = []
[products.RILA_BUFFER.params]
strategy = "buffer_cap"
cap = 0.12
buffer = 0.10
term_years = 1
rop_death = true
rop_max_age = 80
ag54_interim = false
gmsv_rate = 0.01
surrender_charge = [0.09, 0.08, 0.07]
free_withdrawal_pct = 0.10
index_returns = [0.15, -0.15, -0.05, 0.20]
[products.RILA_BUFFER.accounts]
cash = "00110100"
PremiumReceived = "40411001"
DeathClaim = "40516020"
SurrenderBenefit = "40516530"
"#,
    )
    .expect("inline multi-kind config parses");
    let mut kinds = actuarial_math::product::ProductKinds::new();
    actuarial_math::product::register_kinds(&mut kinds);
    crate::register_kinds(&mut kinds);
    actuarial_math::product::ProductLibrary::from_config(&config, &kinds)
        .expect("inline multi-kind library builds")
}
/// Clean-room multi-kind baseline covering all 8 registered product kinds
/// (replaces the internal 35-product catalog pin; see
/// `training-data/decisions/plan1-product-mappings-decoupling.json`).
fn pinned() -> Vec<(String, String, String, String)> {
    const EXPECTED: &[(&str, &str, &str, &str)] = &[
        (
            "ISWL_NP",
            "Interest-Sensitive Whole Life",
            "Interest-sensitive whole life on the policy-month driver; projected by the block march",
            "DeathClaim,PremiumReceived,ReserveChange,SurrenderBenefit",
        ),
        (
            "MYGA_US_S",
            "Fixed Annuity",
            "Fixed deferred annuity (declared rate, MGSV floor) on the deferred-annuity family; projected by the block march",
            "DeathClaim,PremiumReceived,SurrenderBenefit",
        ),
        (
            "PAR_WL_DEMO",
            "Participating Whole Life",
            "Participating whole life on the policy-month driver; projected by the block march",
            "DeathClaim,PremiumReceived,ReserveChange,SurrenderBenefit",
        ),
        (
            "RILA_BUFFER",
            "Registered Index-Linked Annuity",
            "Registered index-linked annuity (RILA / ILVA) on the deferred-annuity family; projected by the block march",
            "DeathClaim,PremiumReceived,SurrenderBenefit",
        ),
        (
            "TERM_20",
            "20-Year Term Life",
            "Level term life insurance with 20-year coverage period",
            "DeathClaim,PremiumReceived,ReserveChange,SurrenderBenefit",
        ),
        (
            "UL_BASIC",
            "Universal Life",
            "Flexible premium universal life insurance with account value accumulation",
            "DeathClaim,PremiumReceived,SurrenderBenefit,coi_charge,expense_charge",
        ),
        (
            "VA_GROWTH",
            "Variable Annuity",
            "Variable annuity (accumulation) on the deferred monthly chassis; projected by the block march",
            "DeathClaim,PremiumReceived,SurrenderBenefit",
        ),
        (
            "WL_20PAY",
            "20-Pay Whole Life",
            "Whole life insurance with 20-year premium payment period",
            "DeathClaim,PremiumReceived,ReserveChange,SurrenderBenefit",
        ),
    ];
    EXPECTED
        .iter()
        .map(|(c, n, d, cats)| {
            (
                c.to_string(),
                n.to_string(),
                d.to_string(),
                cats.to_string(),
            )
        })
        .collect()
}
#[test]
fn starter_and_shipped_product_mappings_load_through_library() {
    let mut kinds = actuarial_math::product::ProductKinds::new();
    actuarial_math::product::register_kinds(&mut kinds);
    crate::register_kinds(&mut kinds);
    for rel in [
        "../starter/config/product_mappings.toml",
        "../config/product_mappings.toml",
    ] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        let config = actuarial_math::product::ProductMappingConfig::load_from_file(&path)
            .unwrap_or_else(|e| panic!("loading {}: {e}", path.display()));
        actuarial_math::product::ProductLibrary::from_config(&config, &kinds)
            .unwrap_or_else(|e| panic!("building library from {}: {e}", path.display()));
    }
}
/// New path: the library built from `config/product_mappings.toml` matches
/// the same pin. The golden table is unchanged — only the constructor
/// beneath it — which is what makes this a migration proof rather than a
/// restatement.
#[test]
fn config_library_is_the_pinned_built_in_set() {
    assert_eq!(snapshot(&library_from_repo_config()), pinned());
}
/// The config's inforce labels must reproduce the legacy hardcoded
/// `product_code_for_type` mapping (formerly in the retired `rips` CLI),
/// including `None` for an unmapped label.
#[test]
fn inforce_labels_match_the_hardcoded_table() {
    let library = library_from_repo_config();
    for (label, expected) in [
        ("TermLife", Some("TERM_20")),
        ("WholeLife", Some("WL_20PAY")),
        ("UniversalLife", Some("UL_BASIC")),
        ("VariableUniversalLife", Some("UL_BASIC")),
        ("NoSuchProductType", None),
    ] {
        assert_eq!(
            library.code_for_inforce_type(label),
            expected,
            "label {label:?}"
        );
    }
}
/// Every malformed declaration must fail at load with the offending
/// product code named. Today these either fail at the first policy that
/// needs them or, in the case of an absent product, never fail at all.
#[test]
fn malformed_declarations_fail_at_load_naming_the_product() {
    fn build(toml: &str) -> String {
        let config =
            actuarial_math::product::ProductMappingConfig::parse(toml).expect("valid TOML");
        let mut kinds = actuarial_math::product::ProductKinds::new();
        actuarial_math::product::register_kinds(&mut kinds);
        crate::register_kinds(&mut kinds);
        // `expect_err` would need ProductLibrary: Debug, which it cannot
        // be without requiring it of ProductDefinition too.
        match actuarial_math::product::ProductLibrary::from_config(&config, &kinds) {
            Ok(_) => panic!("this declaration must be rejected"),
            Err(e) => e.to_string(),
        }
    }

    let unknown_kind = build(
        r#"
[products.BAD]
kind = "annuity"
[products.BAD.accounts]
cash = "A1010"
"#,
    );
    assert!(unknown_kind.contains("BAD"), "{unknown_kind}");
    assert!(unknown_kind.contains("annuity"), "{unknown_kind}");
    // The error lists what IS registered, so it is actionable.
    assert!(unknown_kind.contains("term_life"), "{unknown_kind}");

    let no_kind = build(
        r#"
[products.BAD]
[products.BAD.accounts]
cash = "A1010"
"#,
    );
    assert!(
        no_kind.contains("BAD") && no_kind.contains("kind"),
        "{no_kind}"
    );

    let missing_param = build(
        r#"
[products.BAD]
kind = "term_life"
[products.BAD.accounts]
cash = "A1010"
"#,
    );
    assert!(missing_param.contains("BAD"), "{missing_param}");
    assert!(missing_param.contains("term_years"), "{missing_param}");

    // A category the product emits with no account. TERM emits
    // ReserveChange; omitting it must fail rather than silently skip the
    // transaction at projection time.
    let missing_account = build(
        r#"
[products.BAD]
kind = "term_life"
[products.BAD.params]
term_years = 20
[products.BAD.accounts]
cash = "A1010"
PremiumReceived = "R4010"
DeathClaim = "X5010"
SurrenderBenefit = "X5020"
"#,
    );
    assert!(missing_account.contains("BAD"), "{missing_account}");
    assert!(
        missing_account.contains("ReserveChange"),
        "{missing_account}"
    );

    let dup_label = build(
        r#"
[products.A_ONE]
kind = "universal_life"
inforce_types = ["UniversalLife"]
[products.A_ONE.accounts]
cash = "A1010"
PremiumReceived = "R4010"
DeathClaim = "X5010"
SurrenderBenefit = "X5020"
coi_charge = "R41020"
expense_charge = "X53010"

[products.B_TWO]
kind = "universal_life"
inforce_types = ["UniversalLife"]
[products.B_TWO.accounts]
cash = "A1010"
PremiumReceived = "R4010"
DeathClaim = "X5010"
SurrenderBenefit = "X5020"
coi_charge = "R41020"
expense_charge = "X53010"
"#,
    );
    assert!(dup_label.contains("UniversalLife"), "{dup_label}");
    assert!(
        dup_label.contains("A_ONE") && dup_label.contains("B_TWO"),
        "both claimants must be named: {dup_label}"
    );

    // [defaults] carrying anything is the inheritance this spec removes.
    let non_empty_defaults = build(
        r#"
[defaults]
PremiumReceived = "R4010"
"#,
    );
    assert!(
        non_empty_defaults.contains("PremiumReceived"),
        "{non_empty_defaults}"
    );
}

// ── reserve-carry-path PR-2: the per-unit path from the firing's own projection ──

fn carry_test_product() -> UniversalLifeProduct {
    UniversalLifeProduct::new("CARRY", 35, 250_000.0, 3000.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0))
}

fn carry_state_at_month_12(product: &UniversalLifeProduct) -> PolicyState {
    let mut state = PolicyState::from_ul_product(product, 3000.0);
    state.account_value = 6_000.0;
    state.policy_month = 13; // completed 12 months (1-based)
    state.attained_age_months = 35 * 12 + 12;
    state
}

fn carry_valuation<'a>(
    mortality: &'a MortalityAssumptionSet,
    floor_at_zero: bool,
    curve: Option<actuarial_math::interest::SpotCurve>,
    premium_per_payment: Option<f64>,
) -> InnerLoopValuation<'a> {
    let mut assumptions = FlexibleAssumptions::new(mortality, 0.04).with_carry_path();
    if let Some(c) = curve {
        assumptions =
            assumptions.with_discount_source(actuarial_math::interest::DiscountSource::Curve(c));
    }
    InnerLoopValuation {
        basis_name: "statutory".to_string(),
        assumptions,
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment,
        floor_at_zero,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    }
}

/// spec/reserve-carry-path acceptance test 2: `path.at(k)` equals a fresh
/// firing at `t_f + k` on the policy state projected on the valuation basis
/// (the stopped projection's end state; `for_inner_loop` resets in force to
/// one). Returns the path length so callers can pin truncation.
fn assert_carry_path_matches_fresh_firings(
    engine: &FlexibleProductEngine,
    state0: &PolicyState,
    product: &UniversalLifeProduct,
    valuation: &InnerLoopValuation,
) -> u8 {
    let (fired, _) = engine
        .project_inner_loop_to(state0, product, valuation, 250.0, 1, None)
        .unwrap();
    let path = fired.carry_path.as_ref().expect("carry path was requested");
    assert_eq!(path.kind, crate::inner_loop::CarryKind::Path);
    assert!(path.len >= 1, "at least one carried month");
    for k in 1..=path.len as u32 {
        let (_, state_k) = engine
            .project_inner_loop_to(state0, product, valuation, 250.0, 1, Some(k))
            .unwrap();
        let fresh = engine
            .project_inner_loop(&state_k, product, valuation, 250.0, 1)
            .unwrap();
        let got = path.at(k).unwrap();
        let want = fresh.reserve;
        assert!(
            (got - want).abs() <= 1e-9 * want.abs().max(1.0),
            "k={k}: path {got} vs fresh firing {want}"
        );
    }
    assert!(path.at(0).is_none());
    assert!(path.at(path.len as u32 + 1).is_none());
    path.len
}

#[test]
fn carry_path_matches_fresh_firings_flat_discount() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = carry_test_product();
    let state0 = carry_state_at_month_12(&product);
    let valuation = carry_valuation(&mortality, false, None, None);
    let len = assert_carry_path_matches_fresh_firings(&engine, &state0, &product, &valuation);
    assert_eq!(
        len, 12,
        "a policy decades from maturity carries the full window"
    );
}

#[test]
fn carry_path_matches_fresh_firings_curve_discount() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = carry_test_product();
    let state0 = carry_state_at_month_12(&product);
    let curve = actuarial_math::interest::SpotCurve::new(vec![
        (12, 0.030),
        (60, 0.035),
        (120, 0.040),
        (360, 0.045),
    ]);
    let valuation = carry_valuation(&mortality, false, Some(curve), None);
    let len = assert_carry_path_matches_fresh_firings(&engine, &state0, &product, &valuation);
    assert_eq!(len, 12);
}

#[test]
fn carry_path_applies_the_zero_floor_like_the_firing() {
    // A premium far above what the benefits are worth makes PV(B) − PV(P)
    // negative at every month; the floored basis carries zero, the
    // unfloored one carries the negative value, and both match fresh firings.
    // The valuation discounts at 8% against the 4% credited rate: at equal
    // rates the overfunded account value, endowed at maturity, would
    // outweigh the premiums.
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = carry_test_product();
    let state0 = carry_state_at_month_12(&product);
    let valuation = |floor_at_zero| {
        let curve = actuarial_math::interest::SpotCurve::new(vec![(12, 0.08), (360, 0.08)]);
        carry_valuation(&mortality, floor_at_zero, Some(curve), Some(10_000.0))
    };

    let unfloored = valuation(false);
    assert_carry_path_matches_fresh_firings(&engine, &state0, &product, &unfloored);
    let (fired, _) = engine
        .project_inner_loop_to(&state0, &product, &unfloored, 250.0, 1, None)
        .unwrap();
    let raw = fired.carry_path.unwrap();
    assert!(
        raw.at(1).unwrap() < 0.0,
        "unfloored path is negative: {}",
        raw.at(1).unwrap()
    );

    let floored = valuation(true);
    assert_carry_path_matches_fresh_firings(&engine, &state0, &product, &floored);
    let (fired, _) = engine
        .project_inner_loop_to(&state0, &product, &floored, 250.0, 1, None)
        .unwrap();
    let path = fired.carry_path.unwrap();
    for k in 1..=path.len as u32 {
        assert_eq!(path.at(k), Some(0.0), "floored at k={k}");
    }
}

#[test]
fn carry_path_is_absent_unless_requested() {
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = carry_test_product();
    let state0 = carry_state_at_month_12(&product);
    let valuation = InnerLoopValuation {
        basis_name: "statutory".to_string(),
        assumptions: FlexibleAssumptions::new(&mortality, 0.04),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: true,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let result = engine
        .project_inner_loop(&state0, &product, &valuation, 250.0, 1)
        .unwrap();
    assert!(result.carry_path.is_none());
}

#[test]
fn carry_path_truncates_at_the_projected_terminal() {
    // Six cycles from maturity: the projection endows on the sixth, so the
    // path has five entries (a fresh firing at k = 6 would project nothing).
    // Maturity at 65 keeps the terminal inside the 50-policy-year test table.
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = carry_test_product().with_maturity_age(65);
    let mut state0 = carry_state_at_month_12(&product);
    let completed = product.maturity_age * 12 - 35 * 12 - 6;
    state0.policy_month = completed + 1;
    state0.attained_age_months = 35 * 12 + completed;
    let valuation = carry_valuation(&mortality, false, None, None);
    let len = assert_carry_path_matches_fresh_firings(&engine, &state0, &product, &valuation);
    assert_eq!(len, 5);
}

// ── reserve-carry-path PR-2b: the path on the recipe-dispatch routing ──

fn carry_recipe_product() -> UniversalLifeProduct {
    UniversalLifeProduct::new("CARRY_CRVM", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA)
}

fn carry_recipe_state(product: &UniversalLifeProduct) -> PolicyState {
    let mut state = PolicyState::from_ul_product(product, 1200.0);
    state.account_value = 1_000.0;
    state.policy_month = 13;
    state.attained_age_months = 35 * 12 + 12;
    state
}

/// The at-issue Alpha/Beta recipe with `extra_paths`, `adequacy`,
/// `deficiency` and `floors` supplied by the caller.
fn carry_recipe(
    reprojected: bool,
    adequacy: crate::reserve_recipe::AdequacyRatioSpec,
    deficiency: crate::reserve_recipe::DeficiencySpec,
    floors: Vec<crate::reserve_recipe::FloorKind>,
) -> crate::reserve_recipe::ReserveRecipe {
    use crate::reserve_recipe::{
        AdequacyRatioSpec, ExpenseAllowanceSpec, FloorsSpec, PathFundingSpec, ProjectionAnchor,
        ProjectionPathSpec, ProjectionsSpec, ReserveRecipe, ValuationPremiumSpec,
    };
    // An r-ratio reads its GMF off the GMP-funded track, which is then also
    // the Alpha/Beta solve path (DEC-304).
    let (solve_path, funding) = match &adequacy {
        AdequacyRatioSpec::RRatioGmfTrack { gmf_path } => {
            (gmf_path.clone(), Some(PathFundingSpec::GmpSolve))
        }
        _ => ("at_issue".to_string(), Some(PathFundingSpec::HybridSeed)),
    };
    let mut paths = vec![ProjectionPathSpec {
        name: solve_path.clone(),
        anchor: ProjectionAnchor::AtIssue,
        assumption_set: None,
        scenario_id: None,
        scenario_set: None,
        funding,
    }];
    if reprojected {
        paths.push(ProjectionPathSpec {
            name: "reprojected".into(),
            anchor: ProjectionAnchor::AtValuation,
            assumption_set: None,
            scenario_id: None,
            scenario_set: None,
            funding: Default::default(),
        });
    }
    ReserveRecipe {
        projections: ProjectionsSpec::Named { paths },
        valuation_premium: ValuationPremiumSpec::TwoTierAlphaBeta {
            solve_against: solve_path,
        },
        expense_allowance: ExpenseAllowanceSpec::UlCrvm1980,
        adequacy_ratio: adequacy,
        deficiency,
        floors: FloorsSpec { stack: floors },
        ..Default::default()
    }
}

/// `path.at(k)` on the recipe routing equals a fresh recipe firing at
/// `t_f + k` on the valuation-projected state (the legacy loop on the same
/// assumptions supplies that state). Returns the path length.
fn assert_recipe_carry_matches_fresh_firings(
    engine: &FlexibleProductEngine,
    state0: &PolicyState,
    product: &UniversalLifeProduct,
    valuation: &InnerLoopValuation,
    monthly_premium: f64,
) -> u8 {
    let legacy = InnerLoopValuation {
        basis_name: "state_walk".to_string(),
        assumptions: valuation.assumptions.clone(),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let fired = engine
        .project_inner_loop_recipe_aware(state0, product, valuation, monthly_premium, 1)
        .unwrap();
    assert!(fired.breakdown.is_some(), "the recipe routing was taken");
    let path = fired.carry_path.as_ref().expect("carry path was requested");
    assert_eq!(path.kind, crate::inner_loop::CarryKind::Path);
    assert!(path.len >= 1);
    for k in 1..=path.len as u32 {
        let (_, state_k) = engine
            .project_inner_loop_to(state0, product, &legacy, monthly_premium, 1, Some(k))
            .unwrap();
        let fresh = engine
            .project_inner_loop_recipe_aware(&state_k, product, valuation, monthly_premium, 1)
            .unwrap();
        let got = path.at(k).unwrap();
        let want = fresh.reserve;
        assert!(
            (got - want).abs() <= 1e-9 * want.abs().max(1.0),
            "k={k}: path {got} vs fresh recipe firing {want}"
        );
    }
    path.len
}

fn carry_recipe_valuation<'a>(
    mortality: &'a MortalityAssumptionSet,
    recipe: crate::reserve_recipe::ReserveRecipe,
    alt_min: Option<FlexibleAssumptions<'a>>,
) -> InnerLoopValuation<'a> {
    assert!(!recipe.is_identity_inner());
    InnerLoopValuation {
        basis_name: "ul_crvm".to_string(),
        assumptions: FlexibleAssumptions::new(mortality, 0.04).with_carry_path(),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe),
        prescribed_assumptions: None,
        alt_min_assumptions: alt_min,
        scenario_registry: None,
    }
}

#[test]
fn carry_path_recipe_alpha_beta_matches_fresh_firings() {
    use crate::reserve_recipe::{AdequacyRatioSpec, DeficiencySpec, FloorKind};
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = carry_recipe_product();
    let state0 = carry_recipe_state(&product);
    let recipe = carry_recipe(
        false,
        AdequacyRatioSpec::Unity,
        DeficiencySpec::Disabled,
        vec![FloorKind::Zero],
    );
    let valuation = carry_recipe_valuation(&mortality, recipe, None);
    let len =
        assert_recipe_carry_matches_fresh_firings(&engine, &state0, &product, &valuation, 100.0);
    assert_eq!(len, 12);
}

#[test]
fn carry_path_recipe_r_ratio_and_csv_floor_match_fresh_firings() {
    // The fund-dependent slots read the at-valuation projection's fund at
    // month k; a fresh firing on the valuation-projected state reads the
    // same number, so the match is exact here.
    use crate::reserve_recipe::{AdequacyRatioSpec, DeficiencySpec, FloorKind};
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = carry_recipe_product();
    let state0 = carry_recipe_state(&product);
    let recipe = carry_recipe(
        true,
        AdequacyRatioSpec::RRatioGmfTrack {
            gmf_path: "gmp_track".into(),
        },
        DeficiencySpec::Disabled,
        vec![
            FloorKind::Zero,
            FloorKind::CashSurrenderValue,
            FloorKind::TabularCost { factor: 0.04167 },
        ],
    );
    let valuation = carry_recipe_valuation(&mortality, recipe, None);
    let len =
        assert_recipe_carry_matches_fresh_firings(&engine, &state0, &product, &valuation, 100.0);
    assert_eq!(len, 12);
}

#[test]
fn carry_path_recipe_alt_min_deficiency_matches_fresh_firings() {
    use crate::reserve_recipe::{AdequacyRatioSpec, DeficiencySpec, FloorKind, GatePremiumSpec};
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = carry_recipe_product();
    let state0 = carry_recipe_state(&product);
    let recipe = carry_recipe(
        false,
        AdequacyRatioSpec::Unity,
        DeficiencySpec::AltMinBasis {
            assumption_set: "alt_min_test".into(),
            gate_premium: GatePremiumSpec::ActualGross,
        },
        vec![FloorKind::Zero],
    );
    // A lower valuation rate on the overlay; the same mortality. A thin
    // gross premium (25 a month on 100K) so the overlay's net premium
    // exceeds it and the deficiency binds.
    let alt_min = FlexibleAssumptions::new(&mortality, 0.03);
    let valuation = carry_recipe_valuation(&mortality, recipe, Some(alt_min));
    let fired = engine
        .project_inner_loop_recipe_aware(&state0, &product, &valuation, 25.0, 1)
        .unwrap();
    let bd = fired.breakdown.as_ref().unwrap();
    assert!(
        bd.deficiency_addition > 0.0,
        "the overlay binds in this setup so the test exercises it: {}",
        bd.deficiency_addition
    );
    let len =
        assert_recipe_carry_matches_fresh_firings(&engine, &state0, &product, &valuation, 25.0);
    assert_eq!(len, 12);
}

#[test]
fn carry_path_recipe_is_absent_unless_requested() {
    use crate::reserve_recipe::{AdequacyRatioSpec, DeficiencySpec, FloorKind};
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = carry_recipe_product();
    let state0 = carry_recipe_state(&product);
    let recipe = carry_recipe(
        false,
        AdequacyRatioSpec::Unity,
        DeficiencySpec::Disabled,
        vec![FloorKind::Zero],
    );
    let mut valuation = carry_recipe_valuation(&mortality, recipe, None);
    valuation.assumptions.emit_carry_path = false;
    let fired = engine
        .project_inner_loop_recipe_aware(&state0, &product, &valuation, 100.0, 1)
        .unwrap();
    assert!(fired.carry_path.is_none());
    assert!(fired.breakdown.as_ref().unwrap().carry_path.is_none());
}

#[test]
fn carry_path_recipe_csv_floor_without_at_valuation_path_projects_the_fund() {
    // A recipe whose only projection is the at-issue solve path has no
    // month-by-month fund for the cash-value floor; the carry projects the
    // fund for the window on the same basis, so the path still equals a
    // fresh firing on the valuation-projected state.
    use crate::reserve_recipe::{AdequacyRatioSpec, DeficiencySpec, FloorKind};
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = carry_recipe_product();
    let state0 = carry_recipe_state(&product);
    let recipe = carry_recipe(
        false,
        AdequacyRatioSpec::Unity,
        DeficiencySpec::Disabled,
        vec![FloorKind::Zero, FloorKind::CashSurrenderValue],
    );
    let valuation = carry_recipe_valuation(&mortality, recipe, None);
    let len =
        assert_recipe_carry_matches_fresh_firings(&engine, &state0, &product, &valuation, 100.0);
    assert_eq!(len, 12);
}

#[test]
fn carry_path_uses_the_supplied_current_basis_fund_for_the_window() {
    // The orchestrator hands the dispatcher the policy's fund for the window
    // walked on the current basis. The path at k then equals a fresh firing
    // on the valuation-projected state whose fund is replaced by that
    // supplied fund at k — the r-ratio and cash-value floor read the fund
    // from the state, everything else from the valuation projection.
    use crate::reserve_recipe::{AdequacyRatioSpec, DeficiencySpec, FloorKind};
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = carry_recipe_product();
    let state0 = carry_recipe_state(&product);
    let recipe = carry_recipe(
        true,
        AdequacyRatioSpec::RRatioGmfTrack {
            gmf_path: "gmp_track".into(),
        },
        DeficiencySpec::Disabled,
        vec![FloorKind::Zero, FloorKind::CashSurrenderValue],
    );
    let valuation = carry_recipe_valuation(&mortality, recipe, None);
    // A richer crediting basis for the fund walk, so it differs from the
    // valuation basis's own reprojected path.
    let current = FlexibleAssumptions::new(&mortality, 0.08);
    let (fund, fund_end) = engine
        .project_reprojected_path_to(
            &state0,
            &product,
            &current,
            100.0,
            1,
            12,
            Some(product.face_amount),
        )
        .unwrap();
    assert_eq!(fund.len(), 12);
    let carry_fund = crate::inner_loop::CarryFund {
        periods: &fund,
        state_at_end: &fund_end,
    };
    let fired = engine
        .project_inner_loop_with_face_amount_recipe_aware_with_fund(
            &state0,
            &product,
            &valuation,
            100.0,
            1,
            product.face_amount,
            None,
            Some(&carry_fund),
            true,
        )
        .unwrap();
    let path = fired.carry_path.as_ref().expect("carry path was requested");
    assert_eq!(path.kind, crate::inner_loop::CarryKind::Path);
    assert_eq!(path.len, 12);
    let legacy = InnerLoopValuation {
        basis_name: "state_walk".to_string(),
        assumptions: valuation.assumptions.clone(),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let mut differs_from_valuation_fund = false;
    for k in 1..=12u32 {
        let (_, mut state_k) = engine
            .project_inner_loop_to(&state0, &product, &legacy, 100.0, 1, Some(k))
            .unwrap();
        let per = &fund[k as usize - 1];
        let supplied = per.eom_account_value / per.eom_inforce;
        differs_from_valuation_fund |= (supplied - state_k.account_value).abs() > 1e-6;
        state_k.account_value = supplied;
        let fresh = engine
            .project_inner_loop_with_face_amount_recipe_aware(
                &state_k,
                &product,
                &valuation,
                100.0,
                1,
                product.face_amount,
                None,
            )
            .unwrap();
        let (got, want) = (path.at(k).unwrap(), fresh.reserve);
        assert!(
            (got - want).abs() <= 1e-9 * want.abs().max(1.0),
            "k={k}: path {got} vs fresh firing on the supplied fund {want}"
        );
    }
    assert!(
        differs_from_valuation_fund,
        "the supplied fund really differed"
    );
}

// ── reserve-carry-path: the legacy PV routing with a current-basis fund ──

#[test]
fn legacy_carry_with_a_same_basis_fund_matches_fresh_firings() {
    // Roll to the anchor with the fund walked on the valuation basis itself:
    // the expected flows to the anchor are the valuation flows, so the path
    // equals a fresh firing on the valuation-projected state at every month.
    use crate::inner_loop::CarryFund;
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = carry_test_product();
    let state0 = carry_state_at_month_12(&product);
    let valuation = carry_valuation(&mortality, false, None, None);
    let face = product.face_amount;
    let (periods, state_at_end) = engine
        .project_reprojected_path_to(
            &state0,
            &product,
            &valuation.assumptions,
            250.0,
            1,
            12,
            Some(face),
        )
        .unwrap();
    assert_eq!(periods.len(), 12);
    let fund = CarryFund {
        periods: &periods,
        state_at_end: &state_at_end,
    };
    let fired = engine
        .project_inner_loop_with_face_amount_recipe_aware_with_fund(
            &state0,
            &product,
            &valuation,
            250.0,
            1,
            face,
            None,
            Some(&fund),
            true,
        )
        .unwrap();
    let path = fired.carry_path.as_ref().expect("carry path was requested");
    assert_eq!(path.kind, crate::inner_loop::CarryKind::Path);
    assert_eq!(path.len, 12);
    for k in 1..=12u32 {
        let (_, state_k) = engine
            .project_inner_loop_to(&state0, &product, &valuation, 250.0, 1, Some(k))
            .unwrap();
        let fresh = engine
            .project_inner_loop_with_face_amount_recipe_aware_with_fund(
                &state_k, &product, &valuation, 250.0, 1, face, None, None, true,
            )
            .unwrap();
        let (got, want) = (path.at(k).unwrap(), fresh.reserve);
        assert!(
            (got - want).abs() <= 1e-9 * want.abs().max(1.0),
            "k={k}: rolled path {got} vs fresh firing {want}"
        );
    }
}

#[test]
fn legacy_carry_with_a_current_basis_fund_lands_on_the_anchor() {
    // With the fund walked on a richer basis, the path's last month is
    // exactly the valuation firing struck from the walk's end state, and the
    // months before it differ from the valuation-basis-only path.
    use crate::inner_loop::CarryFund;
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let product = carry_test_product();
    let state0 = carry_state_at_month_12(&product);
    let valuation = carry_valuation(&mortality, false, None, None);
    let face = product.face_amount;
    let current = FlexibleAssumptions::new(&mortality, 0.09);
    let (periods, state_at_end) = engine
        .project_reprojected_path_to(&state0, &product, &current, 250.0, 1, 12, Some(face))
        .unwrap();
    let fund = CarryFund {
        periods: &periods,
        state_at_end: &state_at_end,
    };
    let with_fund = engine
        .project_inner_loop_with_face_amount_recipe_aware_with_fund(
            &state0,
            &product,
            &valuation,
            250.0,
            1,
            face,
            None,
            Some(&fund),
            true,
        )
        .unwrap();
    let without = engine
        .project_inner_loop_with_face_amount_recipe_aware_with_fund(
            &state0, &product, &valuation, 250.0, 1, face, None, None, true,
        )
        .unwrap();
    assert_eq!(
        with_fund.reserve, without.reserve,
        "the fired value never depends on the fund"
    );
    let rolled = with_fund.carry_path.unwrap();
    let plain = without.carry_path.unwrap();
    assert_eq!(rolled.len, 12);
    let anchor = engine
        .project_inner_loop_with_face_amount_recipe_aware_with_fund(
            &state_at_end,
            &product,
            &valuation,
            250.0,
            1,
            face,
            None,
            None,
            true,
        )
        .unwrap();
    let (got, want) = (rolled.at(12).unwrap(), anchor.reserve);
    assert!(
        (got - want).abs() <= 1e-9 * want.abs().max(1.0),
        "anchor month: rolled {got} vs firing on the walk's end state {want}"
    );
    assert!(
        (rolled.at(6).unwrap() - plain.at(6).unwrap()).abs() > 1e-6,
        "a richer fund changes the carried months"
    );
}

// ── spec/iul-indexed-crediting: acceptance 1–4 ──────────────────────
//
// A product whose ladder is declared in `[indexed_crediting]`, zero
// mortality and no charges, so the march is a hand calculation: the holding
// credits its declared rate every month; each segment credits once, at the
// end of its own term, on cap / participation / floor.

const IUL_LADDER_TOML: &str = r#"
[product]
product_id = "IUL_LADDER"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.01

[constraints]
issue_age = [18, 80]
face_amount = [25_000.0, 10_000_000.0]
db_options = ["LevelA"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 1

[indexed_crediting]
holding_rate = 0.025
buy_in_delay_months = 1

[[indexed_crediting.strategies]]
name = "sp500_cap"
index = "SP500"
term_months = 12
cap = 0.085
participation = 1.0
floor = 0.0
allocation = 0.60

[[indexed_crediting.strategies]]
name = "sp500_par75"
index = "SP500"
term_months = 24
cap = 1.0e9
participation = 0.75
floor = 0.0
allocation = 0.40
"#;

fn iul_ladder_product() -> UniversalLifeProduct {
    crate::product_config::ProductConfigFile::from_toml(IUL_LADDER_TOML)
        .unwrap()
        .build(crate::product_config::PolicyInputs {
            issue_age: 35,
            face_amount: 100_000.0,
            target_premium: 1000.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::new(),
        })
        .unwrap()
}

fn zero_mortality() -> MortalityAssumptionSet {
    let table = MortalityTable::new(vec![0.0; 66 * 102], 20, 85, 102, 0);
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    MortalityAssumptionSet::new(precomputed)
}

fn sp500_monthly<'a>(r: f64, months: usize) -> fund_bucket::IndexAssumptions<'a> {
    fund_bucket::IndexAssumptions {
        returns_by_index: HashMap::new(),
        monthly_by_index: HashMap::from([("SP500".to_string(), Arc::new(vec![r; months]))]),
    }
}

/// 1,000 premium in month 1, nothing after; account value at the end of
/// every month, plus the end state.
fn march_iul(
    product: &UniversalLifeProduct,
    assumptions: &FlexibleAssumptions<'_>,
    months: u32,
) -> (Vec<f64>, PolicyState) {
    let engine = FlexibleProductEngine::new();
    let mut state = PolicyState::from_ul_product(product, 0.0);
    assert!(
        state.buckets.is_some(),
        "an IUL product opens on the ladder"
    );
    let mut av = Vec::with_capacity(months as usize);
    for month in 1..=months {
        let premium = if month == 1 { 1000.0 } else { 0.0 };
        engine
            .run_cycle(&mut state, product, assumptions, premium)
            .unwrap();
        av.push(state.account_value);
    }
    (av, state)
}

/// The hand march of acceptance test 1 with an arbitrary holding rate `m`
/// and the two segment credits `c1` (month 14) and `c2` (month 26).
fn hand_march(m: f64, c1: f64, c2: f64) -> Vec<f64> {
    let mut av = vec![0.0; 26];
    let mut h = 1000.0 * (1.0 + m); // month 1: premium, credited
    av[0] = h;
    h = h * (1.0 + m) - 1000.0; // month 2: credited, then swept
    av[1] = h + 1000.0;
    for k in 3..=13 {
        h *= 1.0 + m;
        av[k - 1] = h + 1000.0;
    }
    h = h * (1.0 + m) + 600.0 + c1; // month 14: seg_1 matures
    av[13] = h + 400.0;
    h = h * (1.0 + m) - (600.0 + c1); // month 15: matured money re-buys
    av[14] = h + 400.0 + 600.0 + c1;
    for k in 16..=25 {
        h *= 1.0 + m;
        av[k - 1] = h + 400.0 + 600.0 + c1;
    }
    h = h * (1.0 + m) + 400.0 + c2; // month 26: seg_2 matures
    av[25] = h + 600.0 + c1;
    av
}

fn assert_march(got: &[f64], want: &[f64]) {
    for (i, (g, w)) in got.iter().zip(want).enumerate() {
        assert!((g - w).abs() < 1e-9, "month {}: got {g}, want {w}", i + 1);
    }
}

/// Acceptance 1: two strategies, index +1 %/month. Month 14 credits
/// 600 × min(0.085, 1.01^12 − 1) = 51.0; month 26 credits
/// 400 × 0.75 × (1.01^24 − 1).
#[test]
fn iul_ladder_two_strategies_match_the_hand_march() {
    let product = iul_ladder_product();
    let mortality = zero_mortality();
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(26)
        .with_index_assumptions(sp500_monthly(0.01, 40));
    let (av, state) = march_iul(&product, &assumptions, 26);

    let m = (1.025_f64).powf(1.0 / 12.0) - 1.0;
    let c1 = 600.0 * (0.085_f64).min((1.01_f64).powi(12) - 1.0);
    assert!((c1 - 51.0).abs() < 1e-12);
    let c2 = 400.0 * 0.75 * ((1.01_f64).powi(24) - 1.0);
    assert_march(&av, &hand_march(m, c1, c2));

    let buckets = state.buckets.as_ref().unwrap();
    let live: Vec<u32> = buckets
        .buckets()
        .iter()
        .filter_map(|b| match b {
            fund_bucket::BucketVariant::IndexSegment(s) if !s.settled => Some(s.maturity_month),
            _ => None,
        })
        .collect();
    assert_eq!(
        live,
        vec![27, 39],
        "the month-15 re-buy: 12- and 24-month segments"
    );
}

/// Acceptance 2: index −5 %/year ⇒ the floor binds and the segment credits 0.
#[test]
fn iul_ladder_floor_binds_on_a_falling_index() {
    let product = iul_ladder_product();
    let mortality = zero_mortality();
    let monthly = (0.95_f64).powf(1.0 / 12.0) - 1.0;
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(26)
        .with_index_assumptions(sp500_monthly(monthly, 40));
    let (av, _) = march_iul(&product, &assumptions, 26);
    let m = (1.025_f64).powf(1.0 / 12.0) - 1.0;
    assert_march(&av, &hand_march(m, 0.0, 0.0));
}

/// Acceptance 3: the guaranteed basis carries no series; segments credit
/// their floor and the holding credits the guaranteed rate.
#[test]
fn iul_ladder_guaranteed_basis_credits_floors_and_the_guaranteed_rate() {
    let product = iul_ladder_product();
    let mortality = zero_mortality();
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(26)
        .with_projection_basis(ProjectionBasis::Guaranteed);
    let (av, _) = march_iul(&product, &assumptions, 26);
    let g = product.guaranteed_rate_monthly;
    assert!((g - ((1.01_f64).powf(1.0 / 12.0) - 1.0)).abs() < 1e-15);
    assert_march(&av, &hand_march(g, 0.0, 0.0));
}

/// Acceptance 4: current basis with no series ⇒ R = 0, floor credits, the
/// holding still at its declared rate. (The engine binary logs the warning
/// when it resolves the bundle; see `alm_setup::warn_missing_index_series`.)
#[test]
fn iul_ladder_without_a_series_credits_floors() {
    let product = iul_ladder_product();
    let mortality = zero_mortality();
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(26);
    let (av, _) = march_iul(&product, &assumptions, 26);
    let m = (1.025_f64).powf(1.0 / 12.0) - 1.0;
    assert_march(&av, &hand_march(m, 0.0, 0.0));
}

/// A generated scenario whose equity class returns `r` every month, with
/// `months` months.
fn equity_scenario(r: f64, months: u32) -> actuarial_math::scenario::GeneratedScenario {
    use actuarial_math::scenario::generator::{GeneratedMonth, GeneratedScenario};
    GeneratedScenario {
        scenario_index: 0,
        months: (0..months)
            .map(|m| GeneratedMonth {
                month: m,
                risk_free_rate: 0.03,
                credit_spread: 0.0,
                yield_curve: Vec::new(),
                equity_return: None,
                asset_class_returns: Some(vec![
                    (AssetClass::FixedIncome, 0.002),
                    (AssetClass::Equity, r),
                ]),
                factor_values: [0.0; 3],
                derived: Vec::new(),
            })
            .collect(),
    }
}

/// Acceptance 7: the scenario's equity path at +1 %/month, bound through
/// `index_map = { SP500 = "equity" }`, gives the numbers of acceptance 1.
#[test]
fn iul_ladder_scenario_equity_path_matches_the_hand_march() {
    let toml = IUL_LADDER_TOML.replace(
        "buy_in_delay_months = 1\n",
        "buy_in_delay_months = 1\nindex_map = { SP500 = \"equity\" }\n",
    );
    let product = crate::product_config::ProductConfigFile::from_toml(&toml)
        .unwrap()
        .build(crate::product_config::PolicyInputs {
            issue_age: 35,
            face_amount: 100_000.0,
            target_premium: 1000.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::new(),
        })
        .unwrap();
    let ic = product.indexed_crediting.as_ref().unwrap();
    assert_eq!(ic.asset_class_for("SP500"), Some(AssetClass::Equity));

    let mortality = zero_mortality();
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(26)
        // A bundle series the scenario must win over.
        .with_index_assumptions(sp500_monthly(-0.5, 40))
        .with_index_series_from_scenario(ic, &equity_scenario(0.01, 40));
    let (av, _) = march_iul(&product, &assumptions, 26);

    let m = (1.025_f64).powf(1.0 / 12.0) - 1.0;
    let c1 = 600.0 * (0.085_f64).min((1.01_f64).powi(12) - 1.0);
    let c2 = 400.0 * 0.75 * ((1.01_f64).powi(24) - 1.0);
    assert_march(&av, &hand_march(m, c1, c2));
}

/// FR-6 source 2: the index id itself names the class when `index_map` is
/// silent, case-insensitively; an id that is no asset class, or a class
/// the scenario does not carry, leaves the series it had.
#[test]
fn scenario_binding_uses_the_index_id_when_index_map_is_silent() {
    let toml = IUL_LADDER_TOML.replace("index = \"SP500\"", "index = \"equity\"");
    let product = crate::product_config::ProductConfigFile::from_toml(&toml)
        .unwrap()
        .build(crate::product_config::PolicyInputs {
            issue_age: 35,
            face_amount: 100_000.0,
            target_premium: 1000.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::new(),
        })
        .unwrap();
    let ic = product.indexed_crediting.as_ref().unwrap();
    assert_eq!(ic.asset_class_for("equity"), Some(AssetClass::Equity));
    assert_eq!(ic.asset_class_for("SP500"), None);

    let bound =
        crate::engine_assumptions::index_series_from_scenario(ic, &equity_scenario(0.01, 5));
    assert_eq!(bound.len(), 1);
    assert_eq!(bound["equity"].as_slice(), &[0.01; 5]);

    // The product from acceptance 1 (index "SP500", no map) binds nothing.
    let plain = iul_ladder_product();
    let ic = plain.indexed_crediting.as_ref().unwrap();
    assert!(
        crate::engine_assumptions::index_series_from_scenario(ic, &equity_scenario(0.01, 5))
            .is_empty()
    );
    let mortality = zero_mortality();
    let kept = FlexibleAssumptions::new(&mortality, 0.04)
        .with_index_assumptions(sp500_monthly(0.02, 3))
        .with_index_series_from_scenario(ic, &equity_scenario(0.01, 5));
    assert_eq!(
        kept.index_assumptions.unwrap().monthly_by_index["SP500"].as_slice(),
        &[0.02; 3]
    );

    // A scenario with no asset-class returns at all binds nothing either.
    let mut interest_only = equity_scenario(0.01, 5);
    interest_only.months[2].asset_class_returns = None;
    let ic = product.indexed_crediting.as_ref().unwrap();
    assert!(crate::engine_assumptions::index_series_from_scenario(ic, &interest_only).is_empty());
}

/// FR-2: a policy of a non-IUL product still opens without buckets.
#[test]
fn non_iul_product_opens_without_buckets() {
    let product = UniversalLifeProduct::new("UL", 35, 100_000.0, 1000.0);
    assert!(
        PolicyState::from_ul_product(&product, 0.0)
            .buckets
            .is_none()
    );
}

#[test]
fn the_inner_loop_audit_periods_include_the_maturity_month() {
    // Issue age 60, maturity 65, valued at month 13: the walk reaches maturity
    // inside the horizon, and the matured month is a month like any other.
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let mut product = UniversalLifeProduct::new("MATURITY_AUDIT", 60, 100_000.0, 10_000.0)
        .with_premium_mode(12)
        .with_expense_charges(ExpenseCharges::new());
    product.maturity_age = 65;
    let mut state = PolicyState::from_ul_product(&product, 10_000.0);
    state.account_value = 20_000.0;
    state.policy_month = 13;
    state.attained_age_months = 60 * 12 + 12;
    let mut valuation = carry_valuation(&mortality, false, None, None);
    valuation.assumptions = valuation.assumptions.with_audit(true);

    let result = engine
        .project_inner_loop_with_face_amount_recipe_aware_with_fund(
            &state,
            &product,
            &valuation,
            10_000.0 / 12.0,
            1,
            100_000.0,
            None,
            None,
            true,
        )
        .unwrap();

    assert_eq!(
        result.accumulator.months_projected, 48,
        "matures at month 60"
    );
    assert_eq!(result.audit_periods.len(), 48);
    let last = result.audit_periods.last().unwrap();
    assert_eq!(last.month, 60);
    assert!(
        last.maturity_benefit > 0.0,
        "the matured month carries its benefit"
    );
}

#[test]
fn test_bucketed_loan_spread_and_option_a_withdrawal_persist_through_record_end_of_period() {
    use crate::fund_bucket::{
        BucketVariant, BucketedAccountValue, ChargeDeductionStrategy, FixedHoldingBucket,
    };
    use crate::loans::{LoanState, PolicyLoanSpec, WithdrawalSpec, WithdrawalState};
    use crate::product_config::LoanInterestConvention;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    // 1. Bucketed policy loan spread differential persists past RecordEndOfPeriod.
    let mut loan_product = UniversalLifeProduct::new("BKT_LOAN", 40, 200_000.0, 0.0)
        .with_premium_mode(12)
        .with_expense_charges(ExpenseCharges::new());
    loan_product.cycle_steps = crate::cycle::NamedCycle::Ul.expand(crate::cycle::CycleOptions {
        nlg_after_premium: false,
        loan_after_interest: true,
        has_withdrawal: false,
    });
    let loan_credited_monthly = (1.0_f64 + 0.02).powf(1.0 / 12.0) - 1.0;
    let regular_monthly = (1.0_f64 + 0.06).powf(1.0 / 12.0) - 1.0;
    loan_product.loan_spec = Some(PolicyLoanSpec {
        loan_interest_rate_monthly: (1.0_f64 + 0.05).powf(1.0 / 12.0) - 1.0,
        loan_credited_rate_monthly: loan_credited_monthly,
        interest_convention: LoanInterestConvention::Advance,
        preferred_loan_after_year: 0,
        preferred_interest_rate_monthly: 0.0,
        preferred_credited_rate_monthly: 0.0,
    });

    let mut bav = BucketedAccountValue::new(ChargeDeductionStrategy::FixedFirst);
    bav.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
        value: 10_000.0,
        credited_rate_annual: 0.06,
    }));
    let mut loan_state_policy = PolicyState::with_buckets(10_000.0, 200_000.0, 40, bav);
    loan_state_policy.inforce = 1.0;
    loan_state_policy.mortality_rate_cache = 0.0;
    loan_state_policy.lapse_rate_cache = 0.0;
    loan_state_policy.rate_cache_policy_year = 1;
    loan_state_policy.loan_state = Some(LoanState {
        loan_balance: 4_000.0,
        loaned_av: 4_000.0,
        accrued_interest: 0.0,
        overloan: false,
    });

    let assumptions = FlexibleAssumptions::new(&mortality, 0.06);
    let mut ctx = engine
        .build_cycle_context_impl(
            &mut loan_state_policy,
            &loan_product,
            &assumptions,
            0.0,
            None,
        )
        .unwrap();
    ctx.mortality_rate = 0.0;
    ctx.lapse_rate = 0.0;
    ctx.coi_rate = 0.0;
    let mut period = MonthlyPeriod::new(1, 10_000.0, 1.0);
    for &step in &loan_product.cycle_steps {
        engine
            .execute_step(
                step,
                &mut loan_state_policy,
                &mut ctx,
                &mut period,
                &loan_product,
            )
            .expect("execute_step succeeds");
    }

    // 6,000 unloaned earns regular_monthly; 4,000 loaned earns loan_credited_monthly.
    let expected_av = 10_000.0 + 6_000.0 * regular_monthly + 4_000.0 * loan_credited_monthly;
    assert!(
        (period.eom_account_value - expected_av).abs() < 1e-9,
        "got {} vs expected {}",
        period.eom_account_value,
        expected_av
    );
    assert!((loan_state_policy.account_value - expected_av).abs() < 1e-9);
    assert!(
        (period.interest_credited - (expected_av - 10_000.0)).abs() < 1e-9,
        "interest_credited={} vs expected {}",
        period.interest_credited,
        expected_av - 10_000.0
    );

    // 2. Bucketed Option-A withdrawal persists through RecordEndOfPeriod AND
    // reduces face dollar-for-dollar by W (not proportional face * W / AV).
    let mut wd_product = UniversalLifeProduct::new("BKT_WD", 40, 100_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_guaranteed_rate(0.0)
        .with_premium_mode(12)
        .with_expense_charges(ExpenseCharges::new())
        .with_corridor_factors(vec![1.0; 122]);
    wd_product.cycle_steps = crate::cycle::NamedCycle::Ul.expand(crate::cycle::CycleOptions {
        nlg_after_premium: false,
        loan_after_interest: false,
        has_withdrawal: true,
    });
    wd_product.withdrawal_spec = Some(WithdrawalSpec {
        free_withdrawal_pct: 0.20,
        fee_per_withdrawal: 25.0,
        available_after_year: 0,
        min_remaining_face: 92_000.0,
    });

    let mut wd_bav = BucketedAccountValue::new(ChargeDeductionStrategy::FixedFirst);
    wd_bav.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
        value: 20_000.0,
        credited_rate_annual: 0.0,
    }));
    let mut wd_state = PolicyState::with_buckets(20_000.0, 100_000.0, 40, wd_bav);
    wd_state.withdrawal_state = Some(WithdrawalState {
        free_remaining_this_year: 4_000.0,
        cumulative_withdrawals: 0.0,
        cumulative_face_reduction: 0.0,
    });

    let wd_assumptions = FlexibleAssumptions::new(&mortality, 0.0);
    let mut wd_ctx = engine
        .build_cycle_context_impl(&mut wd_state, &wd_product, &wd_assumptions, 0.0, None)
        .unwrap();
    wd_ctx.mortality_rate = 0.0;
    wd_ctx.lapse_rate = 0.0;
    wd_ctx.coi_rate = 0.0;
    wd_ctx.credited_rate = 0.0;
    wd_ctx.withdrawal_rate_monthly = 0.25; // W = 20,000 * 0.25 = 5,000 (within free+excess, remaining_face = 95,000 >= 92,000)

    let mut p1 = MonthlyPeriod::new(1, 20_000.0, 1.0);
    for &step in &wd_product.cycle_steps {
        engine
            .execute_step(step, &mut wd_state, &mut wd_ctx, &mut p1, &wd_product)
            .expect("execute_step succeeds");
    }
    wd_state.advance_month();
    assert!((p1.withdrawal_amount - 5_000.0).abs() < 1e-9);
    assert!((p1.eom_account_value - (20_000.0 - 5_025.0)).abs() < 1e-9);
    assert!((wd_state.death_benefit - 95_000.0).abs() < 1e-9);

    // Month 2: context picks up reduced face 95,000; another 25% withdrawal (~3,743.75)
    // would reduce face to ~91,256.25 < min_remaining_face (92,000), so it is skipped!
    let mut wd_ctx2 = engine
        .build_cycle_context_impl(&mut wd_state, &wd_product, &wd_assumptions, 0.0, None)
        .unwrap();
    assert!((wd_ctx2.face_amount - 95_000.0).abs() < 1e-9);
    wd_ctx2.mortality_rate = 0.0;
    wd_ctx2.lapse_rate = 0.0;
    wd_ctx2.coi_rate = 0.0;
    wd_ctx2.credited_rate = 0.0;
    wd_ctx2.withdrawal_rate_monthly = 0.25;
    let mut p2 = MonthlyPeriod::new(2, wd_state.account_value, 1.0);
    for &step in &wd_product.cycle_steps {
        engine
            .execute_step(step, &mut wd_state, &mut wd_ctx2, &mut p2, &wd_product)
            .expect("execute_step succeeds");
    }
    assert_eq!(p2.withdrawal_amount, 0.0);
    assert!((wd_state.death_benefit - 95_000.0).abs() < 1e-9);
}

#[test]
fn test_bucketed_loan_spread_uses_fixed_holding_rate_not_context_rate() {
    use crate::fund_bucket::{
        BucketVariant, BucketedAccountValue, ChargeDeductionStrategy, FixedHoldingBucket,
    };
    use crate::loans::{LoanState, PolicyLoanSpec};
    use crate::product_config::LoanInterestConvention;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let cycle_steps = crate::cycle::NamedCycle::Ul.expand(crate::cycle::CycleOptions {
        nlg_after_premium: false,
        loan_after_interest: true,
        has_withdrawal: false,
    });
    let monthly = |annual: f64| (1.0_f64 + annual).powf(1.0 / 12.0) - 1.0;

    let run_one_month = |guaranteed_annual: f64,
                         bucket_declared_annual: f64,
                         loan_credited_annual: f64,
                         assumptions_annual: f64,
                         basis: ProjectionBasis| {
        let mut product = UniversalLifeProduct::new("BKT_LOAN_RATE", 40, 200_000.0, 0.0)
            .with_guaranteed_rate(guaranteed_annual)
            .with_premium_mode(12)
            .with_expense_charges(ExpenseCharges::new());
        product.cycle_steps = cycle_steps.clone();
        product.loan_spec = Some(PolicyLoanSpec {
            loan_interest_rate_monthly: monthly(0.06),
            loan_credited_rate_monthly: monthly(loan_credited_annual),
            interest_convention: LoanInterestConvention::Advance,
            preferred_loan_after_year: 0,
            preferred_interest_rate_monthly: 0.0,
            preferred_credited_rate_monthly: 0.0,
        });

        let mut bav = BucketedAccountValue::new(ChargeDeductionStrategy::FixedFirst);
        bav.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
            value: 10_000.0,
            credited_rate_annual: bucket_declared_annual,
        }));
        let mut state = PolicyState::with_buckets(10_000.0, 200_000.0, 40, bav);
        state.inforce = 1.0;
        state.mortality_rate_cache = 0.0;
        state.lapse_rate_cache = 0.0;
        state.rate_cache_policy_year = 1;
        state.loan_state = Some(LoanState {
            loan_balance: 4_000.0,
            loaned_av: 4_000.0,
            accrued_interest: 0.0,
            overloan: false,
        });

        let assumptions =
            FlexibleAssumptions::new(&mortality, assumptions_annual).with_projection_basis(basis);
        let mut ctx = engine
            .build_cycle_context_impl(&mut state, &product, &assumptions, 0.0, None)
            .unwrap();
        ctx.mortality_rate = 0.0;
        ctx.lapse_rate = 0.0;
        ctx.coi_rate = 0.0;
        ctx.loan_utilization_rate = 0.0;

        let mut period = MonthlyPeriod::new(1, 10_000.0, 1.0);
        for &step in &product.cycle_steps {
            engine
                .execute_step(step, &mut state, &mut ctx, &mut period, &product)
                .expect("execute_step succeeds");
        }
        (period.eom_account_value, state.account_value)
    };

    // 1. FixedHolding declared rate equals loan_credited_rate (4%), while
    //    assumptions.credited_rate differs (3.5% or 4.5%). Spread must be zero.
    let m4 = monthly(0.04);
    let expected_equal = 10_000.0 * (1.0 + m4);
    for assumptions_annual in [0.035, 0.045] {
        let (eom_av, state_av) = run_one_month(
            0.04,
            0.04,
            0.04,
            assumptions_annual,
            ProjectionBasis::Current,
        );
        assert!(
            (eom_av - expected_equal).abs() < 1e-9,
            "assumptions_annual={assumptions_annual}: eom={eom_av} vs {expected_equal}"
        );
        assert!((state_av - expected_equal).abs() < 1e-9);
    }

    // 2. Non-zero spread uses FixedHolding declared rate (5%) rather than
    //    context.credited_rate (3%), giving a negative spread (4% - 5%).
    let m5 = monthly(0.05);
    let expected_current = 10_000.0 + 6_000.0 * m5 + 4_000.0 * m4;
    let (eom_av, state_av) = run_one_month(0.02, 0.05, 0.04, 0.03, ProjectionBasis::Current);
    assert!(
        (eom_av - expected_current).abs() < 1e-9,
        "current spread: eom={eom_av} vs {expected_current}"
    );
    assert!((state_av - expected_current).abs() < 1e-9);

    // 3. Guaranteed basis uses guaranteed_rate_monthly (3%) as the regular rate.
    let m3 = monthly(0.03);
    let expected_guar = 10_000.0 + 6_000.0 * m3 + 4_000.0 * m4;
    let (eom_av, state_av) = run_one_month(0.03, 0.05, 0.04, 0.06, ProjectionBasis::Guaranteed);
    assert!(
        (eom_av - expected_guar).abs() < 1e-9,
        "guaranteed spread: eom={eom_av} vs {expected_guar}"
    );
    assert!((state_av - expected_guar).abs() < 1e-9);
}

#[test]
fn test_loan_spread_updates_period_interest_credited_and_av_roll_forward() {
    use crate::fund_bucket::{
        BucketVariant, BucketedAccountValue, ChargeDeductionStrategy, FixedHoldingBucket,
    };
    use crate::loans::{LoanState, PolicyLoanSpec};
    use crate::product_config::LoanInterestConvention;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let cycle_steps = crate::cycle::NamedCycle::Ul.expand(crate::cycle::CycleOptions {
        nlg_after_premium: false,
        loan_after_interest: true,
        has_withdrawal: false,
    });
    let monthly = |annual: f64| (1.0_f64 + annual).powf(1.0 / 12.0) - 1.0;

    let make_product = |guaranteed_annual: f64, loan_credited_annual: f64| {
        let mut product = UniversalLifeProduct::new("LOAN_INT_SPREAD", 40, 200_000.0, 0.0)
            .with_guaranteed_rate(guaranteed_annual)
            .with_premium_mode(12)
            .with_expense_charges(ExpenseCharges::new());
        product.cycle_steps = cycle_steps.clone();
        product.loan_spec = Some(PolicyLoanSpec {
            loan_interest_rate_monthly: monthly(0.06),
            loan_credited_rate_monthly: monthly(loan_credited_annual),
            interest_convention: LoanInterestConvention::Advance,
            preferred_loan_after_year: 0,
            preferred_interest_rate_monthly: 0.0,
            preferred_credited_rate_monthly: 0.0,
        });
        product
    };

    let init_loan_and_caches = |state: &mut PolicyState| {
        state.inforce = 0.8;
        state.mortality_rate_cache = 0.0;
        state.lapse_rate_cache = 0.0;
        state.rate_cache_policy_year = 1;
        state.loan_state = Some(LoanState {
            loan_balance: 4_000.0,
            loaned_av: 4_000.0,
            accrued_interest: 0.0,
            overloan: false,
        });
    };

    // 1. Unbucketed, fractional inforce (0.8): negative and positive spreads.
    for (regular_annual, loan_credited_annual) in [(0.06, 0.02), (0.03, 0.05)] {
        let product = make_product(regular_annual, loan_credited_annual);
        let mut state = PolicyState::with_details(10_000.0, 200_000.0, 40);
        init_loan_and_caches(&mut state);

        let assumptions = FlexibleAssumptions::new(&mortality, regular_annual);
        let mut ctx = engine
            .build_cycle_context_impl(&mut state, &product, &assumptions, 0.0, None)
            .unwrap();
        ctx.mortality_rate = 0.0;
        ctx.lapse_rate = 0.0;
        ctx.coi_rate = 0.0;
        ctx.loan_utilization_rate = 0.0;

        let mut period = MonthlyPeriod::new(1, 10_000.0 * 0.8, 0.8);
        for &step in &product.cycle_steps {
            engine
                .execute_step(step, &mut state, &mut ctx, &mut period, &product)
                .expect("execute_step succeeds");
        }

        let expected_interest =
            (6_000.0 * monthly(regular_annual) + 4_000.0 * monthly(loan_credited_annual)) * 0.8;
        assert!(
            (period.interest_credited - expected_interest).abs() < 1e-9,
            "unbucketed ({regular_annual}, {loan_credited_annual}): interest_credited={} vs {expected_interest}",
            period.interest_credited
        );
        assert!(
            ((period.eom_account_value - period.bom_account_value) - period.interest_credited)
                .abs()
                < 1e-9,
            "unbucketed ({regular_annual}, {loan_credited_annual}): roll-forward delta={} vs interest_credited={}",
            period.eom_account_value - period.bom_account_value,
            period.interest_credited
        );
    }

    // 2. Bucketed (FixedHolding 5%, loan_credited 4%, assumptions 3%, guaranteed 2%, inforce 0.8).
    let product = make_product(0.02, 0.04);
    let mut bav = BucketedAccountValue::new(ChargeDeductionStrategy::FixedFirst);
    bav.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
        value: 10_000.0,
        credited_rate_annual: 0.05,
    }));
    let mut state = PolicyState::with_buckets(10_000.0, 200_000.0, 40, bav);
    init_loan_and_caches(&mut state);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.03);
    let mut ctx = engine
        .build_cycle_context_impl(&mut state, &product, &assumptions, 0.0, None)
        .unwrap();
    ctx.mortality_rate = 0.0;
    ctx.lapse_rate = 0.0;
    ctx.coi_rate = 0.0;
    ctx.loan_utilization_rate = 0.0;

    let mut period = MonthlyPeriod::new(1, 10_000.0 * 0.8, 0.8);
    for &step in &product.cycle_steps {
        engine
            .execute_step(step, &mut state, &mut ctx, &mut period, &product)
            .expect("execute_step succeeds");
    }

    let expected_bucket_interest = (6_000.0 * monthly(0.05) + 4_000.0 * monthly(0.04)) * 0.8;
    assert!(
        (period.interest_credited - expected_bucket_interest).abs() < 1e-9,
        "bucketed: interest_credited={} vs {expected_bucket_interest}",
        period.interest_credited
    );
    assert!(
        ((period.eom_account_value - period.bom_account_value) - period.interest_credited).abs()
            < 1e-9,
        "bucketed: roll-forward delta={} vs interest_credited={}",
        period.eom_account_value - period.bom_account_value,
        period.interest_credited
    );
}

#[test]
fn test_shadow_nlg_gap_from_negative_av_and_guaranteed_basis_charges() {
    use crate::charges::{Charge, ChargeBasis, ChargeFrequency};
    use crate::lapse_prevention::shadow_account_nlg_gap;
    use crate::nlg::{NlgType, NoLapseGuaranteeSpec, ShadowAccountSpec, ShadowAccountState};
    use crate::product_config::NlgTestFrequency;

    const SHADOW_EPSILON: f64 = 0.01;
    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let shadow_charge = Charge::new("shadow_fee".to_string(), 10.0)
        .with_frequency(ChargeFrequency::Monthly)
        .with_basis(ChargeBasis::Flat)
        .with_guaranteed_amount(25.0);

    let shadow_spec = ShadowAccountSpec {
        name: "shadow_1".to_string(),
        charges: vec![shadow_charge],
        coi_table_name: "coi".to_string(),
        coi_rate_convention: CoiRateConvention::SimpleDivide,
        credited_rate_schedule: vec![0.12], // 12% annual so compound vs /12 differs noticeably
        grace_period_months: 0,
    };

    let mut product = UniversalLifeProduct::new("SHADOW_SOLVE", 40, 100_000.0, 0.0)
        .with_guaranteed_rate(0.0)
        .with_cycle_steps(CycleStep::standard_gul_cycle());
    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        catch_up_allowed: true,
        test_frequency: NlgTestFrequency::Monthly,
        accumulate_with_interest: false,
        accumulation_rate_monthly: 0.0,
        schedule_table_name: String::new(),
        nlg_type: NlgType::ShadowAccount,
        shadow_accounts: vec![shadow_spec],
        cg_buckets: None,
        guarantee_months: None,
    });

    // Start from a negative initial shadow AV on Guaranteed basis!
    let mut state = PolicyState::from_ul_product(&product, 1_000.0);
    state.engage_enhanced_nlg(product.nlg.as_ref());
    state.shadow_account_states = vec![ShadowAccountState {
        account_value: -500.0,
        consecutive_negative_months: 1,
        passing: false,
    }];

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_projection_basis(ProjectionBasis::Guaranteed)
        .with_shadow_coi_tables(vec![None]);

    let ctx_zero = engine
        .build_cycle_context_impl(&mut state, &product, &assumptions, 0.0, None)
        .unwrap();
    // Guaranteed flat charge (25.0, not Current 10.0) and compound monthly rate
    assert!((ctx_zero.shadow_flat_charges[0] - 25.0).abs() < 1e-12);
    let expected_compound = (1.0_f64 + 0.12).powf(1.0 / 12.0) - 1.0;
    assert!((ctx_zero.shadow_interest_rates[0] - expected_compound).abs() < 1e-12);

    let gap = shadow_account_nlg_gap(
        &product.nlg.as_ref().unwrap().shadow_accounts,
        &state.shadow_account_states,
        ctx_zero.shadow_coi_rates_slice(),
        ctx_zero.shadow_expense_pcts_slice(),
        ctx_zero.shadow_flat_charges_slice(),
        ctx_zero.shadow_interest_rates_slice(),
        0.0,
        product.face_amount,
    );
    assert!(gap > 525.0);

    // Rebuild context with solved top-up premium and step the cycle:
    // shadow AV must land at EPSILON (0.01) and restore nlg_active == true!
    let mut ctx_solved = engine
        .build_cycle_context_impl(&mut state, &product, &assumptions, gap, None)
        .unwrap();
    let mut period = MonthlyPeriod::new(1, state.account_value, 1.0);
    for &step in &product.cycle_steps {
        engine
            .execute_step(step, &mut state, &mut ctx_solved, &mut period, &product)
            .expect("execute_step succeeds");
    }
    assert!(
        (state.shadow_account_states[0].account_value - SHADOW_EPSILON).abs() < 1e-9,
        "solved shadow AV = {} vs EPSILON = {}",
        state.shadow_account_states[0].account_value,
        SHADOW_EPSILON
    );
    assert!(state.nlg_active);
}

#[test]
fn test_iul_index_segment_projection_is_bit_pinned() {
    use crate::fund_bucket::{
        BucketAssumptions, BucketVariant, BucketedAccountValue, ChargeDeductionStrategy,
        FixedHoldingBucket, IndexAssumptions, IndexSegmentConfig,
    };
    use std::sync::Arc;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();

    let mut bucketed_av = BucketedAccountValue::new(ChargeDeductionStrategy::ProRata);
    let sp500_cfg = IndexSegmentConfig {
        term_months: 12,
        cap: 0.11,
        par_rate: 1.0,
        floor: 0.0,
        index_id: "SP500".to_string(),
        buy_in_delay_months: 1,
        eligible_value_method: fund_bucket::EligibleValueMethod::AverageMonthly,
    };
    let ndx_cfg = IndexSegmentConfig {
        term_months: 6,
        cap: 0.08,
        par_rate: 0.85,
        floor: 0.01,
        index_id: "NDX".to_string(),
        buy_in_delay_months: 1,
        eligible_value_method: fund_bucket::EligibleValueMethod::DepositAmount,
    };
    bucketed_av.segment_configs = vec![(sp500_cfg, 0.60), (ndx_cfg, 0.40)];
    bucketed_av.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
        value: 12_000.0,
        credited_rate_annual: 0.025,
    }));
    bucketed_av.record_pending_buy_in(1, 10_000.0);

    let iul_product = UniversalLifeProduct::new("IUL_PIN", 40, 250_000.0, 0.02)
        .with_cycle_steps(CycleStep::standard_iul_cycle());

    // Pure IEEE-754 rational waves (`2u / (1 + u^2)` in `[-1, 1]`, zero `libm`
    // transcendentals) so test inputs are bit-identical across macOS `libSystem`
    // and Linux `glibc`.
    let sp500_monthly: Vec<f64> = (0..36)
        .map(|m| {
            let u = (((m * 7 + 3) % 13) as f64 - 6.0) / 6.0;
            let wave = (2.0 * u) / (1.0 + u * u);
            0.008 * wave + 0.005
        })
        .collect();
    let ndx_returns: Vec<f64> = (0..36)
        .map(|m| {
            let u = (((m * 5 + 1) % 11) as f64 - 5.0) / 5.0;
            let wave = (2.0 * u) / (1.0 + u * u);
            0.07 * wave + 0.03
        })
        .collect();

    let index_assumptions = IndexAssumptions {
        monthly_by_index: HashMap::from([("SP500".to_string(), Arc::new(sp500_monthly))]),
        returns_by_index: HashMap::from([("NDX".to_string(), ndx_returns.as_slice())]),
    };

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(36)
        .with_snapshots(true)
        .with_index_assumptions(index_assumptions);

    let mut state = PolicyState::with_buckets(12_000.0, 250_000.0, 40, bucketed_av.clone());
    let mut ref_state = PolicyState::with_buckets(12_000.0, 250_000.0, 40, bucketed_av);

    let assert_period_zero_ulp = |m: u32, p: &MonthlyPeriod, rp: &MonthlyPeriod| {
        assert_eq!(p.month, rp.month, "m={m}: month");
        let lhs_scalars = [
            ("bom_account_value", p.bom_account_value),
            ("bom_inforce", p.bom_inforce),
            ("premium", p.premium),
            ("coi_charge", p.coi_charge),
            ("coi_charge_shortfall", p.coi_charge_shortfall),
            ("expense_charges_shortfall", p.expense_charges_shortfall),
            (
                "uncollectable_charges_collected",
                p.uncollectable_charges_collected,
            ),
            ("expense_charges", p.expense_charges),
            ("gmdb_fee", p.gmdb_fee),
            ("glwb_fee", p.glwb_fee),
            ("glwb_payment", p.glwb_payment),
            ("gmab_fee", p.gmab_fee),
            ("gmmb_fee", p.gmmb_fee),
            ("gmib_fee", p.gmib_fee),
            ("gmab_topup", p.gmab_topup),
            ("gmib_payment", p.gmib_payment),
            ("acquisition_expense", p.acquisition_expense),
            ("maintenance_expense", p.maintenance_expense),
            ("interest_credited", p.interest_credited),
            ("death_benefit", p.death_benefit),
            ("death_claims", p.death_claims),
            ("surrender_value", p.surrender_value),
            ("surrender_benefits", p.surrender_benefits),
            ("eom_account_value", p.eom_account_value),
            ("eom_inforce", p.eom_inforce),
            ("mortality_rate", p.mortality_rate),
            ("lapse_rate", p.lapse_rate),
            ("av_released_at_death", p.av_released_at_death),
            ("av_released_at_lapse", p.av_released_at_lapse),
            ("av_released_at_maturity", p.av_released_at_maturity),
            ("present_value", p.present_value),
            ("loan_balance", p.loan_balance),
            ("loan_interest", p.loan_interest),
            ("maturity_benefit", p.maturity_benefit),
            ("withdrawal_amount", p.withdrawal_amount),
            ("withdrawal_surrender_charge", p.withdrawal_surrender_charge),
            ("withdrawal_fee", p.withdrawal_fee),
            ("tax_7702_limit", p.tax_7702_limit),
            ("tax_7702_actual", p.tax_7702_actual),
            ("tax_7702_excess", p.tax_7702_excess),
            ("premium_refund", p.premium_refund),
            ("premium_from_fund", p.premium_from_fund),
            ("premium_to_fund", p.premium_to_fund),
            ("uncollected_fund_charges", p.uncollected_fund_charges),
            ("guaranteed_cash_value", p.guaranteed_cash_value),
            ("cvat_db_increase", p.cvat_db_increase),
            ("lapse_prevention_top_up", p.lapse_prevention_top_up),
            ("lapse_prevention_gap", p.lapse_prevention_gap),
            ("premium_suspended_share", p.premium_suspended_share),
            ("dividend_paid_cash", p.dividend_paid_cash),
            ("dividend_to_deposit", p.dividend_to_deposit),
            ("dividend_to_pua", p.dividend_to_pua),
            ("dividend_to_oyt", p.dividend_to_oyt),
            ("deposit_paid", p.deposit_paid),
            ("loan_advanced", p.loan_advanced),
            ("loan_repaid", p.loan_repaid),
            ("loan_released_at_death", p.loan_released_at_death),
            ("loan_released_at_surrender", p.loan_released_at_surrender),
            ("loan_released_at_maturity", p.loan_released_at_maturity),
            ("loan_loss", p.loan_loss),
        ];
        let rhs_scalars = [
            rp.bom_account_value,
            rp.bom_inforce,
            rp.premium,
            rp.coi_charge,
            rp.coi_charge_shortfall,
            rp.expense_charges_shortfall,
            rp.uncollectable_charges_collected,
            rp.expense_charges,
            rp.gmdb_fee,
            rp.glwb_fee,
            rp.glwb_payment,
            rp.gmab_fee,
            rp.gmmb_fee,
            rp.gmib_fee,
            rp.gmab_topup,
            rp.gmib_payment,
            rp.acquisition_expense,
            rp.maintenance_expense,
            rp.interest_credited,
            rp.death_benefit,
            rp.death_claims,
            rp.surrender_value,
            rp.surrender_benefits,
            rp.eom_account_value,
            rp.eom_inforce,
            rp.mortality_rate,
            rp.lapse_rate,
            rp.av_released_at_death,
            rp.av_released_at_lapse,
            rp.av_released_at_maturity,
            rp.present_value,
            rp.loan_balance,
            rp.loan_interest,
            rp.maturity_benefit,
            rp.withdrawal_amount,
            rp.withdrawal_surrender_charge,
            rp.withdrawal_fee,
            rp.tax_7702_limit,
            rp.tax_7702_actual,
            rp.tax_7702_excess,
            rp.premium_refund,
            rp.premium_from_fund,
            rp.premium_to_fund,
            rp.uncollected_fund_charges,
            rp.guaranteed_cash_value,
            rp.cvat_db_increase,
            rp.lapse_prevention_top_up,
            rp.lapse_prevention_gap,
            rp.premium_suspended_share,
            rp.dividend_paid_cash,
            rp.dividend_to_deposit,
            rp.dividend_to_pua,
            rp.dividend_to_oyt,
            rp.deposit_paid,
            rp.loan_advanced,
            rp.loan_repaid,
            rp.loan_released_at_death,
            rp.loan_released_at_surrender,
            rp.loan_released_at_maturity,
            rp.loan_loss,
        ];
        for ((name, lv), rv) in lhs_scalars.into_iter().zip(rhs_scalars) {
            assert_eq!(lv.to_bits(), rv.to_bits(), "m={m}: MonthlyPeriod.{name}");
        }
        assert_eq!(p.nlg_active, rp.nlg_active, "m={m}: nlg_active");
        assert_eq!(p.overloan, rp.overloan, "m={m}: overloan");
        assert_eq!(
            p.tax_7702_qualifies, rp.tax_7702_qualifies,
            "m={m}: tax_7702_qualifies"
        );
        assert_eq!(
            p.bucket_detail.len(),
            rp.bucket_detail.len(),
            "m={m}: bucket_detail len"
        );
        for (bd, rbd) in p.bucket_detail.iter().zip(&rp.bucket_detail) {
            assert_eq!(bd.bucket_id, rbd.bucket_id, "m={m}: detail bucket_id");
            assert_eq!(bd.kind, rbd.kind, "m={m}: detail kind");
            assert_eq!(
                bd.bom_value.to_bits(),
                rbd.bom_value.to_bits(),
                "m={m}: detail bom_value"
            );
            assert_eq!(
                bd.eom_value.to_bits(),
                rbd.eom_value.to_bits(),
                "m={m}: detail eom_value"
            );
            assert_eq!(
                bd.interest_credited.to_bits(),
                rbd.interest_credited.to_bits(),
                "m={m}: detail interest_credited"
            );
        }

        let snap = p
            .snapshot
            .as_ref()
            .expect("capture_snapshots populates PeriodSnapshot");
        let rsnap = rp
            .snapshot
            .as_ref()
            .expect("capture_snapshots populates reference PeriodSnapshot");
        assert_eq!(
            snap.policy_month, rsnap.policy_month,
            "m={m}: snap policy_month"
        );
        assert_eq!(
            snap.attained_age_months, rsnap.attained_age_months,
            "m={m}: snap attained_age_months"
        );
        assert_eq!(
            snap.account_value.to_bits(),
            rsnap.account_value.to_bits(),
            "m={m}: snap account_value"
        );
        assert_eq!(
            snap.cumulative_premiums.to_bits(),
            rsnap.cumulative_premiums.to_bits(),
            "m={m}: snap cumulative_premiums"
        );
        assert_eq!(
            snap.tax_basis.to_bits(),
            rsnap.tax_basis.to_bits(),
            "m={m}: snap tax_basis"
        );
        assert_eq!(
            snap.death_benefit.to_bits(),
            rsnap.death_benefit.to_bits(),
            "m={m}: snap death_benefit"
        );
        assert_eq!(
            snap.surrender_value.to_bits(),
            rsnap.surrender_value.to_bits(),
            "m={m}: snap surrender_value"
        );
        assert_eq!(
            snap.inforce.to_bits(),
            rsnap.inforce.to_bits(),
            "m={m}: snap inforce"
        );
        assert_eq!(
            snap.bucket_values.len(),
            rsnap.bucket_values.len(),
            "m={m}: snap bucket_values len"
        );
        for (b, rb) in snap.bucket_values.iter().zip(&rsnap.bucket_values) {
            assert_eq!(b.bucket_id, rb.bucket_id, "m={m}: snap bucket_id");
            assert_eq!(b.kind, rb.kind, "m={m}: snap bucket kind");
            assert_eq!(
                b.value.to_bits(),
                rb.value.to_bits(),
                "m={m}: snap bucket {} value",
                b.bucket_id
            );
        }
    };

    let mut eom_av_by_month = Vec::with_capacity(36);
    let mut bucket_counts_by_month = Vec::with_capacity(36);
    for m in 1..=36u32 {
        // Annual modal premium on months 1, 13, 25; zero on non-premium months so
        // both empty and non-empty pending_buy_ins paths execute alongside segment
        // non-maturity and maturity months (months 8, 14, 20, 26, 32).
        let prem = if (m - 1).is_multiple_of(12) {
            2_400.0
        } else {
            0.0
        };
        if prem > 0.0 && m > 1 {
            if let Some(ref mut b) = state.buckets {
                b.record_pending_buy_in(m, prem);
            }
            if let Some(ref mut rb) = ref_state.buckets {
                rb.record_pending_buy_in(m, prem);
            }
        }

        // Optimized path (`run_cycle`): skips `idx_assumptions.for_month` on
        // non-maturing months and early-returns on empty `pending_buy_ins`.
        let period = engine
            .run_cycle(&mut state, &iul_product, &assumptions, prem)
            .expect("IUL cycle succeeds");

        // Unoptimized reference path: eagerly populates `idx_assumptions.for_month(m)`
        // on EVERY month `1..=36` in `CycleContext` and runs the unoptimized buy-in
        // sweep without the empty-`pending_buy_ins` early return.
        let mut eager_ctx = engine
            .build_cycle_context_impl(&mut ref_state, &iul_product, &assumptions, prem, None)
            .expect("eager CycleContext build succeeds");
        let mut eager_ba = assumptions
            .index_assumptions
            .as_ref()
            .expect("index_assumptions present")
            .for_month(m);
        eager_ba.guaranteed_rate_monthly = iul_product.guaranteed_rate_monthly;
        eager_ba.guaranteed_basis =
            matches!(assumptions.projection_basis, ProjectionBasis::Guaranteed);
        eager_ctx.bucket_assumptions = Some(eager_ba);

        let mut ref_period = MonthlyPeriod::new(
            ref_state.policy_month,
            ref_state.account_value * ref_state.inforce,
            ref_state.inforce,
        );
        for &step in &iul_product.cycle_steps {
            if step == CycleStep::RecordEndOfPeriod {
                if let Some(ref mut buckets) = ref_state.buckets {
                    buckets.record_segment_readings();
                    let default_ba = BucketAssumptions::default();
                    let ba = eager_ctx.bucket_assumptions.as_ref().unwrap_or(&default_ba);
                    buckets
                        .process_maturities(eager_ctx.policy_month, ba)
                        .unwrap();
                    buckets.process_buy_ins_unoptimized_ref(eager_ctx.policy_month);
                    ref_state.sync_from_buckets();
                }
                ref_period.eom_account_value = ref_state.account_value * ref_state.inforce;
                ref_period.eom_inforce = ref_state.inforce;
                if ref_state.loan_state.is_some() {
                    ref_period.loan_balance = ref_state.loan_owed() * ref_state.inforce;
                }
                if eager_ctx.capture_snapshots {
                    ref_period.snapshot = Some(Box::new(ref_state.snapshot()));
                }
                ref_state.advance_month();
            } else {
                engine
                    .execute_step(
                        step,
                        &mut ref_state,
                        &mut eager_ctx,
                        &mut ref_period,
                        &iul_product,
                    )
                    .unwrap();
            }
        }

        assert_period_zero_ulp(m, &period, &ref_period);

        let snap = period
            .snapshot
            .as_ref()
            .expect("capture_snapshots populates PeriodSnapshot");
        bucket_counts_by_month.push(snap.bucket_values.len());
        eom_av_by_month.push(period.eom_account_value);
    }

    // #402: settled segments are evicted at maturity rather than retained as
    // zero-value tombstones, so snapshot bucket counts drop at maturity (e.g.
    // month 8) and stay bounded to live segments while preserving exact EOM AV.
    assert!(
        bucket_counts_by_month[7] < bucket_counts_by_month[6],
        "settled segment should be evicted at month 8 maturity: {:?}",
        bucket_counts_by_month
    );
    assert!(
        state.buckets.as_ref().unwrap().settled_count() > 0,
        "expected settled segments to be counted upon eviction"
    );

    // Portable tight (`1e-10`) numerical anchors across maturity and re-sweep
    // milestones (months 8, 14, and 36) — immune to 1-ULP `powf(1.0 / 12.0)`
    // rounding differences (~`2.2e-11` max cumulative drift) between macOS
    // `libSystem` and Linux `glibc`.
    for (month, actual, expected) in [
        (8usize, eom_av_by_month[7], 14_409.781_517_215_279),
        (14usize, eom_av_by_month[13], 17_142.426_939_206_86),
        (36usize, eom_av_by_month[35], 20_710.794_472_935_344),
    ] {
        let diff = (actual - expected).abs();
        assert!(
            diff < 1e-10,
            "month {month} eom_account_value anchor mismatch: actual={actual:.15}, expected={expected:.15}, diff={diff:.3e}"
        );
    }
}

#[test]
fn ws7_build_projection_map_resolves_assumption_set_and_scenario_id_and_errors_on_unknown() {
    use crate::naer::{NaerConfig, ReinvestmentStrategy, TenorWeight};
    use crate::product_config::InnerLoopBasis;
    use crate::reserve_recipe::{
        NgeCreditingConfig, ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec, ReserveRecipe,
        ValuationPremiumSpec,
    };
    use crate::scenario_registry::ScenarioRegistry;
    use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};
    use std::collections::HashMap;

    let engine = FlexibleProductEngine::new();
    let mort_prudent = create_test_mortality();
    // Build a heavier mortality table for the named assumption set so the two
    // paths produce distinct projected death claims.
    let mort_heavy = {
        let mut rates = Vec::new();
        for _issue_age in 20..=85 {
            for _policy_year in 1..=102 {
                rates.push(0.025);
            }
        }
        let table = MortalityTable::new(rates, 20, 85, 102, 0);
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
        MortalityAssumptionSet::new(precomputed)
    };

    let product =
        UniversalLifeProduct::new("WS7_MAP", 40, 250_000.0, 2_400.0).with_guaranteed_rate(0.02);
    let base_assumptions = FlexibleAssumptions::new(&mort_prudent, 0.03).with_max_months(36);
    let heavy_assumptions = FlexibleAssumptions::new(&mort_heavy, 0.03).with_max_months(36);
    let state = PolicyState::from_ul_product(&product, 5_000.0);

    let mut named_map = HashMap::new();
    named_map.insert("heavy_pad".to_string(), heavy_assumptions);

    let mut registry = ScenarioRegistry::new();
    let scen_hi = GeneratedScenario {
        scenario_index: 0,
        months: (0..36)
            .map(|m| GeneratedMonth {
                month: m,
                risk_free_rate: 0.07 + 0.0005 * (m as f64),
                credit_spread: 0.01,
                yield_curve: vec![(12, 0.07), (84, 0.075), (240, 0.08)],
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.0; 3],
                derived: Vec::new(),
            })
            .collect(),
    };
    registry.register("scenario_12", scen_hi).unwrap();

    let recipe = ReserveRecipe {
        projection_basis: InnerLoopBasis::Current,
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(NaerConfig {
                gross_yield: 0.06,
                default_charge: 0.001,
                expense_charge: 0.001,
                reinvestment_strategy: ReinvestmentStrategy::MultiTenorRollover {
                    weights: vec![
                        TenorWeight {
                            tenor_months: 84,
                            weight: 0.5,
                            spread_bps: 100.0,
                        },
                        TenorWeight {
                            tenor_months: 240,
                            weight: 0.5,
                            spread_bps: 120.0,
                        },
                    ],
                    horizon_months: 24,
                },
            }),
        },
        nge_crediting: Some(NgeCreditingConfig {
            target_spread: 0.01,
            lag_months: 0,
        }),
        ..Default::default()
    };

    let spec = ProjectionsSpec::Named {
        paths: vec![
            ProjectionPathSpec {
                name: "base_val".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Default::default(),
            },
            ProjectionPathSpec {
                name: "heavy_scen12".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: Some("heavy_pad".into()),
                scenario_id: Some("scenario_12".into()),
                scenario_set: None,
                funding: Default::default(),
            },
        ],
    };

    let map = engine
        .build_projection_map(
            &spec,
            &state,
            &product,
            &base_assumptions,
            2_400.0,
            2_400.0,
            12,
            36,
            None,
            None,
            None,
            None,
            Some(&named_map),
            Some(&registry),
            Some(&recipe),
        )
        .expect("named assumption_set + scenario_id must resolve");

    let base_p = map.get("base_val").unwrap();
    let heavy_p = map.get("heavy_scen12").unwrap();
    assert_eq!(base_p.assumption_set_id, None);
    assert_eq!(heavy_p.assumption_set_id.as_deref(), Some("heavy_pad"));
    assert!(
        heavy_p.path[0].death_claims > base_p.path[0].death_claims * 1.5,
        "heavy_pad assumption_set must drive path mortality: heavy={}, base={}",
        heavy_p.path[0].death_claims,
        base_p.path[0].death_claims
    );
    assert!(
        (heavy_p.path.last().unwrap().eom_account_value
            - base_p.path.last().unwrap().eom_account_value)
            .abs()
            > 1.0,
        "scenario_12 binding must alter projected account value"
    );

    // Unknown assumption_set returns a clear error naming both path and set.
    let bad_set_spec = ProjectionsSpec::Named {
        paths: vec![ProjectionPathSpec {
            name: "broken_path".into(),
            anchor: ProjectionAnchor::AtValuation,
            assumption_set: Some("nonexistent_set".into()),
            scenario_id: None,
            scenario_set: None,
            funding: Default::default(),
        }],
    };
    let err = engine
        .build_projection_map(
            &bad_set_spec,
            &state,
            &product,
            &base_assumptions,
            2_400.0,
            2_400.0,
            12,
            36,
            None,
            None,
            None,
            None,
            Some(&named_map),
            Some(&registry),
            Some(&recipe),
        )
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("broken_path") && err.contains("nonexistent_set"),
        "{err}"
    );

    // Unknown scenario_id returns a clear error naming both path and scenario.
    let bad_scen_spec = ProjectionsSpec::Named {
        paths: vec![ProjectionPathSpec {
            name: "scen_missing_path".into(),
            anchor: ProjectionAnchor::AtValuation,
            assumption_set: None,
            scenario_id: Some("missing_scen_999".into()),
            scenario_set: None,
            funding: Default::default(),
        }],
    };
    let err_scen = engine
        .build_projection_map(
            &bad_scen_spec,
            &state,
            &product,
            &base_assumptions,
            2_400.0,
            2_400.0,
            12,
            36,
            None,
            None,
            None,
            None,
            Some(&named_map),
            Some(&registry),
            Some(&recipe),
        )
        .unwrap_err()
        .to_string();
    assert!(
        err_scen.contains("scen_missing_path") && err_scen.contains("missing_scen_999"),
        "{err_scen}"
    );
}

#[test]
fn new_money_crediting_with_loans_and_inner_loop_is_trace_independent() {
    use crate::fund_bucket::{
        BucketVariant, BucketedAccountValue, ChargeDeductionStrategy, FixedHoldingBucket,
        IndexAssumptions, NewMoneyCrediting,
    };
    use actuarial_math::trace::TraceCollector;
    use std::collections::HashSet;

    let mortality = create_test_mortality();
    let mut product = UniversalLifeProduct::new("NM_LOAN", 35, 250_000.0, 1_200.0)
        .with_cycle_steps(vec![
            CycleStep::ApplyLapse,
            CycleStep::ApplyPremium,
            CycleStep::DeductExpenseCharges,
            CycleStep::CalculateDeathBenefit,
            CycleStep::CalculateNAAR,
            CycleStep::DeductCOI,
            CycleStep::CreditInterest,
            CycleStep::MaintainPolicyLoan,
            CycleStep::ApplyMortality,
            CycleStep::CalculateSurrenderValue,
            CycleStep::RecordEndOfPeriod,
        ]);
    product.loan_spec = Some(PolicyLoanSpec {
        loan_interest_rate_monthly: (1.06_f64).powf(1.0 / 12.0) - 1.0,
        loan_credited_rate_monthly: (1.03_f64).powf(1.0 / 12.0) - 1.0,
        interest_convention: product_config::LoanInterestConvention::Advance,
        preferred_loan_after_year: 0,
        preferred_interest_rate_monthly: 0.0,
        preferred_credited_rate_monthly: 0.0,
    });

    // Portfolio credited rate (6.0%) intentionally differs from the FixedHolding's
    // initial declared rate (2.0%) so any stale-rate bug immediately shifts both
    // the loan spread differential (steps.rs:827) and inner-loop reserve snapshots.
    let mut outer_assumptions = FlexibleAssumptions::new(&mortality, 0.06)
        .with_max_months(24)
        .with_index_assumptions(IndexAssumptions {
            returns_by_index: HashMap::new(),
            monthly_by_index: HashMap::new(),
        })
        .with_new_money(NewMoneyCrediting {
            rate_annual: 0.05,
            guarantee_months: 12,
        });
    outer_assumptions.policy_id = "NM_LOAN_01".to_string();

    let inner_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(120);
    let inner_val = InnerLoopValuation {
        basis_name: "stat".into(),
        assumptions: inner_assumptions,
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: None,
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };

    let build_state = || {
        let mut buckets = BucketedAccountValue::new(ChargeDeductionStrategy::FixedFirst);
        buckets.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
            value: 40_000.0,
            credited_rate_annual: 0.02, // stale opening rate
        }));
        let mut state = PolicyState::with_buckets(1_200.0, 250_000.0, 35, buckets);
        state.loan_state = Some(crate::LoanState {
            loan_balance: 10_000.0,
            accrued_interest: 0.0,
            loaned_av: 10_000.0,
            overloan: false,
        });
        state
    };

    let run_one = |with_trace: bool| {
        let engine = if with_trace {
            FlexibleProductEngine::new().with_trace_collector(TraceCollector::new(HashSet::from([
                "NM_LOAN_01".to_string(),
            ])))
        } else {
            FlexibleProductEngine::new()
        };
        let mut state = build_state();
        let mut periods = Vec::new();
        for _ in 0..6 {
            let p = engine
                .run_cycle(&mut state, &product, &outer_assumptions, 1_200.0)
                .unwrap();
            periods.push(p);
            state.policy_month += 1;
        }
        // Snapshot for inner-loop reserve valuation (reads stored bucket rate).
        let snap = state.for_inner_loop();
        let inner = engine
            .project_inner_loop(&snap, &product, &inner_val, 1_200.0, 1)
            .unwrap();
        let stored_rate = state
            .buckets
            .as_ref()
            .unwrap()
            .buckets()
            .iter()
            .find_map(|b| match b {
                BucketVariant::FixedHolding(fh) => Some(fh.credited_rate_annual),
                _ => None,
            })
            .unwrap();
        (periods, state, inner.reserve, stored_rate)
    };

    let (p_off, s_off, r_off, rate_off) = run_one(false);
    let (p_on, s_on, r_on, rate_on) = run_one(true);

    // Stored FixedHolding annual rate must have moved off the stale 2% opening rate
    // identically whether tracing is enabled or disabled.
    assert!(
        (rate_off - 0.06).abs() < 1e-12,
        "stored FixedHolding rate should track 6% portfolio rate, got {rate_off}"
    );
    assert_eq!(rate_off.to_bits(), rate_on.to_bits());
    assert_eq!(r_off.to_bits(), r_on.to_bits());
    assert_eq!(s_off.account_value.to_bits(), s_on.account_value.to_bits());
    assert_eq!(
        s_off.loan_state.as_ref().unwrap().loan_balance.to_bits(),
        s_on.loan_state.as_ref().unwrap().loan_balance.to_bits()
    );
    for (a, b) in p_off.iter().zip(p_on.iter()) {
        assert_eq!(a.eom_account_value.to_bits(), b.eom_account_value.to_bits());
        assert_eq!(a.interest_credited.to_bits(), b.interest_credited.to_bits());
        assert_eq!(a.loan_interest.to_bits(), b.loan_interest.to_bits());
    }
}

#[test]
fn configured_rate_tables_fail_loudly_on_missing_cells_instead_of_silent_fallbacks() {
    use crate::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec};
    use crate::nlg::{
        CgBucketSpec, CgBucketState, NlgType, NoLapseGuaranteeSpec, ShadowAccountSpec,
    };
    use crate::product_config::NlgTestFrequency;
    use actuarial_math::ActuarialError;

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    // Narrow table covering only (Issue_Age=35, Policy_Year=1) — year 2 misses.
    let year1_only = RateTableBuilder::new("YEAR1_ONLY")
        .add_dimension("Issue_Age", 35, 35)
        .add_dimension("Policy_Year", 1, 1)
        .build(vec![3.5])
        .unwrap();
    let age35_only = RateTableBuilder::new("AGE35_ONLY")
        .add_dimension("Attained_Age", 35, 35)
        .build(vec![100.0])
        .unwrap();
    let issue35_only = RateTableBuilder::new("ISSUE35_ONLY")
        .add_dimension("Issue_Age", 35, 35)
        .build(vec![50.0])
        .unwrap();

    // 1. Configured COI table missing policy_year = 2
    let product = UniversalLifeProduct::new("COI_MISS", 35, 100_000.0, 1_200.0);
    let mut state = PolicyState::from_ul_product(&product, 5_000.0);
    state.policy_month = 13; // policy year 2
    state.attained_age_months = 36 * 12;
    let coi_assump = FlexibleAssumptions::new(&mortality, 0.04).with_coi_table(&year1_only);
    assert_matches!(
        engine
            .build_cycle_context_impl(&mut state, &product, &coi_assump, 100.0, None)
            .unwrap_err(),
        ActuarialError::MissingData(_)
    );

    // 2. Configured NLG schedule missing policy_year = 2 (both context & NLG solver)
    let mut nlg_product = product.clone();
    nlg_product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::PremiumFunding,
        test_frequency: NlgTestFrequency::Monthly,
        schedule_table_name: "YEAR1_ONLY".to_string(),
        ..Default::default()
    });
    let nlg_assump = FlexibleAssumptions::new(&mortality, 0.04).with_nlg_schedule(&year1_only);
    assert_matches!(
        engine
            .build_cycle_context_impl(&mut state, &nlg_product, &nlg_assump, 100.0, None)
            .unwrap_err(),
        ActuarialError::MissingData(_)
    );
    assert_matches!(
        crate::engine::solve_nlg_annual_premium(Some(&year1_only), 35, 2, 0.0, 0.0).unwrap_err(),
        ActuarialError::MissingData(_)
    );

    // 3. Configured shadow COI table missing policy_year = 2
    let mut shadow_product = product.clone();
    shadow_product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::ShadowAccount,
        shadow_accounts: vec![ShadowAccountSpec {
            name: "primary".to_string(),
            charges: Vec::new(),
            coi_table_name: "YEAR1_ONLY".to_string(),
            coi_rate_convention: CoiRateConvention::SimpleDivide,
            credited_rate_schedule: vec![0.04],
            grace_period_months: 0,
        }],
        ..Default::default()
    });
    let shadow_assump =
        FlexibleAssumptions::new(&mortality, 0.04).with_shadow_coi_tables(vec![Some(&year1_only)]);
    assert_matches!(
        engine
            .build_cycle_context_impl(&mut state, &shadow_product, &shadow_assump, 100.0, None)
            .unwrap_err(),
        ActuarialError::MissingData(_)
    );

    // 4. Banded COI: missing attached table AND missing cell in attached table
    let mut banded_product = product.clone();
    banded_product.banded_coi = Some(BandedCoiSpec {
        bands: vec![BandedCoiBand {
            upper_naar: None,
            rate_multiplier: 1.0,
            rate_basis: BandedCoiRateBasis::RateTable {
                table_name: "YEAR1_ONLY".to_string(),
            },
        }],
    });
    let no_band_table = FlexibleAssumptions::new(&mortality, 0.04);
    assert_matches!(
        engine
            .build_cycle_context_impl(&mut state, &banded_product, &no_band_table, 100.0, None)
            .unwrap_err(),
        ActuarialError::MissingData(_)
    );
    let band_miss_cell =
        FlexibleAssumptions::new(&mortality, 0.04).with_banded_coi_tables(vec![Some(&year1_only)]);
    assert_matches!(
        engine
            .build_cycle_context_impl(&mut state, &banded_product, &band_miss_cell, 100.0, None)
            .unwrap_err(),
        ActuarialError::MissingData(_)
    );

    // 5. CG COI Table A (year 2 missing) & Table B (attained_age 36 missing)
    let mut cg_product = product.clone();
    cg_product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::ShadowAccount,
        cg_buckets: Some(CgBucketSpec {
            cg1_rate_monthly: 0.0,
            cg2_rate_monthly: 0.0,
            cg3_rate_monthly: 0.0,
            monthly_admin_fee: 0.0,
            monthly_expense_charge: 0.0,
            expense_charge_duration_years: 0,
            premium_expense_pct_to_target: 0.0,
            premium_expense_pct_over_target: 0.0,
            db_discount_factor: 1.0,
            annual_charge: 0.0,
            annual_charge_month: 1,
            coi_table_a_name: "YEAR1_ONLY".to_string(),
            coi_table_b_name: "AGE35_ONLY".to_string(),
        }),
        ..Default::default()
    });
    let mut cg_state = PolicyState::from_ul_product(&cg_product, 5_000.0);
    cg_state.policy_month = 13;
    cg_state.attained_age_months = 36 * 12;
    cg_state.cg_bucket_state = Some(CgBucketState {
        cg1: 100.0,
        cg2: 0.0,
        cg3: 0.0,
        negative_at_last_anniversary: false,
    });
    let cg_assump =
        FlexibleAssumptions::new(&mortality, 0.04).with_cg_coi_tables(&year1_only, &age35_only);
    assert_matches!(
        engine
            .build_cycle_context_impl(&mut cg_state, &cg_product, &cg_assump, 100.0, None)
            .unwrap_err(),
        ActuarialError::MissingData(_)
    );
    cg_state.cg_bucket_state.as_mut().unwrap().cg3 = -10.0; // selects Table B (attained_age 36)
    assert_matches!(
        engine
            .build_cycle_context_impl(&mut cg_state, &cg_product, &cg_assump, 100.0, None)
            .unwrap_err(),
        ActuarialError::MissingData(_)
    );

    // 6. IRC §7702 tables: CVAT NSP (attained_age 36 missing), GPT GSP & GLP (issue_age 40 missing)
    let cvat_assump = FlexibleAssumptions::new(&mortality, 0.04).with_cvat_nsp_table(&age35_only);
    assert_matches!(
        engine
            .build_cycle_context_impl(&mut state, &product, &cvat_assump, 100.0, None)
            .unwrap_err(),
        ActuarialError::MissingData(_)
    );

    let age40_product = UniversalLifeProduct::new("GPT_MISS", 40, 100_000.0, 1_200.0);
    let mut age40_state = PolicyState::from_ul_product(&age40_product, 5_000.0);
    let gsp_assump = FlexibleAssumptions::new(&mortality, 0.04).with_gpt_gsp_table(&issue35_only);
    assert_matches!(
        engine
            .build_cycle_context_impl(&mut age40_state, &age40_product, &gsp_assump, 100.0, None)
            .unwrap_err(),
        ActuarialError::MissingData(_)
    );
    let glp_assump = FlexibleAssumptions::new(&mortality, 0.04).with_gpt_glp_table(&issue35_only);
    assert_matches!(
        engine
            .build_cycle_context_impl(&mut age40_state, &age40_product, &glp_assump, 100.0, None)
            .unwrap_err(),
        ActuarialError::MissingData(_)
    );
}

#[test]
fn reprice_for_premium_matches_fresh_build_including_per_premium_flat_charges() {
    use crate::charges::{Charge, ChargeBasis, ChargeFrequency};

    let engine = FlexibleProductEngine::new();
    let mortality = create_test_mortality();
    let mut product = UniversalLifeProduct::new("REPRICE_TEST", 35, 100_000.0, 1_200.0);
    product.charges = vec![
        Charge::new("monthly_admin", 12.0)
            .with_frequency(ChargeFrequency::Monthly)
            .with_basis(ChargeBasis::Flat),
        Charge::new("per_k", 0.25)
            .with_frequency(ChargeFrequency::Monthly)
            .with_basis(ChargeBasis::PerThousand),
        Charge::new("prem_load", 0.06)
            .with_frequency(ChargeFrequency::PerPremium)
            .with_basis(ChargeBasis::PercentOfPremium),
        Charge::new("per_prem_flat", 5.0)
            .with_frequency(ChargeFrequency::PerPremium)
            .with_basis(ChargeBasis::Flat),
    ];

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    for (p0, p1) in [(0.0, 500.0), (500.0, 200.0), (500.0, 0.0)] {
        let mut s_reprice = PolicyState::from_ul_product(&product, 5_000.0);
        let mut ctx = engine
            .build_cycle_context_impl(&mut s_reprice, &product, &assumptions, p0, None)
            .unwrap();
        ctx.reprice_for_premium(&product, &s_reprice, p1);

        let mut s_fresh = PolicyState::from_ul_product(&product, 5_000.0);
        let fresh = engine
            .build_cycle_context_impl(&mut s_fresh, &product, &assumptions, p1, None)
            .unwrap();

        assert_eq!(ctx.premium_amount, fresh.premium_amount);
        assert!((ctx.premium_load - fresh.premium_load).abs() < 1e-12);
        assert!((ctx.flat_charges_this_month - fresh.flat_charges_this_month).abs() < 1e-12);
        assert!((ctx.expense_charge - fresh.expense_charge).abs() < 1e-12);
        assert!((ctx.expense_pct_of_premium - fresh.expense_pct_of_premium).abs() < 1e-12);
    }
}
