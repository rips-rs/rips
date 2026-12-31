//! `[basic_no_lapse_guarantee]`: the standard-UL Minimum Monthly Premium
//! provision (at most 60 months). While credited premiums keep up with the
//! sum of Minimum Monthly Premiums, a negative account value does not lapse
//! the policy. Nothing else changes: voluntary lapse runs as usual and the
//! enhanced guarantee's `nlg_active` stays off.

use std::collections::HashMap;

use actuarial_math::decrement::{LapseBasis, LapseMetadata, LapseTable};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{
    BasicNlgState, BasicNoLapseGuaranteeSpec, FlexibleAssumptions, FlexibleProductEngine,
    PolicyOverrides, PolicyState, UniversalLifeProduct,
    charges::ExpenseCharges,
    product_config::{PolicyInputs, ProductConfigFile},
};

const FACE: f64 = 100_000.0;
const MMP: f64 = 50.0;

fn mortality() -> MortalityAssumptionSet {
    let table = MortalityTable::new(vec![0.001; 66 * 100], 20, 85, 100, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

/// Charges of $100 a month: a $50-a-month premium drives the account
/// value negative in month 1, so only the guarantee keeps the policy.
fn product(period_months: Option<u32>) -> UniversalLifeProduct {
    let mut product = UniversalLifeProduct::new("BASIC_NLG", 40, FACE, 0.0)
        .with_corridor_factor(1.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(100.0))
        .with_maturity_age(65);
    product.basic_nlg = period_months.map(|period_months| BasicNoLapseGuaranteeSpec {
        period_months,
        rate_table_name: None,
    });
    product
}

fn project(
    product: &UniversalLifeProduct,
    monthly_premium: f64,
    mmp: Option<f64>,
    assumptions: &FlexibleAssumptions,
) -> flexible_engine::FlexibleProjection {
    FlexibleProductEngine::new()
        .project_ul_with_overrides(
            product,
            &PolicyOverrides {
                face_amount: FACE,
                annual_premium: monthly_premium * 12.0,
                premium_mode: Some(12),
                minimum_monthly_premium: mmp,
            },
            assumptions,
            0.0,
        )
        .unwrap()
}

#[test]
fn paying_the_minimum_keeps_the_policy_through_the_period_then_it_lapses() {
    let mortality = mortality();
    let a = FlexibleAssumptions::new(&mortality, 0.04);
    let kept = project(&product(Some(12)), MMP, Some(MMP), &a);
    assert_eq!(
        kept.periods.len(),
        13,
        "protected months 1-12, lapses in 13"
    );
    assert!(
        kept.periods.iter().all(|p| !p.nlg_active),
        "not the enhanced guarantee"
    );
    // Without the provision the same policy lapses at once.
    assert_eq!(project(&product(None), MMP, Some(MMP), &a).periods.len(), 1);
}

#[test]
fn paying_less_than_the_minimum_gets_no_protection() {
    let mortality = mortality();
    let a = FlexibleAssumptions::new(&mortality, 0.04);
    assert_eq!(
        project(&product(Some(12)), MMP - 1.0, Some(MMP), &a)
            .periods
            .len(),
        1
    );
}

#[test]
fn a_policy_with_no_minimum_premium_anywhere_is_unprotected() {
    let mortality = mortality();
    let a = FlexibleAssumptions::new(&mortality, 0.04);
    assert_eq!(project(&product(Some(12)), MMP, None, &a).periods.len(), 1);
}

#[test]
fn voluntary_lapse_still_applies_while_protected() {
    let mortality = mortality();
    let lapse = LapseTable::new_simple(
        vec![0.10; 30],
        LapseMetadata::new(
            "flat".into(),
            "test".into(),
            "1".into(),
            LapseBasis::TotalLife,
        ),
        1,
        30,
    )
    .unwrap();
    let a = FlexibleAssumptions::new(&mortality, 0.04).with_lapse(&lapse);
    let kept = project(&product(Some(12)), MMP, Some(MMP), &a);
    assert_eq!(kept.periods.len(), 13);
    assert!(
        kept.periods[..12].iter().all(|p| p.lapse_rate > 0.0),
        "the basic guarantee does not zero voluntary lapse"
    );
}

#[test]
fn the_test_nets_loan_increases_and_the_policy_stated_amount_wins() {
    let spec = BasicNoLapseGuaranteeSpec {
        period_months: 60,
        rate_table_name: None,
    };
    let mut state = BasicNlgState::for_policy(Some(&spec), 40, FACE, Some(MMP), None, 1_000.0, 1)
        .unwrap()
        .expect("stated amount");
    assert_eq!(state.minimum_monthly_premium, MMP);
    state.required = 3.0 * MMP;
    state.credited = 3.0 * MMP + 20.0;
    assert!(
        state.protects(1_000.0),
        "loan unchanged since tracking began"
    );
    assert!(
        state.protects(1_020.0),
        "a $20 loan increase uses up the cushion"
    );
    assert!(!state.protects(1_020.01), "and a cent more fails the test");
    state.in_period = false;
    assert!(!state.protects(0.0), "no protection after the period");
}

#[test]
fn reserves_carry_the_basic_guarantee() {
    let mut state = PolicyState::new_ul(0.0, FACE, 40);
    state.basic_nlg = BasicNlgState::for_policy(
        Some(&BasicNoLapseGuaranteeSpec {
            period_months: 60,
            rate_table_name: None,
        }),
        40,
        FACE,
        Some(MMP),
        None,
        0.0,
        1,
    )
    .unwrap();
    assert!(state.lapse_protected());
    // Reserves honour no-lapse guarantees (actuary, 2026-09-29).
    let reserve_state = state.for_inner_loop();
    assert_eq!(reserve_state.basic_nlg, state.basic_nlg);
    assert!(reserve_state.lapse_protected());
}

fn toml(section: &str) -> String {
    format!(
        r#"
[product]
product_id = "BASIC_NLG_TOML"
coi_rate_convention = "Monthly"
guaranteed_interest_rate = 0.04

[constraints]
issue_age = [18, 80]
face_amount = [25_000.0, 10_000_000.0]
db_options = ["LevelA"]
default_db_option = "LevelA"
premium_modes = [12]
default_premium_mode = 12

{section}
"#
    )
}

fn build(section: &str) -> Result<UniversalLifeProduct, String> {
    ProductConfigFile::from_toml(&toml(section))
        .map_err(|e| e.to_string())?
        .build(PolicyInputs {
            issue_age: 35,
            face_amount: FACE,
            target_premium: 0.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::new(),
        })
        .map_err(|e| e.to_string())
}

#[test]
fn the_basic_guarantee_is_at_most_60_months() {
    let ok = build(
        "[basic_no_lapse_guarantee]\nperiod_months = 60\nminimum_monthly_premium_table = \"mmp\"",
    )
    .unwrap();
    assert_eq!(
        ok.basic_nlg,
        Some(BasicNoLapseGuaranteeSpec {
            period_months: 60,
            rate_table_name: Some("mmp".into()),
        })
    );
    let err = build("[basic_no_lapse_guarantee]\nperiod_months = 61").unwrap_err();
    assert!(err.contains("[enhanced_no_lapse_guarantee]"), "got: {err}");
    assert!(build("[basic_no_lapse_guarantee]\nperiod_months = 0").is_err());
}

#[test]
fn the_retired_section_name_refuses_instead_of_vanishing() {
    let err = build("[no_lapse_guarantee]\nenabled = true").unwrap_err();
    assert!(
        err.contains("renamed [enhanced_no_lapse_guarantee]"),
        "got: {err}"
    );
}

#[test]
fn partial_surrenders_count_against_the_test() {
    use flexible_engine::{CycleStep, SurrenderChargeSchedule, WithdrawalSpec};
    let mortality = mortality();
    let mut product = UniversalLifeProduct::new("BASIC_NLG_WD", 45, FACE, 0.0)
        .with_premium_mode(12)
        .with_corridor_factor(1.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(300.0))
        .with_surrender_schedule(SurrenderChargeSchedule::percentage(vec![0.05; 5]))
        .with_maturity_age(65);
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
        free_withdrawal_pct: 0.0,
        fee_per_withdrawal: 0.0,
        available_after_year: 1,
        min_remaining_face: 25_000.0,
    });
    product.basic_nlg = Some(BasicNoLapseGuaranteeSpec {
        period_months: 60,
        rate_table_name: None,
    });
    // A $5,000 deposit carries the account value positive for a while
    // (withdrawals need one); the $50 premium only ever equals the minimum,
    // so any partial surrender leaves the test short.
    let months = |withdrawal_rate: f64| {
        FlexibleProductEngine::new()
            .project_ul_with_overrides(
                &product,
                &PolicyOverrides {
                    face_amount: FACE,
                    annual_premium: MMP * 12.0,
                    premium_mode: Some(12),
                    minimum_monthly_premium: Some(MMP),
                },
                &FlexibleAssumptions::new(&mortality, 0.04).with_withdrawal_rate(withdrawal_rate),
                5_000.0,
            )
            .unwrap()
            .periods
            .len()
    };
    assert_eq!(months(0.0), 61, "protected to the end of the period");
    let with_surrenders = months(0.05);
    assert!(
        with_surrenders < 61,
        "a partial surrender breaks the test: lapsed in month {with_surrenders}"
    );
}

#[test]
fn the_product_table_applies_at_the_policy_face() {
    use actuarial_math::common::rate_table::RateTableBuilder;
    let table = RateTableBuilder::new("mmp")
        .add_dimension("Issue_Age", 40, 40)
        .build_with_fill(0.6)
        .unwrap();
    let spec = BasicNoLapseGuaranteeSpec {
        period_months: 60,
        rate_table_name: Some("mmp".into()),
    };
    let state = BasicNlgState::for_policy(Some(&spec), 40, 250_000.0, None, Some(&table), 0.0, 1)
        .unwrap()
        .expect("table fallback");
    assert_eq!(
        state.minimum_monthly_premium, 150.0,
        "0.60 per $1,000 of $250K"
    );
    let stated =
        BasicNlgState::for_policy(Some(&spec), 40, 250_000.0, Some(99.0), Some(&table), 0.0, 1)
            .unwrap()
            .unwrap();
    assert_eq!(
        stated.minimum_monthly_premium, 99.0,
        "the policy's stated amount wins"
    );
}

/// The case that motivated the provision: on `ul_standard` a monthly
/// endowment solve was bound by surviving month 1 (the annual $120 policy
/// fee drives a thin monthly premium's account value negative, and nothing
/// kept the policy), which over-endowed about 7×. With a basic guarantee
/// the early deficit is carried and the solve binds on endowment again.
#[test]
fn a_basic_guarantee_frees_the_monthly_solve_from_month_one() {
    use actuarial_math::common::RateTableRegistry;
    use flexible_engine::PremiumStrategy;
    const SYNTHETIC_NLG_UL_TOML: &str = r#"
corridor_factors_table = "corridor_factors"

[product]
product_id = "UL_NLG_Solve_Test"
product_code = "UL_BASIC"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.04

[constraints]
issue_age = [35, 36]
face_amount = [25_000.0, 5_000_000.0]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 12

[[charges]]
name = "policy_fee"
amount = 120.0
frequency = "Annual"
basis = "Flat"

[[charges]]
name = "premium_load"
amount = 0.05
guaranteed_amount = 0.06
frequency = "PerPremium"
basis = "PercentOfPremium"

[[charges]]
name = "unit_load"
amount = 0.25
guaranteed_amount = 0.40
frequency = "Monthly"
basis = "PerThousand"

[surrender_schedule]
is_percentage = true
charges = [0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01]

[[rate_table_mappings]]
role = "coi"
table = "coi"

[[rate_table_mappings]]
role = "unit_load"
table = "unit_load"
"#;
    let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../starter/data");
    let cfg = ProductConfigFile::from_toml(SYNTHETIC_NLG_UL_TOML).unwrap();
    let registry = RateTableRegistry::from_directory(data.join("tables")).unwrap();
    let mut product = cfg
        .build_with_registry(
            PolicyInputs {
                issue_age: 35,
                face_amount: 150_000.0,
                target_premium: 0.0,
                db_option: None,
                premium_mode: Some(12),
                characteristics: HashMap::from([
                    ("Gender".into(), "M".into()),
                    ("Risk_Class".into(), "NS".into()),
                ]),
            },
            &registry,
        )
        .unwrap();
    let mortality = mortality();
    let a = FlexibleAssumptions::new(&mortality, 0.04)
        .with_premium_strategy(PremiumStrategy::SolveToMaturity);
    let solve = |product: &UniversalLifeProduct| {
        FlexibleProductEngine::new()
            .project_ul_with_overrides(
                product,
                &PolicyOverrides {
                    face_amount: 150_000.0,
                    annual_premium: 0.0,
                    premium_mode: Some(12),
                    minimum_monthly_premium: Some(20.0),
                },
                &a,
                0.0,
            )
            .unwrap()
            .solved_premium
            .unwrap()
    };
    // ul_standard now ships the provision; take it off for the baseline.
    product.basic_nlg = None;
    let without = solve(&product);
    product.basic_nlg = Some(BasicNoLapseGuaranteeSpec {
        period_months: 60,
        rate_table_name: None,
    });
    let with = solve(&product);
    assert!(
        with < 0.6 * without,
        "with a basic guarantee {with:.2} vs without {without:.2}"
    );
}
