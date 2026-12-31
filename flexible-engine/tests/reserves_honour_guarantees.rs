//! Reserves honour no-lapse guarantees (actuary, 2026-09-29). A
//! valuation-date reserve projection of a guaranteed policy pays the recipe's
//! `guaranteed_policy_premium`. `keep_in_force` pays, each month, the least
//! premium that keeps the policy in force:
//! - the Minimum Monthly Premium while the basic guarantee protects it;
//! - the enhanced guarantee's funding gap while that is active;
//! - otherwise what keeps the cash value just above zero.
//!
//! The whole projection is minimally funded.

use actuarial_math::common::rate_table::RateTableBuilder;
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{
    BasicNlgState, BasicNoLapseGuaranteeSpec, CycleStep, FlexibleAssumptions,
    FlexibleProductEngine, GuaranteedPremium, NoLapseGuaranteeSpec, PolicyState,
    UniversalLifeProduct,
    charges::{ExpenseCharges, SurrenderChargeSchedule},
    nlg::NlgType,
    product_config::NlgTestFrequency,
    reserve_recipe::ReserveRecipe,
};

const FACE: f64 = 100_000.0;
const KEEP: Option<GuaranteedPremium> = Some(GuaranteedPremium::KeepInForce);

fn mortality() -> MortalityAssumptionSet {
    let table = MortalityTable::new(vec![0.001; 66 * 100], 20, 85, 100, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

/// $100 a month of flat charges and a 5% premium load: the load is what a
/// keep-in-force premium that skipped it would visibly miss.
fn product() -> UniversalLifeProduct {
    UniversalLifeProduct::new("KEEP_IN_FORCE", 40, FACE, 0.0)
        .with_corridor_factor(1.0)
        .with_expense_charges(
            ExpenseCharges::new()
                .with_per_policy(100.0)
                .with_premium_load(0.05),
        )
        .with_maturity_age(65)
}

fn basic_spec() -> BasicNoLapseGuaranteeSpec {
    BasicNoLapseGuaranteeSpec {
        period_months: 60,
        rate_table_name: None,
    }
}

/// A state at `policy_month` with the given account value.
fn state_at(policy_month: u32, account_value: f64) -> PolicyState {
    let mut s = PolicyState::new_ul(account_value, FACE, 40);
    s.policy_month = policy_month;
    s.attained_age_months = 40 * 12 + policy_month - 1;
    s
}

fn project(
    product: &UniversalLifeProduct,
    state: &PolicyState,
    assumptions: &FlexibleAssumptions,
    months: u32,
    premium: Option<GuaranteedPremium>,
) -> (Vec<flexible_engine::MonthlyPeriod>, PolicyState) {
    FlexibleProductEngine::new()
        .project_reprojected_path_to_with(
            state,
            product,
            assumptions,
            50.0,
            1,
            months,
            None,
            premium,
        )
        .unwrap()
}

#[test]
fn inside_the_basic_period_it_pays_the_minimum_monthly_premium() {
    let mut product = product();
    product.basic_nlg = Some(basic_spec());
    let mut state = state_at(12, -2_000.0);
    state.basic_nlg =
        BasicNlgState::for_policy(Some(&basic_spec()), 40, FACE, Some(75.0), None, 0.0, 12)
            .unwrap();
    let mortality = mortality();
    let a = FlexibleAssumptions::new(&mortality, 0.04);
    let (path, end) = project(&product, &state, &a, 1, KEEP);
    assert_eq!(
        path.len(),
        1,
        "protected despite the negative account value"
    );
    let paid = path[0].premium / path[0].bom_inforce;
    assert!((paid - 75.0).abs() < 1e-9, "paid {paid}, the MMP is 75");
    assert!(end.lapse_protected(), "the basic test still holds");
}

#[test]
fn once_no_guarantee_protects_it_keeps_the_cash_value_just_above_zero() {
    // Month 61: the 60-month basic guarantee has ended, and the account
    // value is negative. Keep-in-force cures it this month; the premium
    // load is charged on the solved premium, so the month ends at the
    // lapse threshold + $0.01, not $0.01 + 5% of the premium.
    let mut product = product();
    product.basic_nlg = Some(basic_spec());
    let mut state = state_at(61, -500.0);
    state.basic_nlg =
        BasicNlgState::for_policy(Some(&basic_spec()), 40, FACE, Some(75.0), None, 0.0, 61)
            .unwrap();
    let mortality = mortality();
    let a = FlexibleAssumptions::new(&mortality, 0.04);
    let (path, end) = project(&product, &state, &a, 1, KEEP);
    assert_eq!(path.len(), 1, "not lapsed at the start of month 61");
    // plain_cv_gap targets threshold + $0.01. Its backward walk takes the
    // month's COI from the start-of-month amount at risk, which a negative
    // account value slightly overstates, so it lands a few cents over. A
    // premium that escaped the 5% load would land ~$32 over.
    assert!(
        (0.01..1.0).contains(&end.account_value),
        "the month ends just above zero: {}",
        end.account_value
    );
    // With the planned premium the same policy lapses before paying.
    assert!(project(&product, &state, &a, 1, None).0.is_empty());
}

/// A negative account value is carried only under a guarantee, and premium
/// is the only way back from it (actuary, 2026-09-29). The month after the
/// basic guarantee ends opens negative; the keep-in-force premium must bring
/// it back above zero. A percentage surrender charge on the negative value
/// used to be negative too, which put the cure target below zero, so the
/// month ended at about −$3 and stayed in force regardless.
#[test]
fn the_month_after_the_guarantee_ends_restores_a_negative_account_value() {
    let mut product =
        product().with_surrender_schedule(SurrenderChargeSchedule::percentage(vec![0.08; 10]));
    product.basic_nlg = Some(basic_spec());
    let mut state = state_at(61, -500.0);
    state.basic_nlg =
        BasicNlgState::for_policy(Some(&basic_spec()), 40, FACE, Some(75.0), None, 0.0, 61)
            .unwrap();
    let mortality = mortality();
    let a = FlexibleAssumptions::new(&mortality, 0.04);
    let (path, end) = project(&product, &state, &a, 12, KEEP);
    assert_eq!(path.len(), 12, "cured, so it stays in force");
    assert!(
        (0.01..1.0).contains(&path[0].eom_account_value),
        "month 61 ends just above zero: {}",
        path[0].eom_account_value
    );
    assert!(end.account_value > 0.0);
}

/// If the month's premium cannot restore the value — here a 100% premium load
/// takes all of it — the policy carries a negative value out of an unprotected
/// month, and lapses with no value at the next month's start.
#[test]
fn a_negative_value_that_premium_cannot_restore_lapses() {
    let mut product = UniversalLifeProduct::new("NO_CURE", 40, FACE, 0.0)
        .with_corridor_factor(1.0)
        .with_expense_charges(
            ExpenseCharges::new()
                .with_per_policy(100.0)
                .with_premium_load(1.0),
        )
        .with_maturity_age(65);
    product.basic_nlg = Some(basic_spec());
    let mut state = state_at(61, -500.0);
    state.basic_nlg =
        BasicNlgState::for_policy(Some(&basic_spec()), 40, FACE, Some(75.0), None, 0.0, 61)
            .unwrap();
    let mortality = mortality();
    let a = FlexibleAssumptions::new(&mortality, 0.04);
    let (path, _) = project(&product, &state, &a, 12, KEEP);
    assert_eq!(
        path.len(),
        1,
        "month 61 is allowed its cure; month 62 lapses"
    );
    assert!(path[0].eom_account_value < 0.0);
}

#[test]
fn while_the_enhanced_guarantee_is_active_it_pays_the_funding_gap() {
    // Premium-funding guarantee: cumulative requirement 1,200 in year 1;
    // the policy has accumulated 1,000, so the month's premium is the 200
    // that meets it, whatever the (negative) account value.
    let mut product = product();
    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::PremiumFunding,
        catch_up_allowed: false,
        test_frequency: NlgTestFrequency::Monthly,
        accumulate_with_interest: false,
        accumulation_rate_monthly: 0.0,
        schedule_table_name: "required".into(),
        shadow_accounts: Vec::new(),
        cg_buckets: None,
        guarantee_months: None,
    });
    let mut steps = CycleStep::standard_ul_cycle();
    steps.insert(3, CycleStep::EvaluateNoLapseGuarantee);
    product.cycle_steps = steps;
    let schedule = RateTableBuilder::new("required")
        .add_dimension("Issue_Age", 40, 40)
        .add_dimension("Policy_Year", 1, 25)
        .build_with_fill(1_200.0)
        .unwrap();
    let mortality = mortality();
    let a = FlexibleAssumptions::new(&mortality, 0.04).with_nlg_schedule(&schedule);
    let mut state = state_at(6, -3_000.0);
    state.nlg_accumulated_value = 1_000.0;
    state.engage_enhanced_nlg(product.nlg.as_ref());
    let (path, end) = project(&product, &state, &a, 1, KEEP);
    assert_eq!(path.len(), 1);
    let paid = path[0].premium / path[0].bom_inforce;
    assert!((paid - 200.0).abs() < 0.05, "paid {paid}, the gap is 200");
    assert!(end.nlg_active, "the guarantee stays in force");
}

#[test]
fn a_policy_negative_when_its_basic_guarantee_ends_stays_in_force() {
    // Pays exactly its $75 MMP against $100 of charges: negative inside the
    // period, then minimally funded after it. Keep-in-force carries it
    // through month 61 and on; the planned $50 lapses it on day one.
    let mut product = product();
    product.basic_nlg = Some(basic_spec());
    let mut state = state_at(1, 0.0);
    state.basic_nlg =
        BasicNlgState::for_policy(Some(&basic_spec()), 40, FACE, Some(75.0), None, 0.0, 1).unwrap();
    let mortality = mortality();
    let a = FlexibleAssumptions::new(&mortality, 0.04);
    let (path, end) = project(&product, &state, &a, 72, KEEP);
    assert_eq!(path.len(), 72, "in force through month 72");
    assert!(end.account_value > 0.0, "cured after the guarantee ended");
    assert!(project(&product, &state, &a, 72, None).0.len() < 72);
}

#[test]
fn a_policy_without_a_guarantee_pays_its_planned_premium() {
    let product = product();
    let mortality = mortality();
    let a = FlexibleAssumptions::new(&mortality, 0.04);
    let state = state_at(12, 5_000.0);
    let (with, _) = project(&product, &state, &a, 12, KEEP);
    let (planned, _) = project(&product, &state, &a, 12, None);
    assert_eq!(with.len(), planned.len());
    for (x, y) in with.iter().zip(&planned) {
        assert_eq!(x.premium, y.premium);
        assert_eq!(x.eom_account_value, y.eom_account_value);
    }
}

#[test]
fn a_valuation_date_cash_flow_recipe_must_state_the_guaranteed_premium() {
    let recipe = |extra: &str| -> ReserveRecipe {
        toml::from_str(&format!(
            r#"
{extra}
[projections]
kind = "named"
paths = [ {{ name = "reprojected", anchor = {{ kind = "at_valuation" }} }} ]
[valuation_premium]
kind = "cash_flow_method"
"#
        ))
        .unwrap()
    };
    let err = recipe("").validate_guaranteed_policy_premium().unwrap_err();
    assert!(err.contains("guaranteed_policy_premium"), "got: {err}");
    assert!(
        recipe(r#"guaranteed_policy_premium = "keep_in_force""#)
            .validate_guaranteed_policy_premium()
            .is_ok()
    );
    assert!(
        recipe(r#"guaranteed_policy_premium = "gmp""#)
            .validate_guaranteed_policy_premium()
            .is_ok()
    );
}

#[test]
fn an_identity_recipe_refuses_the_guaranteed_premium() {
    // The identity fast path never reads the field, so stating it would do
    // nothing — refused rather than ignored.
    let recipe = |extra: &str| -> ReserveRecipe { toml::from_str(extra).unwrap() };
    assert!(recipe("").is_identity_inner());
    let err = recipe(r#"guaranteed_policy_premium = "keep_in_force""#)
        .validate_guaranteed_policy_premium()
        .unwrap_err();
    assert!(err.contains("identity"), "got: {err}");
    assert!(recipe("").validate_guaranteed_policy_premium().is_ok());
}

#[test]
fn gmp_is_paid_at_the_policys_own_mode() {
    let mut product = product();
    product.basic_nlg = Some(basic_spec());
    let mut state = state_at(1, 20_000.0);
    state.basic_nlg =
        BasicNlgState::for_policy(Some(&basic_spec()), 40, FACE, Some(75.0), None, 0.0, 1).unwrap();
    let mortality = mortality();
    let a = FlexibleAssumptions::new(&mortality, 0.04);
    let paid = |modal_premium: f64, premium_mode: u32| -> Vec<f64> {
        let (path, _) = project(
            &product,
            &state,
            &a,
            12,
            Some(GuaranteedPremium::Gmp {
                modal_premium,
                premium_mode,
            }),
        );
        path.iter().map(|p| p.premium / p.bom_inforce).collect()
    };
    let monthly = paid(90.0, 12);
    assert!(
        monthly.iter().all(|p| (p - 90.0).abs() < 1e-9),
        "{monthly:?}"
    );
    let annual = paid(1_000.0, 1);
    assert!((annual[0] - 1_000.0).abs() < 1e-9);
    assert!(annual[1..].iter().all(|p| *p == 0.0), "{annual:?}");
}
