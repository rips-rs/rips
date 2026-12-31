//! A guarantee states its own length (actuary, 2026-09-28: a long guarantee
//! is not necessarily a lifetime one). `[enhanced_no_lapse_guarantee]` must carry
//! `guarantee_period`, and the guarantee stops protecting the policy the
//! month after the period ends.

use std::collections::HashMap;

use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{
    CycleStep, FlexibleAssumptions, FlexibleProductEngine, NoLapseGuaranteeSpec, PolicyOverrides,
    UniversalLifeProduct,
    charges::ExpenseCharges,
    nlg::NlgType,
    product_config::{NlgTestFrequency, PolicyInputs, ProductConfigFile},
};

fn product_toml(guarantee_period: &str) -> String {
    format!(
        r#"
[product]
product_id = "GUARANTEE_PERIOD_TEST"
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
nlg_type = "PremiumFunding"
schedule_table = "required_premium"
{guarantee_period}
"#
    )
}

fn build(toml: &str) -> Result<UniversalLifeProduct, String> {
    let config = ProductConfigFile::from_toml(toml).map_err(|e| e.to_string())?;
    config
        .build(PolicyInputs {
            issue_age: 35,
            face_amount: 100_000.0,
            target_premium: 0.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::new(),
        })
        .map_err(|e| e.to_string())
}

#[test]
fn a_guarantee_without_a_stated_period_does_not_load() {
    let err = build(&product_toml("")).unwrap_err();
    assert!(err.contains("guarantee_period"), "got: {err}");
}

#[test]
fn a_zero_month_guarantee_does_not_load() {
    let err = build(&product_toml("guarantee_period = { months = 0 }")).unwrap_err();
    assert!(err.contains("0 months"), "got: {err}");
}

#[test]
fn the_stated_period_reaches_the_spec() {
    let months = |p: &str| {
        build(&product_toml(p))
            .unwrap()
            .nlg
            .unwrap()
            .guarantee_months
    };
    assert_eq!(months(r#"guarantee_period = "to_maturity""#), None);
    assert_eq!(months("guarantee_period = { months = 240 }"), Some(240));
}

/// Months a zero-premium policy stays in force: its account value is
/// negative from month 1, so only the guarantee keeps it.
fn months_in_force(guarantee_months: Option<u32>) -> usize {
    let table = MortalityTable::new(vec![0.001; 66 * 100], 20, 85, 100, 0);
    let mortality = MortalityAssumptionSet::new(
        PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
    );
    let mut product = UniversalLifeProduct::new("GUARANTEE_PERIOD", 40, 100_000.0, 0.0)
        .with_corridor_factor(1.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(5.0))
        .with_maturity_age(65);
    // No schedule bound: the required premium is 0, so the test passes
    // every month the guarantee runs.
    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::PremiumFunding,
        catch_up_allowed: true,
        test_frequency: NlgTestFrequency::Monthly,
        accumulate_with_interest: false,
        accumulation_rate_monthly: 0.0,
        schedule_table_name: String::new(),
        shadow_accounts: Vec::new(),
        cg_buckets: None,
        guarantee_months,
    });
    product.cycle_steps = CycleStep::standard_gul_cycle();
    FlexibleProductEngine::new()
        .project_ul_with_overrides(
            &product,
            &PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 0.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            &FlexibleAssumptions::new(&mortality, 0.04),
            0.0,
        )
        .unwrap()
        .periods
        .len()
}

#[test]
fn the_guarantee_ends_after_its_period() {
    assert_eq!(months_in_force(Some(12)), 13, "lapses in month 13");
    assert_eq!(months_in_force(None), 25 * 12, "to maturity");
}

/// An enhanced guarantee is tested every month: the default cycle gains
/// `EvaluateNoLapseGuarantee` right after the premium and nothing else
/// moves; a custom cycle without it refuses to load, since the guarantee
/// would otherwise never engage.
#[test]
fn an_enhanced_guarantee_is_always_tested() {
    let product = build(&product_toml(r#"guarantee_period = "to_maturity""#)).unwrap();
    let mut expected = CycleStep::standard_ul_cycle();
    let at = expected
        .iter()
        .position(|s| *s == CycleStep::ApplyPremium)
        .unwrap()
        + 1;
    expected.insert(at, CycleStep::EvaluateNoLapseGuarantee);
    assert_eq!(product.cycle_steps, expected);
    assert_eq!(
        product.cycle_steps[0],
        CycleStep::ApplyLapse,
        "lapse timing unchanged"
    );

    let custom = product_toml(r#"guarantee_period = "to_maturity""#).replace(
        "[constraints]",
        "cycle_steps = [\"ApplyLapse\", \"ApplyPremium\", \"DeductCOI\", \"CreditInterest\", \"RecordEndOfPeriod\"]\n\n[constraints]",
    );
    let err = build(&custom).unwrap_err();
    assert!(err.contains("EvaluateNoLapseGuarantee"), "got: {err}");
}
