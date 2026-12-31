//! The fixed annuity's reference cell: lifelib's `MYGA_US_S` model point 1,
//! run on the RIPS deferred-annuity family (`spec/fixed-annuity` REQ-403).
//!
//! lifelib (`uslib/products/fixed_deferred_annuity`) publishes a
//! US multi-year guaranteed annuity. Point 1: issue age 60, $100,000 single
//! premium, 4.45% locked for five years over a 0.25% GMIR, a 9/8/7/6/5%
//! withdrawal charge with a 10% free allowance, and the Model #805 MGSV on
//! 87.5% of the premium at 2.80%.
//!
//! As `lifelib_va_us_s` does for the VA, this test runs the cell from **the
//! shipped declaration** in `config/product_mappings.toml`, so the thing under
//! test is the thing a run uses. It asserts mechanics, not agreement with
//! lifelib's numbers: the MVA, rollover, the window at the guarantee period's
//! end and lifelib's withdrawal schedule are not expressed
//! (`docs/products/lifelib_myga_us_s.md`). Decrements are switched off.

use actuarial_math::annuity::{Crediting, DeferredAnnuitySpec, FixedAnnuityTemplate, MgsvTerms};
use actuarial_math::fixed::ProjectionAssumptions;
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::deferred_annuity::{
    CreditState, CreditingTerms, DeferredAnnuityFamily, DeferredAnnuityFlows, DeferredAnnuityState,
};
use actuarial_math::policy_month::{
    MonthStep, PolicyClock, PolicyMonthState, PremiumTerms, step_month,
};
use actuarial_math::product::mappings::ProductMappingConfig;

type State = PolicyMonthState<DeferredAnnuityState>;

const PREMIUM: f64 = 100_000.0;
const ISSUE_AGE: u32 = 60;

/// Clean-room inline declaration of the lifelib `MYGA_US_S` reference cell.
fn template() -> FixedAnnuityTemplate {
    let config = ProductMappingConfig::parse(
        r#"
[products.MYGA_US_S]
kind = "fixed_annuity"
inforce_types = ["FixedAnnuity"]
[products.MYGA_US_S.params]
declared_rate = 0.0445
gmir = 0.0025
guarantee_years = 5
nonforfeiture_rate = 0.028
surrender_charge = [0.09, 0.08, 0.07, 0.06, 0.05]
free_withdrawal_pct = 0.10
[products.MYGA_US_S.accounts]
cash = "00110100"
"#,
    )
    .expect("inline MYGA_US_S mapping parses");
    let section = config
        .products
        .get("MYGA_US_S")
        .expect("MYGA_US_S declared");
    FixedAnnuityTemplate::from_section("MYGA_US_S", section)
        .expect("the section parses")
        .expect("MYGA_US_S is a fixed annuity")
}

fn no_mortality() -> MortalityAssumptionSet {
    let table = MortalityTable::new(vec![0.0; 66 * 50], 20, 85, 50, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

fn monthly(annual: f64) -> f64 {
    (1.0_f64 + annual).powf(1.0 / 12.0) - 1.0
}

/// March the cell from issue at `utilization`, the block's rate after the
/// guarantee period at 3%.
fn march(
    spec: &DeferredAnnuitySpec,
    utilization: f64,
    months: u32,
) -> (Vec<MonthStep<DeferredAnnuityFlows>>, State) {
    let mortality = no_mortality();
    let basis = ProjectionAssumptions {
        mortality: &mortality,
        underwriting: None,
        lapse: None,
        discount_rate: 0.0,
        max_years: None,
    };
    let family = DeferredAnnuityFamily::new(spec, CreditingTerms::Declared, utilization);
    let mut state = PolicyMonthState {
        inforce: 1.0,
        clock: PolicyClock {
            policy_month: 1,
            attained_age_months: ISSUE_AGE * 12,
            issue_year: None,
        },
        rates: Default::default(),
        contract: DeferredAnnuityState {
            credit: CreditState::new_business(spec),
            ..Default::default()
        },
    };
    let mut steps = Vec::new();
    for month in 1..=months {
        let terms = PremiumTerms {
            annual: if month == 1 { PREMIUM } else { 0.0 },
            mode: 1,
        };
        let step = step_month(&family, &mut state, &basis, terms, &monthly(0.03))
            .expect("the cell steps")
            .expect("the policy is in force");
        steps.push(step);
    }
    (steps, state)
}

/// The declaration carries the cell's terms. If someone edits the mapping
/// section, this says which number moved.
#[test]
fn the_declaration_is_the_lifelib_cell() {
    let spec = template().spec_for(ISSUE_AGE);
    assert_eq!(
        spec.crediting,
        Crediting::Declared {
            declared_rate: 0.0445,
            gmir: 0.0025,
            guarantee_years: 5,
        }
    );
    assert_eq!(
        spec.floor,
        Some(MgsvTerms {
            nonforfeiture_rate: 0.028
        })
    );
    assert_eq!(spec.surrender_charge, vec![0.09, 0.08, 0.07, 0.06, 0.05]);
    assert_eq!(spec.free_withdrawal_pct, 0.10);
    assert_eq!((spec.me_rate, spec.admin_rate), (0.0, 0.0));
    assert!(spec.gmdb.is_none() && spec.glwb.is_none());
}

/// Twelve months at the locked rate are one year of it.
#[test]
fn a_year_credits_the_declared_rate() {
    let spec = template().spec_for(ISSUE_AGE);
    let (_, state) = march(&spec, 0.0, 12);
    let expected = PREMIUM * 1.0445;
    assert!(
        (state.contract.account_value - expected).abs() < 1e-6,
        "{} vs {expected}",
        state.contract.account_value
    );
}

/// The free allowance is 10% of the account value at each anniversary; a
/// withdrawal above it pays the year's charge on the excess.
#[test]
fn the_free_allowance_resets_and_the_excess_is_charged() {
    let spec = template().spec_for(ISSUE_AGE);
    let (steps, _) = march(&spec, 1.5, 13);
    // Year 1: 15% of the premium requested, 10% free, 9% on the excess.
    assert!((steps[0].contract.withdrawal - 15_000.0).abs() < 1e-9);
    assert!((steps[0].contract.withdrawal_surrender_charge - 0.09 * 5_000.0).abs() < 1e-9);
    assert!(steps[1..12].iter().all(|s| s.contract.withdrawal == 0.0));
    // Year 2 opens on the anniversary's account value, at 8% on the excess.
    let av = steps[11].contract.eom_account_value;
    assert!((steps[12].contract.withdrawal - 0.15 * av).abs() < 1e-6);
    assert!((steps[12].contract.withdrawal_surrender_charge - 0.08 * 0.05 * av).abs() < 1e-6);
}

/// The MGSV opens at 87.5% of the premium and rolls at 2.80%, and the
/// year-1 surrender value is `AV − 9% × (AV − free remaining)` above it.
#[test]
fn the_floor_rolls_at_the_nonforfeiture_rate() {
    let spec = template().spec_for(ISSUE_AGE);
    let (steps, state) = march(&spec, 0.0, 12);
    let mgsv = 0.875 * PREMIUM * 1.028;
    assert!(
        (state.contract.mgsv - mgsv).abs() < 1e-6,
        "{}",
        state.contract.mgsv
    );
    let m6 = &steps[5];
    let av = m6.contract.eom_account_value;
    let expected = av - 0.09 * (av - 0.10 * PREMIUM);
    assert!((m6.surrender_value - expected).abs() < 1e-9);
    assert!(
        m6.surrender_value > 0.875 * PREMIUM,
        "the floor does not bind"
    );
}

/// After the guarantee period the rate renews at the block's.
#[test]
fn the_rate_renews_after_the_guarantee() {
    let spec = template().spec_for(ISSUE_AGE);
    let (steps, _) = march(&spec, 0.0, 61);
    let growth = |k: usize| steps[k].contract.fund_growth / steps[k].contract.bom_account_value;
    assert!(
        (growth(59) - monthly(0.0445)).abs() < 1e-12,
        "month 60 is locked"
    );
    assert!(
        (growth(60) - monthly(0.03)).abs() < 1e-12,
        "month 61 renews"
    );
}
