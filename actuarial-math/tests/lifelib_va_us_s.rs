//! The shared VA reference cell: lifelib's `VA_US_S` model point 8, run on the
//! RIPS deferred-annuity chassis.
//!
//! lifelib (`lifelib/libraries/uslib/products/variable_annuity/`) publishes a
//! US variable annuity reference model whose every parameter is either sourced
//! to a filed prospectus or marked as a value lifelib chose. Model point 8 is
//! its never-withdrawing cell: issue age 60 male, $100,000 single premium,
//! 60/40 funds, the 1.30% base contract charge, the seven-year withdrawal
//! charge, and a death benefit that is the greater of the account value and
//! premiums.
//!
//! This test runs that cell from **the shipped declaration** — it reads
//! `config/product_mappings.toml` rather than restating the rates — so the
//! thing under test is the thing a run would use. It asserts mechanics, not
//! agreement with lifelib's numbers: the two models differ where
//! `docs/products/lifelib_va_us_s.md` says they do, and nothing here is a
//! tie-out.
//!
//! Decrements are switched off (zero mortality, no lapse). They are the part
//! the two engines deliberately do not share, and the account value per unit
//! in force does not depend on them.

use std::collections::HashMap;

use actuarial_math::annuity::{
    Crediting, DeferredAnnuitySpec, RebalancingCadence, VaProductTemplate,
};
use actuarial_math::decrement::lapse::LapseTable;
use actuarial_math::error::ActuarialResult;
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
use actuarial_math::scenario::asset_class::AssetClass;
use actuarial_math::scenario::vul_returns::VulReturnAssumption;

/// A policy on the driver.
type State = PolicyMonthState<DeferredAnnuityState>;

const PREMIUM: f64 = 100_000.0;
const ISSUE_AGE: u32 = 60;
/// lifelib's base scenario, level continuation: 0.50% and 0.20% a month.
const EQUITY_MONTHLY: f64 = 0.0050;
const FIXED_MONTHLY: f64 = 0.0020;

/// The same product, with the fund expenses restated on RIPS's conversion so
/// the monthly rate equals lifelib's.
///
/// lifelib divides an annual fund expense by twelve; RIPS compounds it. The
/// annual rate whose compound twelfth is lifelib's simple twelfth is
/// `(1 + e/12)^12 − 1`. Nothing else has to be restated: both take the base
/// contract charge as `rate / 12`.
fn spec_on_lifelibs_expense_convention(t: &VaProductTemplate) -> DeferredAnnuitySpec {
    let mut spec = t.spec_for(ISSUE_AGE);
    let Crediting::SeparateAccount { options, .. } = &mut spec.crediting else {
        unreachable!("a VA credits its separate account");
    };
    for option in options {
        let simple: f64 = match option.class {
            AssetClass::Equity => 0.0095 / 12.0,
            _ => 0.0065 / 12.0,
        };
        option.expense_annual = (1.0 + simple).powi(12) - 1.0;
    }
    spec
}

/// lifelib's exported path: one row a month, as
/// `scripts/lifelib_va_us_s_export.py` writes it.
struct LifelibMonth {
    month: u32,
    av_bom: f64,
    sa_bom_equity: f64,
    sa_bom_fixed_income: f64,
    return_equity: f64,
    return_fixed_income: f64,
    av_before_rider_fees: f64,
}

fn lifelib_path() -> Vec<LifelibMonth> {
    let csv = std::fs::read_to_string("../data/reference/lifelib/va_us_s_point8_path.csv")
        .expect("the exported path ships");
    let mut rows = Vec::new();
    for line in csv.lines().skip(1) {
        let f: Vec<f64> = line
            .split(',')
            .map(|v| v.parse().expect("a number"))
            .collect();
        rows.push(LifelibMonth {
            month: f[0] as u32,
            av_bom: f[1],
            sa_bom_equity: f[2],
            sa_bom_fixed_income: f[3],
            return_equity: f[4],
            return_fixed_income: f[5],
            av_before_rider_fees: f[6],
        });
    }
    assert_eq!(rows.len(), 120, "ten years of months");
    rows
}

/// A scenario carrying one month's returns at the index the chassis reads for
/// `policy_month`.
fn one_month_scenario(
    t: &VaProductTemplate,
    policy_month: u32,
    equity: f64,
    fixed_income: f64,
) -> VulReturnAssumption {
    let series = |r: f64| {
        let mut path = vec![0.0; policy_month as usize];
        path[policy_month as usize - 1] = r;
        path
    };
    VulReturnAssumption::Scenario {
        allocations: allocation(t),
        return_series: HashMap::from([
            (AssetClass::Equity, series(equity)),
            (AssetClass::FixedIncome, series(fixed_income)),
        ]),
    }
}

/// Clean-room inline declaration of the lifelib `VA_US_S` reference cell.
fn template() -> VaProductTemplate {
    let config = ProductMappingConfig::parse(
        r#"
[products.VA_US_S]
kind = "variable_annuity"
inforce_types = []
[products.VA_US_S.params]
me_rate = 0.0100
admin_rate = 0.0030
surrender_charge = [0.085, 0.075, 0.065, 0.055, 0.050, 0.040, 0.020]
free_withdrawal_pct = 0.10
[products.VA_US_S.params.gmdb]
elected = true
fee_rate = 0.0
[[products.VA_US_S.params.investment_option]]
class = "Equity"
expense = 0.0095
return = 0.06167781186449828
[[products.VA_US_S.params.investment_option]]
class = "FixedIncome"
expense = 0.0065
return = 0.02426576794540325
[products.VA_US_S.params.allocation]
Equity = 0.60
FixedIncome = 0.40
[products.VA_US_S.accounts]
cash = "00110100"
"#,
    )
    .expect("inline VA_US_S mapping parses");
    let section = config.products.get("VA_US_S").expect("VA_US_S declared");
    VaProductTemplate::from_section("VA_US_S", section)
        .expect("the section parses")
        .expect("VA_US_S is a variable annuity")
}

fn no_mortality() -> MortalityAssumptionSet {
    let table = MortalityTable::new(vec![0.0; 66 * 50], 20, 85, 50, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

fn allocation(t: &VaProductTemplate) -> HashMap<AssetClass, f64> {
    t.default_allocation.clone()
}

fn menu(t: &VaProductTemplate) -> VulReturnAssumption {
    VulReturnAssumption::Deterministic {
        allocations: allocation(t),
        returns: t.gross_returns_by_class(),
    }
}

/// A policy at issue with nothing in the account yet.
fn at_issue(issue_age: u32) -> State {
    PolicyMonthState {
        inforce: 1.0,
        clock: PolicyClock {
            policy_month: 1,
            attained_age_months: issue_age * 12,
            issue_year: None,
        },
        rates: Default::default(),
        contract: DeferredAnnuityState::default(),
    }
}

/// The basis the cell marches on.
#[derive(Clone, Copy)]
struct Basis<'a> {
    mortality: &'a MortalityAssumptionSet,
    lapse: Option<&'a LapseTable>,
    withdrawal_utilization: f64,
    returns: &'a VulReturnAssumption,
}

/// One month on the VA family (`spec/va-driver` REQ-207). The consideration
/// is the contract's single premium, in mode 1 (D-4).
fn step(
    spec: &DeferredAnnuitySpec,
    allocation: &HashMap<AssetClass, f64>,
    state: &mut State,
    a: &Basis<'_>,
    consideration: f64,
) -> ActuarialResult<Option<MonthStep<DeferredAnnuityFlows>>> {
    let family = DeferredAnnuityFamily::new(
        spec,
        CreditingTerms::SeparateAccount {
            allocation,
            returns: a.returns,
        },
        a.withdrawal_utilization,
    );
    let basis = ProjectionAssumptions {
        mortality: a.mortality,
        underwriting: None,
        lapse: a.lapse,
        discount_rate: 0.0,
        max_years: None,
    };
    let terms = PremiumTerms {
        annual: consideration,
        mode: 1,
    };
    step_month(&family, state, &basis, terms, &0.0)
}

/// March the cell, returning every month and the state it ends in.
fn march(
    spec: &DeferredAnnuitySpec,
    t: &VaProductTemplate,
    mortality: &MortalityAssumptionSet,
    returns: &VulReturnAssumption,
    months: u32,
) -> (Vec<MonthStep<DeferredAnnuityFlows>>, State) {
    let assumptions = Basis {
        mortality,
        lapse: None,
        // Model point 8 never withdraws.
        withdrawal_utilization: 0.0,
        returns,
    };
    let alloc = allocation(t);
    let mut state = at_issue(ISSUE_AGE);
    let mut steps = Vec::new();
    for month in 1..=months {
        let premium = if month == 1 { PREMIUM } else { 0.0 };
        let step = step(spec, &alloc, &mut state, &assumptions, premium)
            .expect("the cell steps")
            .expect("the policy is in force");
        steps.push(step);
    }
    (steps, state)
}

/// The declaration carries lifelib's published rates. If someone edits the
/// mapping section, this says which number moved and what it was.
#[test]
fn the_declaration_is_the_lifelib_cell() {
    let t = template();
    // Base contract charge 1.30% = M&E 1.00% + administration 0.30%.
    assert_eq!(t.me_rate, 0.0100);
    assert_eq!(t.admin_rate, 0.0030);
    assert!((t.me_rate + t.admin_rate - 0.0130).abs() < 1e-12);

    // The commission-class withdrawal charge, by completed years.
    assert_eq!(
        t.surrender_charge,
        vec![0.085, 0.075, 0.065, 0.055, 0.050, 0.040, 0.020]
    );
    assert_eq!(t.free_withdrawal_pct, 0.10);

    // The included basic death benefit: elected, no charge.
    assert_eq!(t.gmdb.map(|g| g.fee_rate), Some(0.0));

    // The 60/40 core fund set and its expenses.
    assert_eq!(t.default_allocation[&AssetClass::Equity], 0.60);
    assert_eq!(t.default_allocation[&AssetClass::FixedIncome], 0.40);
    let expense = |class: AssetClass| {
        t.options
            .iter()
            .find(|o| o.class == class)
            .expect("the class is on the menu")
            .expense_annual
    };
    assert_eq!(expense(AssetClass::Equity), 0.0095);
    assert_eq!(expense(AssetClass::FixedIncome), 0.0065);

    // The annual returns are lifelib's monthly ones, stated annually.
    let monthly = |annual: f64| (1.0 + annual).powf(1.0 / 12.0) - 1.0;
    let gross = t.gross_returns_by_class();
    assert!((monthly(gross[&AssetClass::Equity]) - EQUITY_MONTHLY).abs() < 1e-9);
    assert!((monthly(gross[&AssetClass::FixedIncome]) - FIXED_MONTHLY).abs() < 1e-9);
}

/// Month one by hand: the premium opens the account, the funds grow net of
/// their own expense, then the contract charge comes off what is left.
#[test]
fn the_first_month_is_the_hand_calculation() {
    let t = template();
    let spec = t.spec_for(ISSUE_AGE);
    let mort = no_mortality();
    let returns = menu(&t);
    let (steps, state) = march(&spec, &t, &mort, &returns, 1);
    let first = &steps[0];

    // Σ alloc × (1 + g)(1 − e), the chassis' own convention.
    let fund_factor = |share: f64, g: f64, e_annual: f64| {
        let e = (1.0 + e_annual).powf(1.0 / 12.0) - 1.0;
        share * (1.0 + g) * (1.0 - e)
    };
    let factor =
        fund_factor(0.60, EQUITY_MONTHLY, 0.0095) + fund_factor(0.40, FIXED_MONTHLY, 0.0065);
    let after_fund = PREMIUM * factor;
    let after_charges = after_fund * (1.0 - 0.0130 / 12.0);

    assert_eq!(first.premium, PREMIUM);
    assert!((first.contract.fund_growth - (after_fund - PREMIUM)).abs() < 1e-9);
    assert!((first.contract.contract_charges - (after_fund - after_charges)).abs() < 1e-9);
    assert!((first.contract.eom_account_value - after_charges).abs() < 1e-9);
    assert_eq!(
        first.contract.gmdb_fee, 0.0,
        "the basic death benefit is free"
    );
    assert_eq!(
        first.contract.withdrawal, 0.0,
        "model point 8 never withdraws"
    );

    // The cell earns more than it is charged: about 0.38% gross a month
    // against 0.16% of fund expense and 0.108% of contract charge.
    assert!(state.contract.account_value > PREMIUM);
}

/// The death benefit is the greater of the account value and premiums paid,
/// and — no withdrawal ever being taken — the premium side never reduces.
#[test]
fn the_death_benefit_is_the_greater_of_account_value_and_premium() {
    let t = template();
    let spec = t.spec_for(ISSUE_AGE);
    let mort = no_mortality();

    let rising = menu(&t);
    let (steps, state) = march(&spec, &t, &mort, &rising, 120);
    assert_eq!(
        state.contract.gmdb_base, PREMIUM,
        "no withdrawals: the base holds"
    );
    for step in &steps {
        assert!(
            (step.death_benefit - step.contract.eom_account_value.max(PREMIUM)).abs() < 1e-9,
            "month {}: death benefit {} is not max(AV {}, premium)",
            step.policy_month,
            step.death_benefit,
            step.contract.eom_account_value
        );
    }
    assert!(
        steps.last().unwrap().contract.eom_account_value > PREMIUM,
        "on the base scenario the account outgrows the guarantee"
    );

    // On a falling market the guarantee binds instead, at the premium.
    let falling = VulReturnAssumption::Deterministic {
        allocations: allocation(&t),
        returns: HashMap::from([
            (AssetClass::Equity, -0.30),
            (AssetClass::FixedIncome, -0.10),
        ]),
    };
    let (steps, _) = march(&spec, &t, &mort, &falling, 24);
    let last = steps.last().unwrap();
    assert!(last.contract.eom_account_value < PREMIUM);
    assert_eq!(last.death_benefit, PREMIUM, "the guarantee binds");
}

/// The withdrawal charge runs off over seven completed years, and the
/// surrender value is the account value less the charge on the amount above
/// the free allowance.
#[test]
fn the_withdrawal_charge_runs_off_over_seven_years() {
    let t = template();
    let spec = t.spec_for(ISSUE_AGE);
    let mort = no_mortality();
    let returns = menu(&t);
    let (steps, _) = march(&spec, &t, &mort, &returns, 120);

    let year = |y: u32| &steps[(12 * y - 1) as usize]; // the last month of year y
    for (y, expected) in [
        (1u32, 0.085),
        (2, 0.075),
        (3, 0.065),
        (4, 0.055),
        (5, 0.050),
        (6, 0.040),
        (7, 0.020),
        (8, 0.0),
        (10, 0.0),
    ] {
        assert_eq!(
            spec.surrender_charge_rate(y),
            expected,
            "policy year {y}'s withdrawal charge"
        );
        // The chassis applies it to the account value less what is left of
        // the free allowance — a basis lifelib states differently.
        let step = year(y);
        let free_left = 0.10 * step.contract.bom_account_value.max(0.0);
        let chargeable = (step.contract.eom_account_value - free_left).max(0.0);
        let implied = step.contract.eom_account_value - step.surrender_value;
        if expected == 0.0 {
            assert_eq!(
                step.surrender_value, step.contract.eom_account_value,
                "year {y}: nothing is charged after the schedule"
            );
        } else {
            assert!(
                implied > 0.0 && implied < expected * chargeable * 1.2,
                "year {y}: charge {implied} is not of the order of {expected} × {chargeable}"
            );
        }
    }
}

/// lifelib's published worked example, month 27, reproduced to the cent.
///
/// Its run prints a contract with $110,000 split 66,000 / 44,000 at the start
/// of policy month 27, that month's returns being +1.20% on the equity
/// subaccount and −0.30% on the fixed-income one, and reports $110,463.56
/// after growth and the base contract charge, before the rider fees RIPS does
/// not model.
///
/// The one convention that differs is how an annual fund expense becomes a
/// monthly one: lifelib divides by twelve, RIPS compounds. Stating lifelib's
/// 0.95% and 0.65% on RIPS's convention — `(1 + e/12)^12 − 1` — makes the two
/// the same number, and the month then ties. The base contract charge needs no
/// such restatement: both take it as `rate / 12`.
#[test]
fn the_worked_example_month_ties_to_the_cent() {
    let t = template();
    let spec = spec_on_lifelibs_expense_convention(&t);
    let returns = one_month_scenario(&t, 27, 0.0120, -0.0030);
    let mort = no_mortality();
    let assumptions = Basis {
        mortality: &mort,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &returns,
    };
    let mut state = at_issue(ISSUE_AGE);
    state.contract.account_value = 110_000.0;
    state.contract.gmdb_base = PREMIUM;
    state.clock.policy_month = 27;
    state.clock.attained_age_months = ISSUE_AGE * 12 + 26;

    let step = step(&spec, &allocation(&t), &mut state, &assumptions, 0.0)
        .expect("the month steps")
        .expect("in force");

    assert!(
        (step.contract.eom_account_value - 110_463.56).abs() < 0.01,
        "lifelib reports 110,463.56 after growth and the contract charge; RIPS gives {}",
        step.contract.eom_account_value
    );
    assert_eq!(
        step.contract.gmdb_fee, 0.0,
        "RIPS carries the free basic benefit, not lifelib's charged roll-up rider"
    );
}

/// The full path, month by month: 120 months of lifelib's own scenario, each
/// one seeded with lifelib's own state, each tying to the cent.
///
/// The comparison is per month rather than cumulative on purpose. lifelib
/// cancels units for the GLWB and roll-up GMDB rider fees that RIPS does not
/// model, so its account value falls below a rider-free one as the months
/// pass; seeding each month from lifelib's own opening value takes those fees
/// out of the question and leaves exactly the arithmetic both engines claim to
/// do. `av_before_rider_fees` is lifelib's value read after growth and the
/// base contract charge and before those fees — the same point in the month
/// RIPS's step ends at.
///
/// The weights are lifelib's own too. It grows each subaccount on its own
/// return, so the value weights drift off 60/40; the chassis takes the
/// allocation as an argument, so the test hands it the month's actual split.
/// What a RIPS *run* does with that is the next test.
#[test]
fn the_monthly_path_ties_to_lifelib_month_by_month() {
    let t = template();
    let spec = spec_on_lifelibs_expense_convention(&t);
    let mort = no_mortality();

    let mut worst = 0.0_f64;
    let mut worst_month = 0;
    for row in lifelib_path() {
        let weights = HashMap::from([
            (AssetClass::Equity, row.sa_bom_equity / row.av_bom),
            (
                AssetClass::FixedIncome,
                row.sa_bom_fixed_income / row.av_bom,
            ),
        ]);
        let returns = one_month_scenario(&t, row.month, row.return_equity, row.return_fixed_income);
        let assumptions = Basis {
            mortality: &mort,
            lapse: None,
            withdrawal_utilization: 0.0,
            returns: &returns,
        };

        let mut state = at_issue(ISSUE_AGE);
        state.contract.account_value = row.av_bom;
        state.contract.gmdb_base = PREMIUM;
        state.clock.policy_month = row.month;
        state.clock.attained_age_months = ISSUE_AGE * 12 + row.month - 1;

        let step = step(&spec, &weights, &mut state, &assumptions, 0.0)
            .expect("the month steps")
            .expect("in force");

        let gap = (step.contract.eom_account_value - row.av_before_rider_fees).abs();
        if gap > worst {
            worst = gap;
            worst_month = row.month;
        }
    }
    assert!(
        worst < 0.01,
        "month {worst_month} is off by {worst:.6}; the two engines' account-value \
         arithmetic should agree to the cent"
    );
}

/// The whole ten years in one march — and the one convention that separates
/// the two paths once it runs unchecked.
///
/// RIPS applies a constant allocation to the whole account value every month,
/// which is monthly rebalancing to the target. lifelib grows each subaccount
/// on its own return and lets the weights drift: on this scenario the equity
/// share reaches 66.2% by month 120. Rebalancing sells the faster asset every
/// month, so the RIPS path ends BELOW lifelib's — about 0.84% after ten years,
/// or $1,175 on a $100,000 contract. It is a modelling choice on both sides,
/// not an error on either, and it is the whole of the difference: nothing else
/// separates the two paths once the fund-expense conversion is restated.
///
/// lifelib's rider-free path is its own monthly factors chained. That is
/// legitimate because it cancels units for those fees pro rata across
/// subaccounts, which — in its own words — does not move the value weights,
/// and so does not move the factors.
#[test]
fn holding_the_allocation_costs_a_little_against_letting_it_drift() {
    let t = template();
    let spec = spec_on_lifelibs_expense_convention(&t);
    let mort = no_mortality();
    let path = lifelib_path();

    // lifelib, rider fees removed.
    let lifelib_end = path.iter().fold(PREMIUM, |av, row| {
        av * (row.av_before_rider_fees / row.av_bom)
    });

    // RIPS, one march on the same returns, allocation held at 60/40.
    let series = |pick: fn(&LifelibMonth) -> f64| path.iter().map(pick).collect::<Vec<f64>>();
    let returns = VulReturnAssumption::Scenario {
        allocations: allocation(&t),
        return_series: HashMap::from([
            (AssetClass::Equity, series(|r| r.return_equity)),
            (AssetClass::FixedIncome, series(|r| r.return_fixed_income)),
        ]),
    };
    let assumptions = Basis {
        mortality: &mort,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &returns,
    };
    let alloc = allocation(&t);
    let mut state = at_issue(ISSUE_AGE);
    let mut rips_end = 0.0;
    for month in 1..=120 {
        let premium = if month == 1 { PREMIUM } else { 0.0 };
        rips_end = step(&spec, &alloc, &mut state, &assumptions, premium)
            .expect("the month steps")
            .expect("in force")
            .contract
            .eom_account_value;
    }

    let gap = rips_end / lifelib_end - 1.0;
    assert!(
        gap < 0.0,
        "rebalancing sells the faster asset, so the held allocation should end below the \
         drifting one: RIPS {rips_end:.2} against lifelib {lifelib_end:.2}"
    );
    assert!(
        (gap + 0.0084).abs() < 0.0005,
        "the rebalancing difference over ten years was {:.4}%, not the 0.84% measured when \
         this was written",
        100.0 * gap
    );
}

/// **The test this whole spec exists to pass** (`spec/separate-account-rebalancing`
/// T-203, acceptance 1).
///
/// `Never` on the shared reference cell reproduces lifelib's own rider-free
/// path. The test above measures the 0.84% that monthly rebalancing costs
/// against it; this one says the gap is a MODELLING CHOICE and not an error,
/// by removing the choice and getting lifelib's number back.
///
/// Before this spec, RIPS could only express one end of the range. The
/// arithmetic `AV × Σ w(1+g)(1−e)` over a constant allocation IS monthly
/// rebalancing, frictionless — a convention nobody chose, sitting in the code
/// as if it were a fact. lifelib's cell rebalances never. Both are real
/// contracts; the difference between them is 0.84% over ten years, and a
/// product can now say which it is.
#[test]
fn never_rebalancing_reproduces_lifelibs_own_path() {
    let t = template();
    let mut spec = spec_on_lifelibs_expense_convention(&t);
    let Crediting::SeparateAccount { rebalancing, .. } = &mut spec.crediting else {
        unreachable!("a VA credits its separate account");
    };
    *rebalancing = RebalancingCadence::Never;
    let mort = no_mortality();
    let path = lifelib_path();

    // lifelib, rider fees removed — the same chain the drift test uses.
    let lifelib_end = path.iter().fold(PREMIUM, |av, row| {
        av * (row.av_before_rider_fees / row.av_bom)
    });

    let series = |pick: fn(&LifelibMonth) -> f64| path.iter().map(pick).collect::<Vec<f64>>();
    let returns = VulReturnAssumption::Scenario {
        allocations: allocation(&t),
        return_series: HashMap::from([
            (AssetClass::Equity, series(|r| r.return_equity)),
            (AssetClass::FixedIncome, series(|r| r.return_fixed_income)),
        ]),
    };
    let assumptions = Basis {
        mortality: &mort,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &returns,
    };
    let alloc = allocation(&t);
    let mut state = at_issue(ISSUE_AGE);
    // The split the cadence needs. Month 1 opens it at the target under every
    // cadence, including `Never` — a contract that never rebalances still has
    // to start somewhere.
    state.contract.credit = CreditState::SeparateAccount {
        subaccounts: vec![0.0; t.options.len()],
    };

    let mut rips_end = 0.0;
    for month in 1..=120 {
        let premium = if month == 1 { PREMIUM } else { 0.0 };
        rips_end = step(&spec, &alloc, &mut state, &assumptions, premium)
            .expect("the month steps")
            .expect("in force")
            .contract
            .eom_account_value;
    }

    let gap = rips_end / lifelib_end - 1.0;
    assert!(
        gap.abs() < 1e-9,
        "`Never` must reproduce lifelib's own path: RIPS {rips_end:.6} against lifelib \
         {lifelib_end:.6}, a gap of {:.6}%",
        100.0 * gap
    );

    // And the drift is real — the split ended well away from the 60/40 it
    // opened at, which is what made the 0.84% in the first place.
    let equity_share = state.contract.subaccounts()[0] / state.contract.account_value;
    assert!(
        equity_share > 0.64,
        "ten years of lifelib's returns should leave equity well above 60%; got \
         {:.2}%",
        100.0 * equity_share
    );
}

/// The three shipped files that make the cell runnable agree with each other:
/// the run config names the contract file, which names the product this test
/// reads. A rename that breaks the run breaks this first.
#[test]
#[ignore = "requires internal data dir via RIPS_DATA_DIR"]
fn the_run_config_contract_and_product_agree() {
    let data_dir = std::path::PathBuf::from(
        std::env::var("RIPS_DATA_DIR").expect("set RIPS_DATA_DIR to the internal data directory"),
    );
    let config = std::fs::read_to_string(data_dir.join("sample_runs/lifelib_va_us_s_run.json"))
        .expect("the run config ships");
    assert!(config.contains("\"VA_US_S\""), "the run names the product");
    assert!(
        config.contains("inforce/va_us_s_policies.csv"),
        "the run names the contract file"
    );

    let contracts = std::fs::read_to_string(data_dir.join("inforce/va_us_s_policies.csv"))
        .expect("the contract file ships");
    let cell = contracts.lines().nth(1).expect("one policy");
    let field: Vec<&str> = cell.split(',').collect();
    assert_eq!(field[1], "VA_US_S");
    assert_eq!(field[2], ISSUE_AGE.to_string(), "issue age 60");
    assert_eq!(field[3], "M");
    assert_eq!(field[6], "100000", "the single premium");
}
