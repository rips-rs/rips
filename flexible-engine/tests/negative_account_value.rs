//! A negative account value is kept in state (it matches the admin system)
//! but used in no calculation except the account-value roll-forward itself
//! (actuary, 2026-09-29). Every other read sees it floored at zero.

use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{
    BasicNlgState, BasicNoLapseGuaranteeSpec, Charge, ChargeBasis, ChargeFrequency,
    DeathBenefitOption, FlexibleAssumptions, FlexibleProductEngine, GuaranteedPremium, PolicyState,
    ProjectionBasis, SurrenderChargeSchedule, UniversalLifeProduct,
    inner_loop::InnerLoopAccumulator,
    product_config::{CompanyExpense, ReserveFormula},
};

const FACE: f64 = 100_000.0;

#[test]
fn the_state_keeps_the_negative_value_and_fund_floors_it() {
    let mut s = PolicyState::new_ul(-500.0, FACE, 40);
    assert_eq!(s.account_value, -500.0);
    assert_eq!(s.fund(), 0.0);
    s.account_value = 250.0;
    assert_eq!(s.fund(), 250.0);
}

#[test]
fn a_negative_value_neither_adds_to_nor_takes_from_the_death_benefit() {
    // Option B used to pay face − 500.
    let b = DeathBenefitOption::IncreasingB.calculate_death_benefit(FACE, -500.0, 0.0, 2.5);
    assert_eq!(b, FACE);
    let a = DeathBenefitOption::LevelA.calculate_death_benefit(FACE, -500.0, 0.0, 2.5);
    assert_eq!(a, FACE);
}

#[test]
fn no_charge_is_levied_as_a_percentage_of_a_negative_value() {
    let charge = Charge::new("av_fee", 0.01)
        .with_frequency(ChargeFrequency::Monthly)
        .with_basis(ChargeBasis::PercentOfAV);
    // It used to come out negative, crediting the account.
    assert_eq!(
        charge.calculate(3, 1, 0.0, FACE, -2_000.0, ProjectionBasis::Current),
        0.0
    );
}

#[test]
fn there_is_no_surrender_charge_on_a_negative_value() {
    assert_eq!(
        SurrenderChargeSchedule::percentage(vec![0.08]).get_charge(1, -500.0),
        0.0
    );
    assert_eq!(
        SurrenderChargeSchedule::flat(vec![300.0]).get_charge(1, -500.0),
        0.0
    );
}

#[test]
fn a_negative_final_value_offsets_nothing_in_the_reserve() {
    let acc = InnerLoopAccumulator {
        pv_benefits: 1_000.0,
        pv_premiums: 400.0,
        final_account_value: -500.0,
        ..Default::default()
    };
    // It used to add the $500 to the reserve.
    assert_eq!(
        ReserveFormula::PvBenefitsMinusPvPremiumsMinusAv.evaluate(&acc, CompanyExpense::Include),
        600.0
    );
}

/// One keep-in-force month inside the basic guarantee with the account value
/// at −2,000: the roll-forward carries it, but the option-B death benefit,
/// the percent-of-AV charge and the AV released at death all see zero.
#[test]
fn a_protected_negative_month_uses_the_value_only_in_the_roll_forward() {
    let table = MortalityTable::new(vec![0.001; 66 * 100], 20, 85, 100, 0);
    let mortality = MortalityAssumptionSet::new(
        PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
    );
    let spec = BasicNoLapseGuaranteeSpec {
        period_months: 60,
        rate_table_name: None,
    };
    let mut product = UniversalLifeProduct::new("NEG_AV", 40, FACE, 0.0)
        .with_db_option(DeathBenefitOption::IncreasingB)
        .with_charges(vec![
            Charge::new("admin", 100.0).with_frequency(ChargeFrequency::Monthly),
            Charge::new("av_fee", 0.01)
                .with_frequency(ChargeFrequency::Monthly)
                .with_basis(ChargeBasis::PercentOfAV),
        ])
        .with_maturity_age(65);
    product.basic_nlg = Some(spec.clone());
    let mut state = PolicyState::new_ul(-2_000.0, FACE, 40);
    state.policy_month = 12;
    state.attained_age_months = 40 * 12 + 11;
    state.basic_nlg =
        BasicNlgState::for_policy(Some(&spec), 40, FACE, Some(75.0), None, 0.0, 12).unwrap();
    let a = FlexibleAssumptions::new(&mortality, 0.04);
    let (path, end) = FlexibleProductEngine::new()
        .project_reprojected_path_to_with(
            &state,
            &product,
            &a,
            0.0,
            1,
            1,
            None,
            Some(GuaranteedPremium::KeepInForce),
        )
        .unwrap();

    let p = &path[0];
    assert!(
        end.account_value < -2_000.0,
        "the roll-forward carries it further negative"
    );
    assert_eq!(
        p.death_benefit, FACE,
        "option B adds nothing for a negative value"
    );
    assert_eq!(p.av_released_at_death, 0.0);
    // The only charges are the flat $100: the 1% of a negative value is zero.
    let charges = p.expense_charges / p.bom_inforce;
    assert!((charges - 100.0).abs() < 1e-9, "charges {charges}");
}
