//! The VA family's unit tests (`spec/variable-annuity`, `spec/glwb-rider`,
//! `spec/separate-account-rebalancing`), stepped on the policy-month driver
//! since `spec/va-driver` S-3. The two pins were taken on the old step and
//! fold to the same constants from the family.

use std::collections::HashMap;

use super::*;
use crate::annuity::{
    DeferredAnnuitySpec, FeeFrequency, GlwbSpec, GmdbSpec, MgsvTerms, RebalancingCadence,
    SeparateAccountOption,
};
use crate::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
use crate::fixed::ProjectionAssumptions;
use crate::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable, UnderwritingAdjustments,
};
use crate::policy_month::conventions::{INFORCE_FLOOR, monthly_rate};
use crate::policy_month::{MonthStep, PolicyClock, PolicyMonthState, PremiumTerms, step_month};

/// A policy on the driver.
type State = PolicyMonthState<DeferredAnnuityState>;

/// The basis a test marches on: mortality, lapse, the withdrawal utilization
/// and the returns.
#[derive(Clone, Copy)]
struct Basis<'a> {
    mortality: &'a MortalityAssumptionSet,
    underwriting: Option<&'a UnderwritingAdjustments>,
    lapse: Option<&'a LapseTable>,
    withdrawal_utilization: f64,
    returns: &'a VulReturnAssumption,
}

/// A policy at issue with nothing in the account yet: month 1 receives the
/// consideration.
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

/// One month on the family. The consideration is the annual premium in mode
/// 1, collected in policy year 1 (D-4).
fn step(
    spec: &DeferredAnnuitySpec,
    allocation: &HashMap<AssetClass, f64>,
    state: &mut State,
    a: &Basis<'_>,
    consideration: f64,
) -> ActuarialResult<Option<MonthStep<DeferredAnnuityFlows>>> {
    let family = DeferredAnnuityFamily {
        spec,
        crediting: CreditingTerms::SeparateAccount {
            allocation,
            returns: a.returns,
        },
        withdrawal_utilization: a.withdrawal_utilization,
        annuitization_mortality: Some(a.mortality),
        annuitization_underwriting: a.underwriting,
        valuation_discount_rate: 0.03,
    };
    let basis = ProjectionAssumptions {
        mortality: a.mortality,
        underwriting: a.underwriting,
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

/// The pins' consideration: 100,000 in month 1.
fn premium_in(month: u32) -> f64 {
    if month == 1 { 100_000.0 } else { 0.0 }
}

fn mortality(q: f64) -> MortalityAssumptionSet {
    let rates = vec![q; 66 * 50];
    let table = MortalityTable::new(rates, 20, 85, 50, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

fn lapse(w: f64) -> LapseTable {
    LapseTable::new_simple(
        vec![w; 50],
        LapseMetadata::new(
            "Test_Lapse".into(),
            "Unit Test".into(),
            "1.0".into(),
            LapseBasis::HealthyLife,
        ),
        1,
        50,
    )
    .unwrap()
}

/// The acceptance-test contract: 60/40 Equity / FixedIncome at 8 % /
/// 4.5 % gross, fund expense 65 / 35 bps, M&E 120 bps, admin 15 bps,
/// a 7-6-5-4-3 surrender-charge schedule and a 10 % free allowance.
fn spec(gmdb: Option<GmdbSpec>) -> DeferredAnnuitySpec {
    DeferredAnnuitySpec {
        product_code: "VA_TEST".into(),
        issue_age: 60,
        me_rate: 0.0120,
        admin_rate: 0.0015,
        surrender_charge: vec![0.07, 0.06, 0.05, 0.04, 0.03],
        free_withdrawal_pct: 0.10,
        gmdb,
        glwb: None,
        gmab: None,
        gmmb: None,
        gmib: None,
        crediting: Crediting::SeparateAccount {
            options: menu(),
            rebalancing: RebalancingCadence::default(),
        },
        floor: None,
    }
}

/// The acceptance-test menu.
fn menu() -> Vec<SeparateAccountOption> {
    vec![
        SeparateAccountOption {
            class: AssetClass::Equity,
            expense_annual: 0.0065,
            gross_return_annual: 0.08,
        },
        SeparateAccountOption {
            class: AssetClass::FixedIncome,
            expense_annual: 0.0035,
            gross_return_annual: 0.045,
        },
    ]
}

/// The acceptance-test contract under a rebalancing cadence.
fn with_cadence(rebalancing: RebalancingCadence) -> DeferredAnnuitySpec {
    DeferredAnnuitySpec {
        crediting: Crediting::SeparateAccount {
            options: menu(),
            rebalancing,
        },
        ..spec(None)
    }
}

/// A separate-account spec's options.
fn options_of(s: &DeferredAnnuitySpec) -> &[SeparateAccountOption] {
    match &s.crediting {
        Crediting::SeparateAccount { options, .. } => options,
        Crediting::Declared { .. } | Crediting::IndexLinked(_) => &[],
    }
}

/// A split opened at zero on every option: the subaccount path.
fn open_split(s: &DeferredAnnuitySpec) -> CreditState {
    CreditState::SeparateAccount {
        subaccounts: vec![0.0; options_of(s).len()],
    }
}

fn allocation() -> HashMap<AssetClass, f64> {
    HashMap::from([(AssetClass::Equity, 0.6), (AssetClass::FixedIncome, 0.4)])
}

fn menu_returns() -> VulReturnAssumption {
    VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([(AssetClass::Equity, 0.08), (AssetClass::FixedIncome, 0.045)]),
    }
}

/// The reference cell's rider: 1.25% a year on the base, quarterly, the
/// guaranteed stream from 70, for life from an issue age of 60, on the
/// published GAWA grid.
fn glwb() -> GlwbSpec {
    GlwbSpec {
        fee_rate: 0.0125,
        fee_frequency: FeeFrequency::Quarterly,
        fee_basis: crate::annuity::FeeBasis::BenefitBase,
        growth: crate::annuity::BenefitBaseGrowth::ReturnOfPremium,
        finite_balance: false,
        withdrawal_start_age: 70,
        for_life_min_age: 60,
        gawa_grid: vec![
            (35, 0.0400),
            (60, 0.0400),
            (65, 0.0555),
            (70, 0.0575),
            (75, 0.0595),
            (81, 0.0620),
        ],
    }
}

fn spec_with_glwb() -> DeferredAnnuitySpec {
    DeferredAnnuitySpec {
        glwb: Some(glwb()),
        ..spec(None)
    }
}

/// Acceptance 1, first half: the benefit base opens at the premium, the
/// guaranteed amount is the grid's percentage of it at the attained age of
/// the first withdrawal, and taking exactly that amount reduces the base
/// by it and by no more.
#[test]
fn the_guaranteed_withdrawal_reduces_the_base_dollar_for_dollar() {
    let mort = mortality(0.0);
    let returns = menu_returns();
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        // The rider replaces this: a GLWB policy takes its guarantee.
        withdrawal_utilization: 0.0,
        returns: &returns,
    };
    let s = spec_with_glwb();

    // Issue age 60, so the stream starts in the contract year the attained
    // age reaches 70 — policy month 121.
    let (steps, state) = march(&s, &a, 122);
    assert_eq!(state.contract.gawa_pct, 0.0575, "the age-70 band");
    assert!(
        steps[..120].iter().all(|st| st.contract.withdrawal == 0.0),
        "nothing is taken before the starting age"
    );

    let first = &steps[120];
    assert!(
        first.contract.withdrawal > 0.0,
        "the stream starts at month 121"
    );
    // The base was 100,000 and had nothing taken from it, so the amount is
    // the grid percentage of the premium, and the base falls by exactly it.
    assert!((first.contract.withdrawal - 0.0575 * 100_000.0).abs() < 1e-9);
    assert!((state.contract.gwb - (100_000.0 - 0.0575 * 100_000.0)).abs() < 1e-9);
    // And nothing more comes out in the month after.
    assert_eq!(steps[121].contract.withdrawal, 0.0);
    assert_eq!(
        first.contract.withdrawal_surrender_charge, 0.0,
        "the guarantee is exempt"
    );
}

/// Acceptance 2, the order that decides it. The guaranteed portion reduces
/// the base dollar for dollar FIRST, and the proportional factor for an
/// excess is computed against the contract value AFTER that. Computing it
/// the other way round gives a different base — this test states both and
/// says which one the contract means.
#[test]
fn the_excess_factor_is_taken_after_the_guaranteed_portion() {
    // The algebra, on the numbers the chassis would carry: a contract
    // value of 90,000, a benefit base of 100,000, a year's guarantee of
    // 5,750, and a withdrawal of 20,000.
    let (av, gwb, guarantee, w) = (90_000.0_f64, 100_000.0_f64, 5_750.0_f64, 20_000.0_f64);
    let n = w.min(guarantee);
    let e = w - n;

    // What the contract means (FR-2): CV_pre is net of the guaranteed part.
    let cv_pre = av - n;
    let contract = (gwb - n) * (1.0 - e / cv_pre);

    // The other reading: the factor against the contract value before the
    // guaranteed part comes out.
    let other = (gwb - n) * (1.0 - e / av);

    // 94,250 × (1 − 14,250 / 84,250).
    assert!(
        (contract - 78_308.605_341_246_3).abs() < 1e-6,
        "contract reading = {contract}"
    );
    // 94,250 × (1 − 14,250 / 90,000).
    assert!(
        (other - 79_327.083_333_333_33).abs() < 1e-6,
        "other reading = {other}"
    );
    assert!(
        contract < other,
        "the contract's reading takes MORE off the base: {contract} against {other}"
    );
    assert!(
        (other - contract) > 1_000.0,
        "and the gap is material, not a rounding question: {:.2} on a 100,000 base",
        other - contract
    );
}

/// Acceptance 3: the percentage is fixed at the attained age of the first
/// withdrawal and does not move again.
#[test]
fn the_grid_percentage_is_fixed_at_the_first_withdrawal() {
    let mort = mortality(0.0);
    let returns = menu_returns();
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &returns,
    };

    // One policy starts at 70, the other at 75 — different bands.
    let at = |start: u32| {
        let s = DeferredAnnuitySpec {
            glwb: Some(GlwbSpec {
                withdrawal_start_age: start,
                ..glwb()
            }),
            ..spec(None)
        };
        let months = (start - 60 + 6) * 12;
        let (_, state) = march(&s, &a, months);
        (state.contract.gawa_pct, state.contract.gawa)
    };
    let (pct_70, gawa_70) = at(70);
    let (pct_75, _) = at(75);
    assert_eq!(pct_70, 0.0575);
    assert_eq!(pct_75, 0.0595);

    // Years on, the 70-year-old still carries the age-70 percentage: the
    // grid is read once, not re-read as the life ages into the next band.
    let s = spec_with_glwb();
    let (_, later) = march(&s, &a, 200);
    assert_eq!(
        later.contract.gawa_pct, 0.0575,
        "read once, not re-read at 76"
    );

    // And the AMOUNT is level, not falling. Only an excess withdrawal
    // reduces it (FR-3), and this cell takes exactly its guarantee — the
    // base runs down underneath while the payment stays put, which is
    // what the rider promises and is the reason it can outlive the base.
    assert_eq!(
        later.contract.gawa, gawa_70,
        "the guaranteed amount is guaranteed"
    );
    assert!(
        later.contract.gwb < 100_000.0 - gawa_70,
        "the base runs down"
    );
}

/// Acceptance 4: the fee is the annual rate over the periods in a year, on
/// the benefit base, on the month that opens a period.
#[test]
fn the_rider_fee_is_quarterly_on_the_benefit_base() {
    let mort = mortality(0.0);
    let returns = menu_returns();
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &returns,
    };
    let (steps, _) = march(&spec_with_glwb(), &a, 13);

    // Month 1 opens a quarter: 1.25% / 4 of the base, which is the premium.
    assert!((steps[0].contract.glwb_fee - 0.0125 / 4.0 * 100_000.0).abs() < 1e-9);
    // Months 2 and 3 do not.
    assert_eq!(steps[1].contract.glwb_fee, 0.0);
    assert_eq!(steps[2].contract.glwb_fee, 0.0);
    // Month 4 does.
    assert!(steps[3].contract.glwb_fee > 0.0);
    assert_eq!(steps[4].contract.glwb_fee, 0.0);
    // As does month 13, the next contract year's first.
    assert!(steps[12].contract.glwb_fee > 0.0);

    // And nothing is charged when the rider is not elected.
    let (plain, _) = march(&spec(None), &a, 4);
    assert!(plain.iter().all(|s| s.contract.glwb_fee == 0.0));
}

/// FR-8: a VA with no rider is what it was. The rider's code is reached
/// only through `spec.glwb`, and this is the test that says so.
#[test]
fn a_contract_without_the_rider_is_unchanged() {
    let mort = mortality(0.0);
    let returns = menu_returns();
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 1.0,
        returns: &returns,
    };
    let (steps, state) = march(&spec(None), &a, 24);
    assert_eq!(state.contract.gwb, 0.0);
    assert_eq!(state.contract.gawa, 0.0);
    assert!(!state.contract.has_withdrawn);
    assert!(steps.iter().all(|s| s.contract.glwb_fee == 0.0));
    // The utilization driver still works: 10% of the account value in the
    // first month of each year.
    assert!(steps[0].contract.withdrawal > 0.0);
}

/// Acceptance 5: the account runs out, the contract does NOT, and the
/// insurer pays the guaranteed amount for life — past the point the
/// benefit base would have run out.
#[test]
fn a_depleted_contract_stays_on_the_books_and_is_paid_for_life() {
    let mort = mortality(0.0);
    // A falling market, so the account empties inside the horizon.
    let falling = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([
            (AssetClass::Equity, -0.25),
            (AssetClass::FixedIncome, -0.15),
        ]),
    };
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &falling,
    };
    // Withdrawals from issue, so the stream is running as the account
    // falls; issue age 60 is at the For Life threshold.
    let s = DeferredAnnuitySpec {
        glwb: Some(GlwbSpec {
            withdrawal_start_age: 60,
            ..glwb()
        }),
        ..spec(None)
    };

    let (steps, state) = march(&s, &a, 360);
    assert!(state.contract.depleted, "the account should have emptied");
    assert!(
        (state.inforce >= INFORCE_FLOOR),
        "and the contract stays on the books"
    );
    assert_eq!(state.contract.account_value, 0.0);

    // The stream: one payment at the first month of each contract year
    // after depletion, at the guaranteed amount, and it does not stop.
    let paid: Vec<(u32, f64)> = steps
        .iter()
        .filter(|st| st.contract.glwb_payment > 0.0)
        .map(|st| (st.policy_month, st.contract.glwb_payment))
        .collect();
    assert!(paid.len() >= 5, "payments: {}", paid.len());
    for (m, amount) in &paid {
        assert!(
            (m - 1).is_multiple_of(12),
            "paid in month {m}, not a year start"
        );
        assert!(
            (amount - 0.04 * 100_000.0).abs() < 1e-9,
            "month {m} paid {amount}, not the age-60 guarantee"
        );
    }
    assert_eq!(
        steps.last().unwrap().death_benefit,
        0.0,
        "a depleted contract's death benefit is zero"
    );
    // For life means for life. The payments do NOT run the base down —
    // only the pre-depletion withdrawals did, dollar for dollar — so the
    // base is exactly the premium less what was withdrawn while there was
    // still an account to withdraw from. The stream is the insurer's
    // money from then on, and is not limited by what is left of the base.
    // In force holds at 1 here (no mortality, no lapse), so the step's
    // expected amounts are the per-unit ones. The final withdrawal was
    // capped at what the account still held, which is why this is the sum
    // and not a count times the guarantee.
    let withdrawn: f64 = steps.iter().map(|st| st.contract.withdrawal).sum();
    assert!(
        (state.contract.gwb - (100_000.0 - withdrawn)).abs() < 1e-9,
        "the base fell by the {withdrawn} withdrawn and by nothing else: {}",
        state.contract.gwb
    );
    let last_paid_month = paid.last().unwrap().0;
    assert!(
        last_paid_month > 200,
        "the stream is still running at {last_paid_month}, past what the base would fund"
    );
    // And it has already paid out more than the base ever held.
    let paid_total: f64 = paid.iter().map(|(_, a)| a).sum();
    assert!(
        paid_total > state.contract.gwb,
        "paid {paid_total} against a base of {}",
        state.contract.gwb
    );
}

/// Acceptance 6: without the For Life Guarantee the stream stops when the
/// benefit base is exhausted, the last payment truncated to what remains,
/// and the contract then leaves the books.
#[test]
fn without_for_life_the_stream_stops_when_the_base_is_spent() {
    let mort = mortality(0.0);
    let falling = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([
            (AssetClass::Equity, -0.25),
            (AssetClass::FixedIncome, -0.15),
        ]),
    };
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &falling,
    };
    // Issue age 60 against a For Life threshold of 61: not eligible.
    let s = DeferredAnnuitySpec {
        glwb: Some(GlwbSpec {
            withdrawal_start_age: 60,
            for_life_min_age: 61,
            ..glwb()
        }),
        ..spec(None)
    };
    let mut state = at_issue(s.issue_age);
    let mut payments = Vec::new();
    let mut months_alive = 0;
    for m in 1..=600 {
        let premium = if m == 1 { 100_000.0 } else { 0.0 };
        match step(&s, &allocation(), &mut state, &a, premium).unwrap() {
            Some(step) => {
                months_alive = m;
                if step.contract.glwb_payment > 0.0 {
                    payments.push(step.contract.glwb_payment);
                }
            }
            None => break,
        }
    }

    assert!(state.contract.depleted);
    assert!(!payments.is_empty(), "the stream ran");
    let guarantee = 0.04 * 100_000.0;
    // Every payment but the last is the full guaranteed amount.
    for p in &payments[..payments.len() - 1] {
        assert!((p - guarantee).abs() < 1e-9, "a full payment: {p}");
    }
    // The last is truncated to the remaining base, and the base is spent.
    let last = payments.last().unwrap();
    assert!(*last <= guarantee + 1e-9);
    assert!(
        state.contract.gwb <= 1e-9,
        "the base is exhausted: {}",
        state.contract.gwb
    );
    // And then the contract leaves the books — which the For Life cell
    // above never does.
    assert!(
        state.inforce < INFORCE_FLOOR,
        "off the books after the last payment"
    );
    assert!(months_alive < 600, "it terminated inside the horizon");
}

/// The hand factor of acceptance test 1.
fn hand_month_factor() -> f64 {
    let e_eq = (1.0065_f64).powf(1.0 / 12.0) - 1.0;
    let e_fi = (1.0035_f64).powf(1.0 / 12.0) - 1.0;
    let eq = 0.6 * (1.08_f64).powf(1.0 / 12.0) * (1.0 - e_eq);
    let fi = 0.4 * (1.045_f64).powf(1.0 / 12.0) * (1.0 - e_fi);
    (eq + fi) * (1.0 - 0.0135 / 12.0)
}

/// March `months` months; premium 100,000 on month 1.
fn march(
    spec: &DeferredAnnuitySpec,
    assumptions: &Basis<'_>,
    months: u32,
) -> (Vec<MonthStep<DeferredAnnuityFlows>>, State) {
    let mut state = at_issue(spec.issue_age);
    let mut steps = Vec::new();
    for m in 1..=months {
        let premium = if m == 1 { 100_000.0 } else { 0.0 };
        let step = step(spec, &allocation(), &mut state, assumptions, premium)
            .unwrap()
            .expect("in force");
        steps.push(step);
    }
    (steps, state)
}

// ── policy-month-driver T-302: the VA march, pinned ──────────

/// FNV-1a over the bits of every field of every step. Hand-rolled
/// because `DefaultHasher` is not guaranteed stable across Rust releases.
fn fold_bits(h: &mut u64, bits: u64) {
    for byte in bits.to_le_bytes() {
        *h ^= byte as u64;
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

/// Three contracts marched 360 months with mortality, lapse and
/// withdrawals all active — without a GMDB, with one, and with a GLWB in a
/// falling market that depletes the account — every field of every step
/// folded into one hash. Taken on the VA's own conventions before it
/// imported the driver's (`spec/policy-month-driver` T-302); the constant
/// must not move.
#[test]
fn va_march_is_pinned() {
    let mort = mortality(0.012);
    let lapse = lapse(0.05);
    let returns = menu_returns();
    let falling = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([
            (AssetClass::Equity, -0.25),
            (AssetClass::FixedIncome, -0.15),
        ]),
    };
    let depleting = DeferredAnnuitySpec {
        glwb: Some(GlwbSpec {
            withdrawal_start_age: 60,
            ..glwb()
        }),
        ..spec(None)
    };
    let cells: [(DeferredAnnuitySpec, &VulReturnAssumption, Option<u32>); 3] = [
        (spec(None), &returns, None),
        (spec(Some(GmdbSpec::rop(0.0040))), &returns, Some(2018)),
        (depleting, &falling, None),
    ];

    // Taken on the old step; folded from the family since `spec/va-driver`
    // S-3, with the same fields in the same order.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut months = 0;
    let mut depleted = 0;
    for (s, r, issue_year) in &cells {
        let a = Basis {
            mortality: &mort,
            underwriting: None,
            lapse: Some(&lapse),
            withdrawal_utilization: 0.5,
            returns: r,
        };
        let mut state = at_issue(s.issue_age);
        state.clock.issue_year = *issue_year;
        for m in 1..=360u32 {
            let Some(step) = step(s, &allocation(), &mut state, &a, premium_in(m)).unwrap() else {
                break;
            };
            fold_va_step(&mut h, &step);
            months += 1;
        }
        fold_bits(&mut h, state.inforce.to_bits());
        depleted += state.contract.depleted as u32;
    }
    println!("va_march_is_pinned: {months} months, hash {h:#018x}");
    assert_eq!(months, 1080, "every contract stays on the books");
    assert_eq!(depleted, 1, "the GLWB contract empties its account");
    assert_eq!(h, 0xe70a_33c3_9d97_f273);
}

/// Every value of one step, in the old pin's order, folded into `h`.
fn fold_va_step(h: &mut u64, step: &MonthStep<DeferredAnnuityFlows>) {
    let va = &step.contract;
    fold_bits(h, step.policy_month as u64);
    for v in [
        step.bom_inforce,
        va.bom_account_value,
        step.premium,
        va.withdrawal,
        va.withdrawal_surrender_charge,
        va.fund_growth,
        va.contract_charges,
        va.gmdb_fee,
        va.glwb_fee,
        va.glwb_payment,
        step.death_benefit,
        step.death_claims,
        step.surrender_value,
        step.surrender_benefits,
        va.surrender_charge_income,
        va.eom_account_value,
        step.eom_inforce,
        step.mortality_rate,
        step.lapse_rate,
    ] {
        fold_bits(h, v.to_bits());
    }
}

/// The paths `va_march_is_pinned` does not reach (`spec/va-driver` T-102,
/// REQ-103, R-1), pinned on the old step before the VA moves onto the
/// policy-month driver. Three contracts marched 360 months with mortality,
/// lapse and withdrawals active:
/// - quarterly rebalancing on the subaccount path (the split drifts
///   between resets);
/// - a scenario return path that varies by month, with a GMDB;
/// - a GMDB and a GLWB together, withdrawing from 65.
///
/// The subaccounts are folded too, so a move in the split shows even
/// where its sum does not.
#[test]
fn va_paths_are_pinned() {
    let mort = mortality(0.012);
    let lapse = lapse(0.05);
    let menu = menu_returns();
    let path = VulReturnAssumption::Scenario {
        allocations: allocation(),
        return_series: HashMap::from([
            (
                AssetClass::Equity,
                (0..360)
                    .map(|m| 0.012 * ((m as f64) * 0.37).sin())
                    .collect(),
            ),
            (
                AssetClass::FixedIncome,
                (0..360)
                    .map(|m| 0.003 + 0.001 * ((m as f64) * 0.11).cos())
                    .collect(),
            ),
        ]),
    };
    let quarterly = with_cadence(RebalancingCadence::Quarterly);
    let both = DeferredAnnuitySpec {
        glwb: Some(GlwbSpec {
            withdrawal_start_age: 65,
            ..glwb()
        }),
        ..spec(Some(GmdbSpec::rop(0.0030)))
    };
    let cells: [(DeferredAnnuitySpec, &VulReturnAssumption, bool); 3] = [
        (quarterly, &menu, true),
        (spec(Some(GmdbSpec::rop(0.0040))), &path, false),
        (both, &menu, false),
    ];
    // Taken on the old step; folded from the family since S-3.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut months = 0;
    for (s, r, split) in &cells {
        let a = Basis {
            mortality: &mort,
            underwriting: None,
            lapse: Some(&lapse),
            withdrawal_utilization: 0.5,
            returns: r,
        };
        let mut state = at_issue(s.issue_age);
        if *split {
            state.contract.credit = open_split(s);
        }
        for m in 1..=360u32 {
            let Some(step) = step(s, &allocation(), &mut state, &a, premium_in(m)).unwrap() else {
                break;
            };
            fold_va_step(&mut h, &step);
            for v in state.contract.subaccounts() {
                fold_bits(&mut h, v.to_bits());
            }
            months += 1;
        }
        fold_bits(&mut h, state.inforce.to_bits());
        // The rebalanced cell really ran the subaccount path.
        assert_eq!(*split, !state.contract.subaccounts().is_empty());
    }
    println!("va_paths_are_pinned: {months} months, hash {h:#018x}");
    assert_eq!(months, 1080, "every contract stays on the books");
    assert_eq!(h, 0x3e34_7de6_7b49_d1f8);
}

// ── separate-account-rebalancing PR-1 ───────────────────────

/// March the same cell twice: once blended, once per-subaccount with a
/// reset every month. Rebalancing monthly IS the blended arithmetic, so
/// the two must agree — and this is what makes D-2's claim checkable
/// rather than asserted.
///
/// **Why 1e-9 relative and not zero.** `Σ sa_i (1+g_i)(1−e_i)` and
/// `AV × Σ w_i (1+g_i)(1−e_i)` are the same number in exact arithmetic
/// and not in floating point: the first multiplies then sums, the second
/// sums then multiplies, and the roundings land differently. That is
/// precisely why `Monthly` DISPATCHES to the blended path instead of
/// being a special case of the general one (D-2) — keeping byte identity
/// a property of the dispatch rather than a hope about the last few ulps.
/// This test measures the gap so the claim is a number, not a belief.
#[test]
fn monthly_rebalancing_is_the_blended_arithmetic() {
    let mort = mortality(0.0);
    let returns = menu_returns();
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &returns,
    };
    let s = spec(None);

    let mut blended = at_issue(s.issue_age);
    let mut split = at_issue(s.issue_age);
    // Non-empty is what selects the general path. Two options on this
    // product's menu, in `spec.options` order.
    split.contract.credit = open_split(&s);

    let mut worst_rel = 0.0_f64;
    for m in 1..=240 {
        let premium = if m == 1 { 100_000.0 } else { 0.0 };
        step(&s, &allocation(), &mut blended, &a, premium)
            .unwrap()
            .expect("in force");
        step(&s, &allocation(), &mut split, &a, premium)
            .unwrap()
            .expect("in force");
        let rel = (split.contract.account_value - blended.contract.account_value).abs()
            / blended.contract.account_value.max(1.0);
        worst_rel = worst_rel.max(rel);
    }

    assert!(
        worst_rel < 1e-9,
        "monthly rebalancing must reproduce the blended path; worst relative \
             gap over 240 months was {worst_rel:e}"
    );
    // And the split really was carried — a test that silently ran the
    // blended path twice would pass the assertion above.
    assert_eq!(split.contract.subaccounts().len(), options_of(&s).len());
    assert!(split.contract.subaccounts().iter().all(|v| *v > 0.0));
}

/// The invariant D-3 rests on: a non-empty split sums to the account
/// value, every month. Everything outside the chassis reads
/// `account_value`, so a split that stopped summing to it would be a
/// second, disagreeing account value that nothing else could see.
///
/// Marched with `Never`, so the weights drift — the case where the two
/// could come apart.
#[test]
fn the_split_sums_to_the_account_value_every_month() {
    let mort = mortality(0.0);
    let returns = menu_returns();
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &returns,
    };
    let s = with_cadence(RebalancingCadence::Never);
    let mut state = at_issue(s.issue_age);
    state.contract.credit = open_split(&s);

    for m in 1..=240 {
        let premium = if m == 1 { 100_000.0 } else { 0.0 };
        step(&s, &allocation(), &mut state, &a, premium)
            .unwrap()
            .expect("in force");
        let sum: f64 = state.contract.subaccounts().iter().sum();
        assert!(
            (sum - state.contract.account_value).abs() < 1e-6,
            "month {m}: split sums to {sum}, account value is {}",
            state.contract.account_value
        );
    }
}

/// `Never` drifts and `Monthly` does not, on the same cell — which is the
/// whole point of the spec, and the direction is the one the lifelib
/// comparison measured: rebalancing sells whatever grew fastest, so the
/// rebalanced path ends LOWER when equity outruns fixed income.
#[test]
fn never_drifts_toward_the_faster_asset_and_ends_higher() {
    let mort = mortality(0.0);
    let returns = menu_returns(); // equity 8 %, fixed income 4.5 %
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &returns,
    };
    let never = with_cadence(RebalancingCadence::Never);

    let mut drifting = at_issue(never.issue_age);
    drifting.contract.credit = open_split(&never);
    let mut rebalanced = at_issue(never.issue_age);

    let monthly = spec(None);
    for m in 1..=120 {
        let premium = if m == 1 { 100_000.0 } else { 0.0 };
        step(&never, &allocation(), &mut drifting, &a, premium)
            .unwrap()
            .expect("in force");
        step(&monthly, &allocation(), &mut rebalanced, &a, premium)
            .unwrap()
            .expect("in force");
    }

    // The equity share has drifted UP from 60 % — it grew faster.
    let equity_share = drifting.contract.subaccounts()[0] / drifting.contract.account_value;
    assert!(
        equity_share > 0.60,
        "equity should drift above its 60 % target; got {equity_share:.4}"
    );
    // And the drifting contract ends higher, because rebalancing sells the
    // faster asset every month.
    assert!(
        drifting.contract.account_value > rebalanced.contract.account_value,
        "drifting {} should exceed rebalanced {}",
        drifting.contract.account_value,
        rebalanced.contract.account_value
    );
}

/// Acceptance 3 (T-204): over ten years on a scenario where one class
/// outgrows another, `Never > Annual > Quarterly > Monthly`.
///
/// The ordering is not a coincidence to be pinned, it is the mechanism:
/// rebalancing SELLS whatever grew fastest, so the more often a contract
/// rebalances the less of the faster asset it holds. Each cadence is a
/// point on that line, and a cadence that stopped sitting on it would mean
/// the reset was firing on the wrong months.
#[test]
fn the_four_cadences_order_by_how_often_they_sell_the_winner() {
    use RebalancingCadence as C;
    let mort = mortality(0.0);
    let returns = menu_returns(); // equity 8 %, fixed income 4.5 %
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &returns,
    };

    let march_under = |cadence: C| -> f64 {
        let s = with_cadence(cadence);
        let mut st = at_issue(s.issue_age);
        // `Monthly` runs the blended path and allocates nothing; the other
        // three carry a split.
        if cadence != C::Monthly {
            st.contract.credit = open_split(&s);
        }
        for m in 1..=120 {
            let premium = if m == 1 { 100_000.0 } else { 0.0 };
            step(&s, &allocation(), &mut st, &a, premium)
                .unwrap()
                .expect("in force");
        }
        // Each sums to its own subaccounts where it has them.
        if cadence != C::Monthly {
            assert!(
                (st.contract.subaccounts().iter().sum::<f64>() - st.contract.account_value).abs()
                    < 1e-6,
                "{cadence:?}: the split must sum to the account value"
            );
        }
        st.contract.account_value
    };

    let never = march_under(C::Never);
    let annual = march_under(C::Annual);
    let quarterly = march_under(C::Quarterly);
    let monthly = march_under(C::Monthly);

    assert!(
        never > annual && annual > quarterly && quarterly > monthly,
        "expected Never > Annual > Quarterly > Monthly, got \
             {never:.2} / {annual:.2} / {quarterly:.2} / {monthly:.2}"
    );
}

/// Acceptance 4 (T-202): the reset lands on the months D-4's table names
/// and on no others — observed through the SPLIT, not asserted on
/// `falls_due` again.
///
/// `falls_due` having the right answer and the reset firing on it are two
/// claims, and only the second is the one a contract cares about.
#[test]
fn the_reset_fires_on_the_cadence_months_and_no_others() {
    use RebalancingCadence as C;
    let mort = mortality(0.0);
    let returns = menu_returns();
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &returns,
    };

    // A month where the split was reset opens ON TARGET, so after that
    // month's growth its equity share is exactly what one month of growth
    // from 60/40 produces. A month with no reset opens further adrift, so
    // its share is strictly higher. Collect the months whose share falls
    // back to the once-from-target value.
    let reset_months = |cadence: C| -> Vec<u32> {
        let s = with_cadence(cadence);
        let mut st = at_issue(s.issue_age);
        st.contract.credit = open_split(&s);
        let mut shares = Vec::new();
        for m in 1..=40 {
            let premium = if m == 1 { 100_000.0 } else { 0.0 };
            step(&s, &allocation(), &mut st, &a, premium)
                .unwrap()
                .expect("in force");
            shares.push((m, st.contract.subaccounts()[0] / st.contract.account_value));
        }
        // The share one month after a reset, taken from month 1, which is
        // a reset under every cadence.
        let after_reset = shares[0].1;
        shares
            .into_iter()
            .filter(|(_, sh)| (sh - after_reset).abs() < 1e-12)
            .map(|(m, _)| m)
            .collect()
    };

    assert_eq!(
        reset_months(C::Annual),
        vec![1, 13, 25, 37],
        "Annual resets on the contract anniversary"
    );
    assert_eq!(
        reset_months(C::Quarterly),
        vec![1, 4, 7, 10, 13, 16, 19, 22, 25, 28, 31, 34, 37, 40],
        "Quarterly resets on the CONTRACT quarter (OQ-B)"
    );
    assert_eq!(
        reset_months(C::Never),
        vec![1],
        "Never resets only to open the split"
    );
}

/// `falls_due` on the four cadences (D-4's table). Month 1 is due under
/// EVERY cadence including `Never` — that is the opening split being
/// established, not a rebalance.
#[test]
fn falls_due_matches_the_cadence_table() {
    use RebalancingCadence as C;
    for m in 1..=25 {
        assert!(C::Monthly.falls_due(m), "monthly is due every month");
    }
    assert_eq!(
        (1..=25)
            .filter(|m| C::Quarterly.falls_due(*m))
            .collect::<Vec<_>>(),
        vec![1, 4, 7, 10, 13, 16, 19, 22, 25],
        "the CONTRACT quarter, from issue (OQ-B)"
    );
    assert_eq!(
        (1..=25)
            .filter(|m| C::Annual.falls_due(*m))
            .collect::<Vec<_>>(),
        vec![1, 13, 25],
        "the contract anniversary"
    );
    assert_eq!(
        (1..=25)
            .filter(|m| C::Never.falls_due(*m))
            .collect::<Vec<_>>(),
        vec![1],
        "only the opening split"
    );
}

// ── Acceptance 1: the hand march ─────────────────────────────────
#[test]
fn hand_march_no_decrements() {
    let mort = mortality(0.0);
    let returns = menu_returns();
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &returns,
    };
    let (steps, state) = march(&spec(None), &a, 12);
    let f = hand_month_factor();
    assert!((steps[0].contract.eom_account_value - 100_000.0 * f).abs() < 1e-9);
    assert!((state.contract.account_value - 100_000.0 * f.powi(12)).abs() < 1e-6);
    assert_eq!(steps[0].premium, 100_000.0);
    assert_eq!(steps[1].premium, 0.0);
    // The month's growth and charges reconcile to the change in value.
    let s = &steps[0];
    assert!(
        (100_000.0 + s.contract.fund_growth
            - s.contract.contract_charges
            - s.contract.eom_account_value)
            .abs()
            < 1e-9
    );
    assert_eq!(s.contract.gmdb_fee, 0.0);
    assert_eq!(
        s.death_benefit, s.contract.eom_account_value,
        "GMDB off: DB = AV"
    );
    assert_eq!(state.inforce, 1.0);
}

/// DEC-3: the VA factor `(1 + g)(1 − e)` is not the VUL path's net rate
/// `(1 + g)/(1 + e)`; they differ at second order, and the chassis uses
/// exactly the former.
#[test]
fn growth_convention_differs_from_the_vul_net_rate_at_second_order() {
    let g = (1.08_f64).powf(1.0 / 12.0) - 1.0;
    let e = (1.0065_f64).powf(1.0 / 12.0) - 1.0;
    let va = (1.0 + g) * (1.0 - e) - 1.0;
    let vul = (1.0 + g) / (1.0 + e) - 1.0;
    assert!(
        (va - vul).abs() > 1e-12 && (va - vul).abs() < 1e-6,
        "{va} vs {vul}"
    );
    let single = HashMap::from([(AssetClass::Equity, 1.0)]);
    let returns = VulReturnAssumption::Deterministic {
        allocations: single.clone(),
        returns: HashMap::from([(AssetClass::Equity, 0.08)]),
    };
    let f = fund_factor(options_of(&spec(None)), &single, &returns, 1).unwrap();
    assert!((f - (1.0 + va)).abs() < 1e-15);
}

// ── Acceptance 2: a scenario path ────────────────────────────────
#[test]
fn scenario_path_replaces_the_menu_return() {
    let mort = mortality(0.0);
    let path = VulReturnAssumption::Scenario {
        allocations: allocation(),
        return_series: HashMap::from([
            (AssetClass::Equity, vec![0.01; 24]),
            (AssetClass::FixedIncome, vec![0.002; 24]),
        ]),
    };
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &path,
    };
    let (steps, _) = march(&spec(None), &a, 12);
    let eq = 0.6 * 1.01 * (2.0 - (1.0065_f64).powf(1.0 / 12.0));
    let fi = 0.4 * 1.002 * (2.0 - (1.0035_f64).powf(1.0 / 12.0));
    let f = (eq + fi) * (1.0 - 0.0135 / 12.0);
    assert!((steps[0].contract.eom_account_value - 100_000.0 * f).abs() < 1e-9);
    assert!(
        (f - hand_month_factor()).abs() > 1e-6,
        "differs from the menu"
    );
}

// ── Acceptance 3: the GMDB ───────────────────────────────────────
#[test]
fn gmdb_fee_base_and_death_benefit() {
    let mort = mortality(0.0);
    let returns = menu_returns();
    // A falling market so the base binds.
    let falling = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([
            (AssetClass::Equity, -0.30),
            (AssetClass::FixedIncome, -0.10),
        ]),
    };
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &falling,
    };
    let s = spec(Some(GmdbSpec::rop(0.0040)));
    let (steps, state) = march(&s, &a, 3);
    let first = &steps[0];
    assert!((first.contract.gmdb_fee - 0.0040 / 12.0 * 100_000.0).abs() < 1e-9);
    assert_eq!(
        state.contract.gmdb_base, 100_000.0,
        "no withdrawals: the base holds"
    );
    assert_eq!(first.death_benefit, 100_000.0, "AV fell: the base binds");
    assert!(first.contract.eom_account_value < 100_000.0);

    // A 10 % withdrawal shrinks the base by 10 %.
    let a2 = Basis {
        withdrawal_utilization: 1.0,
        returns: &returns,
        ..a
    };
    let (steps, state) = march(&s, &a2, 1);
    assert!((steps[0].contract.withdrawal - 10_000.0).abs() < 1e-9);
    assert!((state.contract.gmdb_base - 90_000.0).abs() < 1e-9);
    assert_eq!(steps[0].contract.withdrawal_surrender_charge, 0.0);
}

// ── Acceptance 4: withdrawal, excess, full-surrender basis ────────
#[test]
fn withdrawal_free_excess_and_surrender_basis() {
    let mort = mortality(0.0);
    let returns = menu_returns();
    let s = spec(None);
    // Utilization 1.5: 15,000 requested, 10,000 free, 7 % on the excess.
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 1.5,
        returns: &returns,
    };
    let mut state = at_issue(60);
    let m1 = step(&s, &allocation(), &mut state, &a, 100_000.0)
        .unwrap()
        .unwrap();
    assert!((m1.contract.withdrawal - 15_000.0).abs() < 1e-9);
    assert!((m1.contract.withdrawal_surrender_charge - 0.07 * 5_000.0).abs() < 1e-9);
    assert_eq!(state.contract.free_wd_remaining, 0.0);
    // Month 1's full-surrender basis: nothing free left, so 7 % of AV.
    assert!((m1.surrender_value - m1.contract.eom_account_value * 0.93).abs() < 1e-9);
    // Month 2: allowance exhausted, no withdrawal.
    let m2 = step(&s, &allocation(), &mut state, &a, 0.0)
        .unwrap()
        .unwrap();
    assert_eq!(m2.contract.withdrawal, 0.0);
    // Month 13: the base resets to the account value and 10 % is free again.
    for _ in 3..=12 {
        step(&s, &allocation(), &mut state, &a, 0.0).unwrap();
    }
    let av_at_anniversary = state.contract.account_value;
    let m13 = step(&s, &allocation(), &mut state, &a, 0.0)
        .unwrap()
        .unwrap();
    assert!((state.contract.free_wd_base - av_at_anniversary).abs() < 1e-9);
    assert!((m13.contract.withdrawal - 0.15 * av_at_anniversary).abs() < 1e-9);
    assert!(
        (m13.contract.withdrawal_surrender_charge - 0.06 * 0.05 * av_at_anniversary).abs() < 1e-9
    );

    // Utilization 1 with a 10 % allowance: free, no charge; a full
    // surrender in month 6 charges sc(1) on AV − remaining (= 0 here).
    let a1 = Basis {
        withdrawal_utilization: 1.0,
        ..a
    };
    let (steps, _) = march(&s, &a1, 6);
    assert!((steps[0].contract.withdrawal - 10_000.0).abs() < 1e-9);
    assert_eq!(steps[0].contract.withdrawal_surrender_charge, 0.0);
    let m6 = &steps[5];
    assert!((m6.surrender_value - 0.93 * m6.contract.eom_account_value).abs() < 1e-9);
    // With half the allowance unused, the basis is AV − remaining.
    let a_half = Basis {
        withdrawal_utilization: 0.5,
        ..a
    };
    let (steps, state) = march(&s, &a_half, 1);
    let remaining = state.contract.free_wd_remaining;
    assert!((remaining - 5_000.0).abs() < 1e-9);
    let m1 = &steps[0];
    assert!(
        (m1.surrender_value
            - (m1.contract.eom_account_value - 0.07 * (m1.contract.eom_account_value - remaining)))
            .abs()
            < 1e-9
    );
}

// ── Acceptance 5: decrements ─────────────────────────────────────
#[test]
fn decrements_are_expected_amounts_deaths_first() {
    let mort = mortality(0.012);
    let lap = lapse(0.05);
    let returns = menu_returns();
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: Some(&lap),
        withdrawal_utilization: 0.0,
        returns: &returns,
    };
    let (steps, _) = march(&spec(None), &a, 2);
    let q_m = monthly_rate(0.012);
    let w_m = monthly_rate(0.05);
    let s1 = &steps[0];
    assert!((s1.mortality_rate - q_m).abs() < 1e-15);
    assert!((s1.lapse_rate - w_m).abs() < 1e-15);
    assert!((s1.death_claims - q_m * s1.death_benefit).abs() < 1e-9);
    assert!((s1.surrender_benefits - (1.0 - q_m) * w_m * s1.surrender_value).abs() < 1e-9);
    // The untouched 10 % allowance is not chargeable on a full surrender.
    let chargeable = s1.contract.eom_account_value - 10_000.0;
    assert!(
        (s1.contract.surrender_charge_income - (1.0 - q_m) * w_m * 0.07 * chargeable).abs() < 1e-9
    );
    assert!(
        (s1.surrender_value - (s1.contract.eom_account_value - 0.07 * chargeable)).abs() < 1e-9
    );
    assert!((s1.eom_inforce - (1.0 - q_m) * (1.0 - w_m)).abs() < 1e-15);
    // Month 2's flows are on month 1's survivors.
    let s2 = &steps[1];
    assert!((s2.bom_inforce - s1.eom_inforce).abs() < 1e-15);
    assert!((s2.death_claims - s2.bom_inforce * q_m * s2.death_benefit).abs() < 1e-9);
}

// ── DEC-7 and FR-1 refusals ──────────────────────────────────────
#[test]
fn policy_leaves_the_books_when_exhausted_or_decremented_out() {
    let mort = mortality(0.0);
    let wipeout = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([(AssetClass::Equity, -1.0), (AssetClass::FixedIncome, -1.0)]),
    };
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &wipeout,
    };
    let s = spec(None);
    let mut state = at_issue(60);
    let m1 = step(&s, &allocation(), &mut state, &a, 100_000.0)
        .unwrap()
        .unwrap();
    assert_eq!(m1.contract.eom_account_value, 0.0);
    assert_eq!(state.inforce, 0.0, "nothing left, no guarantee owed");
    assert!(
        step(&s, &allocation(), &mut state, &a, 0.0)
            .unwrap()
            .is_none()
    );

    // With the GMDB elected the guarantee keeps the policy on the books.
    let g = spec(Some(GmdbSpec::rop(0.0)));
    let mut state = at_issue(60);
    let m1 = step(&g, &allocation(), &mut state, &a, 100_000.0)
        .unwrap()
        .unwrap();
    assert_eq!(m1.death_benefit, 100_000.0);
    assert_eq!(state.inforce, 1.0);

    // A dead cohort retires.
    let dead = mortality(1.0);
    let a_dead = Basis {
        mortality: &dead,
        returns: &menu_returns(),
        ..a
    };
    let mut state = at_issue(60);
    step(&s, &allocation(), &mut state, &a_dead, 100_000.0)
        .unwrap()
        .unwrap();
    assert_eq!(state.inforce, 0.0);
}

#[test]
fn refusals() {
    let mort = mortality(0.0);
    let returns = menu_returns();
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &returns,
    };
    let mut bad = spec(None);
    bad.free_withdrawal_pct = 1.5;
    let mut state = at_issue(60);
    assert!(step(&bad, &allocation(), &mut state, &a, 1.0).is_err());
    let mut bad = spec(None);
    bad.surrender_charge = vec![0.07, 1.2];
    assert!(bad.validate().is_err());
    let mut bad = spec(None);
    bad.crediting = Crediting::SeparateAccount {
        options: Vec::new(),
        rebalancing: RebalancingCadence::default(),
    };
    assert!(bad.validate().is_err());
    let off_menu = HashMap::from([(AssetClass::RealEstate, 1.0)]);
    assert!(spec(None).validate_allocation(&off_menu).is_err());
    let short = HashMap::from([(AssetClass::Equity, 0.5)]);
    assert!(spec(None).validate_allocation(&short).is_err());
    assert_eq!(
        spec(None).surrender_charge_rate(6),
        0.0,
        "beyond the schedule"
    );
    assert_eq!(spec(None).surrender_charge_rate(1), 0.07);
}

// ── spec/fixed-annuity: the fixed annuity's month ────────────────────────

/// The reference cell: lifelib `MYGA_US_S` point 1 as JIPF declares it, less
/// its MVA and renewal extras. Issue age 60, a 5-year guarantee at 4.45%,
/// GMIR 0.25%, nonforfeiture rate 2.80%, 9/8/7/6/5% charges, 10% free.
fn myga() -> DeferredAnnuitySpec {
    DeferredAnnuitySpec {
        product_code: "MYGA_US_S".into(),
        issue_age: 60,
        me_rate: 0.0,
        admin_rate: 0.0,
        surrender_charge: vec![0.09, 0.08, 0.07, 0.06, 0.05],
        free_withdrawal_pct: 0.10,
        gmdb: None,
        glwb: None,
        gmab: None,
        gmmb: None,
        gmib: None,
        crediting: Crediting::Declared {
            declared_rate: 0.0445,
            gmir: 0.0025,
            guarantee_years: 5,
        },
        floor: Some(MgsvTerms {
            nonforfeiture_rate: 0.028,
        }),
    }
}

/// `spec` with another declared rate.
fn myga_at(declared_rate: f64) -> DeferredAnnuitySpec {
    DeferredAnnuitySpec {
        crediting: Crediting::Declared {
            declared_rate,
            gmir: 0.0025,
            guarantee_years: 5,
        },
        ..myga()
    }
}

/// The monthly equivalent of an annual rate.
fn monthly(annual: f64) -> f64 {
    (1.0_f64 + annual).powf(1.0 / 12.0) - 1.0
}

/// A basis with no decrements and the given utilization.
fn still<'a>(
    mort: &'a MortalityAssumptionSet,
    returns: &'a VulReturnAssumption,
    u: f64,
) -> Basis<'a> {
    Basis {
        mortality: mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: u,
        returns,
    }
}

/// A new-business fixed annuity at issue.
fn fa_issue(s: &DeferredAnnuitySpec) -> State {
    let mut state = at_issue(s.issue_age);
    state.contract.credit = CreditState::new_business(s);
    state
}

/// One month on the family with a declared crediting, the block's rate
/// `block_rate_monthly` as its inputs.
fn fa_step(
    s: &DeferredAnnuitySpec,
    state: &mut State,
    a: &Basis<'_>,
    consideration: f64,
    block_rate_monthly: f64,
) -> ActuarialResult<Option<MonthStep<DeferredAnnuityFlows>>> {
    let family = DeferredAnnuityFamily::new(s, CreditingTerms::Declared, a.withdrawal_utilization);
    let basis = ProjectionAssumptions {
        mortality: a.mortality,
        underwriting: a.underwriting,
        lapse: a.lapse,
        discount_rate: 0.0,
        max_years: None,
    };
    let terms = PremiumTerms {
        annual: consideration,
        mode: 1,
    };
    step_month(&family, state, &basis, terms, &block_rate_monthly)
}

/// March a new-business fixed annuity `months` months, 100,000 on month 1,
/// the block's annual rate in month `m` given by `block(m)`. Each step and
/// the MGSV after it.
fn fa_march(
    s: &DeferredAnnuitySpec,
    a: &Basis<'_>,
    months: u32,
    block: impl Fn(u32) -> f64,
) -> (Vec<(MonthStep<DeferredAnnuityFlows>, f64)>, State) {
    let mut state = fa_issue(s);
    let mut out = Vec::new();
    for m in 1..=months {
        let step = fa_step(s, &mut state, a, premium_in(m), monthly(block(m)))
            .unwrap()
            .expect("in force");
        out.push((step, state.contract.mgsv));
    }
    (out, state)
}

/// REQ-201: twelve months with no withdrawal and no decrement reproduce the
/// annual rate, `AV(12) = P(1 + i)`.
#[test]
fn twelve_months_reproduce_the_declared_rate() {
    let mort = mortality(0.0);
    let r = menu_returns();
    let (steps, state) = fa_march(&myga(), &still(&mort, &r, 0.0), 12, |_| 0.0);
    let expected = 100_000.0 * 1.0445;
    assert!(
        (state.contract.account_value - expected).abs() < 1e-9 * expected,
        "AV(12) {} against {expected}",
        state.contract.account_value
    );
    // Interest credited is its own flow, never negative, and it is the growth.
    assert!(steps.iter().all(|(st, _)| st.contract.fund_growth > 0.0));
    assert_eq!(
        steps[0].0.contract.contract_charges, 0.0,
        "no contract charge"
    );
}

/// REQ-201: a declared rate below GMIR credits GMIR.
#[test]
fn gmir_binds_below_it() {
    let mort = mortality(0.0);
    let r = menu_returns();
    let (_, state) = fa_march(&myga_at(0.001), &still(&mort, &r, 0.0), 12, |_| 0.0);
    let expected = 100_000.0 * 1.0025;
    assert!((state.contract.account_value - expected).abs() < 1e-9 * expected);
}

/// REQ-202: after the guarantee period the block's rate is credited, floored
/// at GMIR; no new guarantee period starts.
#[test]
fn the_rate_renews_at_the_block_rate_after_the_guarantee() {
    let mort = mortality(0.0);
    let r = menu_returns();
    let at = |block: f64| {
        let (steps, _) = fa_march(&myga(), &still(&mort, &r, 0.0), 61, |_| block);
        let (m60, m61) = (&steps[59].0, &steps[60].0);
        (
            m60.contract.fund_growth / m60.contract.bom_account_value,
            m61.contract.fund_growth / m60.contract.eom_account_value,
        )
    };
    // Month 60 is the guarantee's last: the locked rate, whatever the block.
    let (i60, i61) = at(0.03);
    assert!((i60 - monthly(0.0445)).abs() < 1e-12);
    assert!(
        (i61 - monthly(0.03)).abs() < 1e-12,
        "month 61 at the block's 3%"
    );
    let (_, i61) = at(0.001);
    assert!(
        (i61 - monthly(0.0025)).abs() < 1e-12,
        "GMIR when the block's is lower"
    );
}

/// REQ-205: the withdrawal and the charge on its excess, as the VA's.
#[test]
fn the_withdrawal_and_its_charge() {
    let mort = mortality(0.0);
    let r = menu_returns();
    let (half, _) = fa_march(&myga(), &still(&mort, &r, 0.5), 1, |_| 0.0);
    assert!((half[0].0.contract.withdrawal - 5_000.0).abs() < 1e-9);
    assert_eq!(half[0].0.contract.withdrawal_surrender_charge, 0.0);
    let (over, _) = fa_march(&myga(), &still(&mort, &r, 1.5), 1, |_| 0.0);
    assert!((over[0].0.contract.withdrawal - 15_000.0).abs() < 1e-9);
    assert!((over[0].0.contract.withdrawal_surrender_charge - 0.09 * 5_000.0).abs() < 1e-9);
    // The floor takes the withdrawal gross (R-1).
    let expected = (87_500.0 - 15_000.0) * (1.0 + monthly(0.028));
    assert!((over[0].1 - expected).abs() < 1e-9);
}

/// REQ-204: the MGSV opens at 87.5% of the premium and rolls at the
/// nonforfeiture rate.
#[test]
fn the_mgsv_opens_and_rolls() {
    let mort = mortality(0.0);
    let r = menu_returns();
    let (steps, state) = fa_march(&myga(), &still(&mort, &r, 0.0), 12, |_| 0.0);
    assert!((steps[0].1 - 87_500.0 * (1.0 + monthly(0.028))).abs() < 1e-9);
    assert!((state.contract.mgsv - 87_500.0 * 1.028).abs() < 1e-9 * 87_500.0);
    // It does not bind here: AV less its charge is well above it.
    let first = &steps[0].0;
    assert!(first.surrender_value > steps[0].1);
}

/// R-4, D-6: `mgsv_after` is the month's floor, to the bit, at every month of
/// a contract that withdraws.
#[test]
fn mgsv_after_is_the_months_floor() {
    let mort = mortality(0.0);
    let r = menu_returns();
    let (steps, state) = fa_march(&myga(), &still(&mort, &r, 0.5), 360, |m| {
        0.03 + 0.01 * (m as f64 / 7.0).sin()
    });
    let CreditState::Declared {
        nonforfeiture_rate_monthly,
        ..
    } = state.contract.credit
    else {
        panic!("a declared crediting");
    };
    // In force holds at 1, so the step's withdrawal is the per-unit amount.
    let withdrawals: Vec<(u32, f64)> = steps
        .iter()
        .map(|(st, _)| (st.policy_month, st.contract.withdrawal))
        .collect();
    for (k, (_, mgsv)) in steps.iter().enumerate() {
        let built = mgsv_after(
            100_000.0,
            nonforfeiture_rate_monthly,
            k as u32 + 1,
            &withdrawals,
        );
        assert_eq!(built.to_bits(), mgsv.to_bits(), "month {}", k + 1);
    }
}

/// REQ-204: the floor binds when the charge is heavy enough.
#[test]
fn the_floor_binds_under_a_heavy_charge() {
    let mort = mortality(0.0);
    let r = menu_returns();
    let heavy = DeferredAnnuitySpec {
        surrender_charge: vec![0.40],
        ..myga()
    };
    let (steps, _) = fa_march(&heavy, &still(&mort, &r, 0.0), 1, |_| 0.0);
    let (first, mgsv) = (&steps[0].0, steps[0].1);
    let unfloored = first.contract.eom_account_value * (1.0 - 0.40 * 0.9);
    assert!(unfloored < mgsv, "the charge takes AV − SC below the floor");
    assert_eq!(first.surrender_value, mgsv);
}

/// DQ-2(a): once the floor passes the account value, the death benefit and
/// the surrender value are the floor.
#[test]
fn the_floor_overtakes_the_account_at_gmir() {
    let mort = mortality(0.0);
    let r = menu_returns();
    // After the guarantee the block credits nothing, so GMIR (0.25%) applies
    // against the floor's 2.80%.
    let (steps, _) = fa_march(&myga(), &still(&mort, &r, 0.0), 240, |_| 0.0);
    let cross = steps
        .iter()
        .position(|(st, mgsv)| *mgsv > st.contract.eom_account_value)
        .expect("the floor passes the account value");
    let year = cross / 12 + 1;
    assert!((13..=14).contains(&year), "crossed in policy year {year}");
    let (before, after) = (&steps[cross - 1], &steps[cross]);
    assert_eq!(before.0.death_benefit, before.0.contract.eom_account_value);
    assert_eq!(after.0.death_benefit, after.1, "the floor");
    assert_eq!(after.0.surrender_value, after.1);
}

/// DQ-2(b): an account emptied while the floor is above zero pays the floor
/// and retires.
#[test]
fn an_emptied_account_pays_its_floor() {
    let mort = mortality(0.0);
    let r = menu_returns();
    let all_free = DeferredAnnuitySpec {
        free_withdrawal_pct: 1.0,
        ..myga()
    };
    let idle = still(&mort, &r, 0.0);
    let mut state = fa_issue(&all_free);
    // Into policy year 17, past the crossing, taking nothing.
    for m in 1..=192 {
        fa_step(&all_free, &mut state, &idle, premium_in(m), 0.0)
            .unwrap()
            .expect("in force");
    }
    assert!(state.contract.mgsv > state.contract.account_value);
    // Month 193 opens a year: the whole account is free, and all of it is taken.
    let take_all = still(&mort, &r, 1.0);
    let step = fa_step(&all_free, &mut state, &take_all, 0.0, 0.0)
        .unwrap()
        .expect("the month it empties");
    assert_eq!(step.contract.eom_account_value, 0.0);
    assert!(state.contract.mgsv > 0.0, "the floor outlives the account");
    assert!((step.maturity_benefit - state.contract.mgsv).abs() < 1e-9);
    assert!(state.inforce < INFORCE_FLOOR, "and the contract retires");
}

/// D-3, T-104: a crediting that does not match the spec is refused.
#[test]
fn a_crediting_mismatch_is_refused() {
    let mort = mortality(0.0);
    let r = menu_returns();
    let a = still(&mort, &r, 0.0);
    // A VA's spec under declared terms.
    let va = spec(None);
    let mut state = at_issue(va.issue_age);
    assert!(fa_step(&va, &mut state, &a, 100_000.0, 0.0).is_err());
    // A fixed annuity's spec under separate-account terms.
    let fa = myga();
    let mut state = fa_issue(&fa);
    assert!(step(&fa, &allocation(), &mut state, &a, 100_000.0).is_err());
}

/// REQ-209: a separate-account crediting declares no floor.
#[test]
fn a_variable_annuity_declares_no_floor() {
    let s = DeferredAnnuitySpec {
        floor: Some(MgsvTerms {
            nonforfeiture_rate: 0.028,
        }),
        ..spec(None)
    };
    assert!(s.validate().is_err());
    assert!(myga().validate().is_ok());
}

/// `spec/fixed-annuity` REQ-402: three fixed annuities marched 360 months
/// with mortality, lapse and withdrawals, across and after the guarantee
/// period. Every flow and the MGSV are folded into one hash:
/// - the reference cell, renewing at a flat 3%;
/// - a declared rate below GMIR, renewing at 2%;
/// - the reference cell renewing on a varying block rate.
#[test]
fn fa_paths_are_pinned() {
    let mort = mortality(0.012);
    let lapse = lapse(0.05);
    let r = menu_returns();
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: Some(&lapse),
        withdrawal_utilization: 0.5,
        returns: &r,
    };
    let varying = |m: u32| 0.03 + 0.01 * (m as f64 / 7.0).sin();
    let cells: [(DeferredAnnuitySpec, &dyn Fn(u32) -> f64); 3] = [
        (myga(), &|_| 0.03),
        (myga_at(0.001), &|_| 0.02),
        (myga(), &varying),
    ];
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut months = 0;
    for (s, block) in &cells {
        let mut state = fa_issue(s);
        for m in 1..=360u32 {
            let Some(step) = fa_step(s, &mut state, &a, premium_in(m), monthly(block(m))).unwrap()
            else {
                break;
            };
            fold_va_step(&mut h, &step);
            fold_bits(&mut h, step.maturity_benefit.to_bits());
            fold_bits(&mut h, state.contract.mgsv.to_bits());
            months += 1;
        }
        fold_bits(&mut h, state.inforce.to_bits());
    }
    println!("fa_paths_are_pinned: {months} months, hash {h:#018x}");
    assert_eq!(months, 1080, "every contract stays on the books");
    // `powf` rounds its last bit differently in macOS's libm and glibc, so
    // the declared rate's monthly equivalents differ by an ulp and the hash
    // is pinned per platform (taken on both, 2026-11-10).
    let pinned = if cfg!(target_os = "macos") {
        0xb2ca_1f36_3f2e_d3de
    } else {
        0xbd33_75d8_37f4_0cfb
    };
    assert_eq!(h, pinned, "the fixed annuity's paths moved");
}

// ── Phase 1 VA rider extension tests (`spec/va-rider-extensions`) ────────────

#[test]
fn gmdb_roll_up_and_step_up_grow_base_on_anniversary_with_av_fee() {
    use crate::annuity::{BenefitBaseGrowth, FeeBasis};

    let mort = mortality(0.0);
    let returns = menu_returns();
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &returns,
    };

    // 5% annual roll-up capped at 1.10x initial base, AV-based annual fee (0.35%).
    let s_ru = DeferredAnnuitySpec {
        me_rate: 0.0,
        admin_rate: 0.0,
        gmdb: Some(GmdbSpec {
            fee_rate: 0.0035,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::RollUp {
                rate: 0.05,
                cap_multiple: Some(1.10),
                stop_age: None,
                stop_on_withdrawal: false,
            },
        }),
        ..spec(None)
    };
    let (steps, state) = march(&s_ru, &a, 37); // 3 anniversaries after issue: m=13, 25, 37
    // 100k * 1.05 = 105k (m=13), * 1.05 = 110.25k -> capped at 110k (m=25, m=37).
    assert!(
        (state.contract.gmdb_base - 110_000.0).abs() < 1e-6,
        "capped roll-up base: {}",
        state.contract.gmdb_base
    );
    // Annual fee fires only on m=1, 13, 25, 37.
    let fee_months: Vec<u32> = steps
        .iter()
        .filter(|st| st.contract.gmdb_fee > 0.0)
        .map(|st| st.policy_month)
        .collect();
    assert_eq!(fee_months, vec![1, 13, 25, 37]);

    // Annual step-up ratchets gmdb_base up to AV when market rises.
    let s_su = DeferredAnnuitySpec {
        gmdb: Some(GmdbSpec {
            fee_rate: 0.0035,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::StepUp {
                frequency: FeeFrequency::Annual,
                stop_age: None,
            },
        }),
        ..spec(None)
    };
    let (_, su_state) = march(&s_su, &a, 25);
    assert!(
        su_state.contract.gmdb_base > 100_000.0,
        "step-up ratcheted above premium: {}",
        su_state.contract.gmdb_base
    );
}

#[test]
fn finite_balance_gmwb_tracks_pool_shortfall_and_exhaustion() {
    use crate::annuity::{BenefitBaseGrowth, FeeBasis};

    let mort = mortality(0.0);
    let falling = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([
            (AssetClass::Equity, -0.35),
            (AssetClass::FixedIncome, -0.25),
        ]),
    };
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &falling,
    };

    // VAMC WBRU shape: 5% roll-up on withdrawal base, 5% withdrawal rate, finite
    // gmwb_balance starting at 100k.
    let s = DeferredAnnuitySpec {
        me_rate: 0.02,
        admin_rate: 0.0,
        surrender_charge: vec![],
        free_withdrawal_pct: 0.0,
        glwb: Some(GlwbSpec {
            fee_rate: 0.0075,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::RollUp {
                rate: 0.05,
                cap_multiple: None,
                stop_age: None,
                stop_on_withdrawal: false,
            },
            finite_balance: true,
            withdrawal_start_age: 20,
            for_life_min_age: 120,
            gawa_grid: vec![(0, 0.05)],
        }),
        ..spec(None)
    };

    let mut state = at_issue(s.issue_age);
    let mut total_wd = 0.0;
    let mut total_insurer_pay = 0.0;
    for m in 1..=360u32 {
        let premium = if m == 1 { 100_000.0 } else { 0.0 };
        match step(&s, &allocation(), &mut state, &a, premium).unwrap() {
            Some(st) => {
                total_wd += st.contract.withdrawal;
                total_insurer_pay += st.contract.glwb_payment;
            }
            None => break,
        }
    }
    // Total guaranteed withdrawals (AV withdrawals + insurer shortfalls) must
    // equal the deferred gmwb_balance ($100,000 * 1.05 = $105,000 after the
    // year-1 deferral roll-up before the first withdrawal at month 13, C9),
    // and then strictly exhaust to $0 once withdrawals begin!
    assert!(
        ((total_wd + total_insurer_pay) - 105_000.0).abs() < 1e-4,
        "total_wd ({total_wd}) + insurer_pay ({total_insurer_pay}) != 105,000"
    );
    assert!(
        total_insurer_pay > 0.0,
        "falling market must trigger insurer-funded shortfall payments"
    );
    assert_eq!(state.contract.gmwb_balance, 0.0);
    assert_eq!(
        state.inforce, 0.0,
        "contract retires once AV and gmwb_balance are both exhausted"
    );
}

// ── Phase 2 GMAB & GMMB tests (`spec/va-rider-extensions` FR-5/FR-6) ────────

#[test]
fn gmab_tops_up_itm_and_auto_renews_otm() {
    use crate::annuity::{BenefitBaseGrowth, FeeBasis, GmabSpec};

    let mort = mortality(0.0);
    // Falling market: AV < gmab_base at maturity month 36 -> insurer top-up!
    let falling = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([
            (AssetClass::Equity, -0.15),
            (AssetClass::FixedIncome, -0.10),
        ]),
    };
    let a_fall = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &falling,
    };
    let s_itm = DeferredAnnuitySpec {
        me_rate: 0.02,
        admin_rate: 0.0,
        surrender_charge: vec![],
        free_withdrawal_pct: 0.0,
        gmab: Some(GmabSpec {
            fee_rate: 0.006,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::RollUp {
                rate: 0.05,
                cap_multiple: None,
                stop_age: None,
                stop_on_withdrawal: false,
            },
            default_term_years: 3,
            auto_renew: true,
        }),
        ..spec(None)
    };
    let (steps, state) = march(&s_itm, &a_fall, 36);
    let topup = steps[35].contract.gmab_topup;
    assert!(topup > 0.0, "expected GMAB top-up at month 36, got {topup}");
    // 100k * 1.05^2 (anniversaries m=13, m=25; maturity at m=36 before m=37)
    let expected_base = 100_000.0 * 1.05_f64.powi(2);
    assert!(
        (state.contract.account_value - expected_base).abs() < 1e-6,
        "AV topped up to gmab_base: {} vs {}",
        state.contract.account_value,
        expected_base
    );
    assert!(
        state.inforce > 0.0,
        "GMAB top-up keeps the contract in force"
    );

    // Rising market: AV >= gmab_base at maturity month 36 -> auto_renew extends maturity to 72!
    let rising = menu_returns();
    let a_rise = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &rising,
    };
    let s_otm = DeferredAnnuitySpec {
        me_rate: 0.01,
        admin_rate: 0.0,
        surrender_charge: vec![],
        free_withdrawal_pct: 0.0,
        gmab: Some(GmabSpec {
            fee_rate: 0.005,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::ReturnOfPremium,
            default_term_years: 3,
            auto_renew: true,
        }),
        ..spec(None)
    };
    let (steps_r, state_r) = march(&s_otm, &a_rise, 36);
    assert_eq!(steps_r[35].contract.gmab_topup, 0.0);
    assert_eq!(state_r.contract.maturity_month, Some(72));
    assert!(
        (state_r.contract.gmab_base - state_r.contract.account_value).abs() < 1e-6,
        "auto_renew resets gmab_base to AV"
    );
}

#[test]
fn gmmb_matures_at_floor_releases_av_and_retires() {
    use crate::annuity::{BenefitBaseGrowth, FeeBasis, GmmbSpec};

    let mort = mortality(0.0);
    let falling = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([
            (AssetClass::Equity, -0.20),
            (AssetClass::FixedIncome, -0.10),
        ]),
    };
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &falling,
    };
    let s = DeferredAnnuitySpec {
        me_rate: 0.02,
        admin_rate: 0.0,
        surrender_charge: vec![],
        free_withdrawal_pct: 0.0,
        gmmb: Some(GmmbSpec {
            fee_rate: 0.005,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::ReturnOfPremium,
            default_term_years: 3,
        }),
        ..spec(None)
    };
    let mut state = at_issue(s.issue_age);
    let mut matured_step = None;
    for m in 1..=48u32 {
        let prem = if m == 1 { 100_000.0 } else { 0.0 };
        match step(&s, &allocation(), &mut state, &a, prem).unwrap() {
            Some(st) if st.maturity_benefit > 0.0 => {
                matured_step = Some(st);
            }
            Some(_) => {}
            None => break,
        }
    }
    let ms = matured_step.expect("contract matured at month 36");
    assert_eq!(ms.policy_month, 36);
    assert!(
        (ms.maturity_benefit - 100_000.0).abs() < 1e-6,
        "GMMB maturity floor pays 100k: {}",
        ms.maturity_benefit
    );
    assert!(
        (ms.contract.av_released_at_maturity - ms.contract.eom_account_value).abs() < 1e-6,
        "AV released at maturity equals EOM AV"
    );
    assert!(ms.contract.eom_account_value < 100_000.0);
    assert_eq!(state.inforce, 0.0, "contract retires after maturity");
}

#[test]
fn life_annuity_factor_matches_closed_form_constant_mortality() {
    let q = 0.02;
    let r = 0.05;
    let mort = mortality(q);
    // For issue age 60, policy year 1..=50 has constant q = 0.02, then omega (q = 1.0).
    let got = life_annuity_factor(Some(&mort), None, 60, 1, None, r).unwrap();
    let mut expected = 0.0;
    let mut p = 1.0;
    for k in 0..=50u32 {
        if p <= 1e-4 {
            break;
        }
        expected += p * (-r * f64::from(k)).exp();
        if k < 50 {
            p *= 1.0 - q;
        } else {
            p = 0.0;
        }
    }
    assert!(
        (got - expected).abs() < 1e-12,
        "life_annuity_factor got {got}, expected {expected}"
    );
    // Higher discount rate lowers annuity factor.
    let at_higher_r = life_annuity_factor(Some(&mort), None, 60, 1, None, 0.08).unwrap();
    assert!(at_higher_r < got);

    // C2: Missing mortality must return Err (no silent 1.0 fallback).
    assert!(
        life_annuity_factor(None, None, 60, 1, None, r).is_err(),
        "None mortality must return Err"
    );
    // C2: Out-of-range issue age (99 > max_issue_age 85) must return Err (no silent certain death).
    assert!(
        life_annuity_factor(Some(&mort), None, 99, 1, None, r).is_err(),
        "out-of-range issue age must return Err"
    );
    // C2: Truncated mortality table ending at attained age 70 (< 100) must return Err.
    let short_tbl = MortalityTable::new(vec![0.01; 66 * 10], 20, 85, 10, 0);
    let short_mort = MortalityAssumptionSet {
        base_table: PrecomputedMortalityTable::from_base_and_adjustments(&short_tbl, &[]),
        improvement: None,
    };
    assert!(
        life_annuity_factor(Some(&short_mort), None, 60, 1, None, r).is_err(),
        "truncated table stopping below omega must return Err"
    );
}

#[test]
fn gmib_lump_sum_pv_pays_shortfall_and_retires_at_maturity() {
    use crate::annuity::{BenefitBaseGrowth, FeeBasis, FeeFrequency, GmibSettlement, GmibSpec};

    let mort = mortality(0.01);
    let falling = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([
            (AssetClass::Equity, -0.10),
            (AssetClass::FixedIncome, -0.05),
        ]),
    };
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &falling,
    };
    let s = DeferredAnnuitySpec {
        me_rate: 0.02,
        admin_rate: 0.0,
        surrender_charge: vec![],
        free_withdrawal_pct: 0.0,
        gmib: Some(GmibSpec {
            fee_rate: 0.006,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::ReturnOfPremium,
            default_term_years: 3,
            guaranteed_rate: 0.05,
            valuation_discount_rate: Some(0.03),
            settlement: GmibSettlement::LumpSumPv,
            election_rate: 1.0,
        }),
        ..spec(None)
    };
    let mut state = at_issue(s.issue_age);
    let mut matured = None;
    for m in 1..=48u32 {
        let prem = if m == 1 { 100_000.0 } else { 0.0 };
        match step(&s, &allocation(), &mut state, &a, prem).unwrap() {
            Some(st) if st.maturity_benefit > 0.0 || st.contract.gmib_payment > 0.0 => {
                matured = Some(st);
            }
            Some(_) => {}
            None => break,
        }
    }
    let ms = matured.expect("GMIB LumpSumPv matured at month 36");
    assert_eq!(ms.policy_month, 36);
    assert_eq!(state.inforce, 0.0, "LumpSumPv retires after maturity");
    // C8: at maturity month 36 (T = 3 years), attained age is x + 3 (start_policy_year = 4).
    let a_guar = life_annuity_factor(Some(&mort), None, s.issue_age, 4, None, 0.05).unwrap();
    let a_val = life_annuity_factor(Some(&mort), None, s.issue_age, 4, None, 0.03).unwrap();
    let v_ib = 100_000.0 * (1.0 / a_guar) * a_val;
    let eom_surv = ms.bom_inforce * (1.0 - ms.mortality_rate);
    let expected_shortfall = (v_ib - ms.contract.eom_account_value).max(0.0) * eom_surv;
    assert!(expected_shortfall > 0.0);
    assert!(
        (ms.contract.gmib_payment - expected_shortfall).abs() < 1e-6,
        "gmib_payment {} vs expected {expected_shortfall}",
        ms.contract.gmib_payment
    );
    assert!(
        (ms.maturity_benefit - eom_surv * ms.contract.eom_account_value).abs() < 1e-6,
        "maturity_benefit pays AV to survivors"
    );
    assert!(
        (ms.contract.av_released_at_maturity - eom_surv * ms.contract.eom_account_value).abs()
            < 1e-6
    );
}

#[test]
fn gmib_life_annuity_stream_annuitizes_itm_and_matures_otm() {
    use crate::annuity::{BenefitBaseGrowth, FeeBasis, FeeFrequency, GmibSettlement, GmibSpec};

    let mort = mortality(0.01);
    let falling = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([
            (AssetClass::Equity, -0.10),
            (AssetClass::FixedIncome, -0.05),
        ]),
    };
    let a_itm = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &falling,
    };
    let s = DeferredAnnuitySpec {
        me_rate: 0.02,
        admin_rate: 0.0,
        surrender_charge: vec![],
        free_withdrawal_pct: 0.0,
        gmib: Some(GmibSpec {
            fee_rate: 0.006,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::ReturnOfPremium,
            default_term_years: 3,
            guaranteed_rate: 0.05,
            valuation_discount_rate: Some(0.03),
            settlement: GmibSettlement::LifeAnnuityStream,
            election_rate: 1.0,
        }),
        ..spec(None)
    };
    // ITM path: annuitizes at month 36, releases AV, stays in force, pays annually at 36, 48, 60.
    let mut state = at_issue(s.issue_age);
    let mut paid_months = Vec::new();
    let mut m36_release = 0.0;
    for m in 1..=60u32 {
        let prem = if m == 1 { 100_000.0 } else { 0.0 };
        let st = step(&s, &allocation(), &mut state, &a_itm, prem)
            .unwrap()
            .expect("annuitized policy stays alive");
        if m == 36 {
            m36_release = st.contract.av_released_at_maturity;
            assert_eq!(st.maturity_benefit, 0.0);
        }
        if st.contract.gmib_payment > 0.0 {
            paid_months.push((m, st.contract.gmib_payment));
        }
        if m > 36 {
            assert_eq!(st.contract.eom_account_value, 0.0);
            assert_eq!(st.contract.gmib_fee, 0.0);
            assert_eq!(st.death_benefit, 0.0);
            assert_eq!(st.lapse_rate, 0.0);
        }
    }
    assert!(state.contract.annuitized);
    assert!(state.inforce > 0.0);
    assert!(m36_release > 0.0);
    assert_eq!(
        paid_months.iter().map(|(m, _)| *m).collect::<Vec<_>>(),
        vec![36, 48, 60]
    );
    let a_guar = life_annuity_factor(Some(&mort), None, s.issue_age, 4, None, 0.05).unwrap();
    let annual_pay = 100_000.0 / a_guar;
    assert!((state.contract.annual_annuity_payment - annual_pay).abs() < 1e-6);

    // OTM path: high market returns make AV > V_IB, so policyholder does not annuitize and matures.
    let soaring = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([(AssetClass::Equity, 0.25), (AssetClass::FixedIncome, 0.15)]),
    };
    let a_otm = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &soaring,
    };
    let mut state_otm = at_issue(s.issue_age);
    let mut otm_matured = None;
    for m in 1..=48u32 {
        let prem = if m == 1 { 100_000.0 } else { 0.0 };
        match step(&s, &allocation(), &mut state_otm, &a_otm, prem).unwrap() {
            Some(st) if st.maturity_benefit > 0.0 => otm_matured = Some(st),
            Some(_) => {}
            None => break,
        }
    }
    let om = otm_matured.expect("OTM GMIB matures normally at month 36");
    assert_eq!(om.policy_month, 36);
    assert_eq!(om.contract.gmib_payment, 0.0);
    assert!(!state_otm.contract.annuitized);
    assert_eq!(state_otm.inforce, 0.0);
}

#[test]
fn withdrawals_reduce_gmab_and_gmmb_bases_pro_rata() {
    use crate::annuity::{BenefitBaseGrowth, FeeBasis, FeeFrequency, GmabSpec, GmmbSpec};

    let mort = mortality(0.0);
    let flat = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([(AssetClass::Equity, 0.0), (AssetClass::FixedIncome, 0.0)]),
    };
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 1.0, // takes full 10% free withdrawal in month 1
        returns: &flat,
    };

    // C3: GMAB base takes pro-rata cut (1 - w / av_before_wd) = 0.90.
    let mut s_gmab = spec(None);
    s_gmab.me_rate = 0.0;
    s_gmab.admin_rate = 0.0;
    s_gmab.free_withdrawal_pct = 0.10;
    s_gmab.gmab = Some(GmabSpec {
        fee_rate: 0.0,
        fee_frequency: FeeFrequency::Annual,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::ReturnOfPremium,
        default_term_years: 5,
        auto_renew: false,
    });
    let mut st_ab = at_issue(s_gmab.issue_age);
    step(&s_gmab, &allocation(), &mut st_ab, &a, 100_000.0).unwrap();
    assert!(
        (st_ab.contract.gmab_base - 90_000.0).abs() < 1e-6,
        "GMAB base must drop pro rata from 100,000 to 90,000 after 10% withdrawal, got {}",
        st_ab.contract.gmab_base
    );

    // C3: GMMB base takes pro-rata cut (1 - w / av_before_wd) = 0.90.
    let mut s_gmmb = spec(None);
    s_gmmb.me_rate = 0.0;
    s_gmmb.admin_rate = 0.0;
    s_gmmb.free_withdrawal_pct = 0.10;
    s_gmmb.gmmb = Some(GmmbSpec {
        fee_rate: 0.0,
        fee_frequency: FeeFrequency::Annual,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::ReturnOfPremium,
        default_term_years: 5,
    });
    let mut st_mb = at_issue(s_gmmb.issue_age);
    step(&s_gmmb, &allocation(), &mut st_mb, &a, 100_000.0).unwrap();
    assert!(
        (st_mb.contract.gmmb_base - 90_000.0).abs() < 1e-6,
        "GMMB base must drop pro rata from 100,000 to 90,000 after 10% withdrawal, got {}",
        st_mb.contract.gmmb_base
    );
}

#[test]
fn gmib_uses_attained_age_x_plus_t_and_honors_election_rate() {
    use crate::annuity::{BenefitBaseGrowth, FeeBasis, FeeFrequency, GmibSettlement, GmibSpec};

    // Age-escalating mortality so attained age x+T vs x+T-1 produces a distinct annuity factor.
    let mut rates = Vec::with_capacity(66 * 60);
    for age in 20..=85u32 {
        for py in 1..=60u32 {
            let att = age + py - 1;
            let q = (0.002 + 0.0015 * f64::from(att.saturating_sub(50))).min(0.95);
            rates.push(q);
        }
    }
    let tbl = MortalityTable::new(rates, 20, 85, 60, 0);
    let mort = MortalityAssumptionSet {
        base_table: PrecomputedMortalityTable::from_base_and_adjustments(&tbl, &[]),
        improvement: None,
    };
    let falling = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([
            (AssetClass::Equity, -0.10),
            (AssetClass::FixedIncome, -0.05),
        ]),
    };
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &falling,
    };

    let make_gmib = |election_rate: f64| DeferredAnnuitySpec {
        me_rate: 0.02,
        admin_rate: 0.0,
        surrender_charge: vec![],
        free_withdrawal_pct: 0.0,
        gmib: Some(GmibSpec {
            fee_rate: 0.006,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::ReturnOfPremium,
            default_term_years: 3,
            guaranteed_rate: 0.05,
            valuation_discount_rate: Some(0.025),
            settlement: GmibSettlement::LumpSumPv,
            election_rate,
        }),
        ..spec(None)
    };

    let run_to_mat = |s: &DeferredAnnuitySpec| {
        let mut st = at_issue(s.issue_age);
        let mut out = None;
        for m in 1..=36u32 {
            let prem = if m == 1 { 100_000.0 } else { 0.0 };
            out = step(s, &allocation(), &mut st, &a, prem).unwrap();
        }
        out.expect("matured at month 36")
    };

    let s100 = make_gmib(1.0);
    let s60 = make_gmib(0.60);
    let m100 = run_to_mat(&s100);
    let m60 = run_to_mat(&s60);

    // Exact attained age x + 3 (start_policy_year = 4) must differ from x + 2 (py = 3).
    let a_guar_exact =
        life_annuity_factor(Some(&mort), None, s100.issue_age, 4, None, 0.05).unwrap();
    let a_val_exact =
        life_annuity_factor(Some(&mort), None, s100.issue_age, 4, None, 0.025).unwrap();
    let a_guar_short =
        life_annuity_factor(Some(&mort), None, s100.issue_age, 3, None, 0.05).unwrap();
    let a_val_short =
        life_annuity_factor(Some(&mort), None, s100.issue_age, 3, None, 0.025).unwrap();
    assert!((a_val_exact / a_guar_exact - a_val_short / a_guar_short).abs() > 1e-4);

    let v_ib_exact = 100_000.0 * (a_val_exact / a_guar_exact);
    let expected_100 = (v_ib_exact - m100.contract.eom_account_value).max(0.0) * m100.eom_inforce;
    assert!(
        (m100.contract.gmib_payment - expected_100).abs() < 1e-6,
        "GMIB must use x+T factor: got {}, expected {expected_100}",
        m100.contract.gmib_payment
    );
    assert!(
        (m60.contract.gmib_payment - 0.60 * m100.contract.gmib_payment).abs() < 1e-6,
        "GMIB election_rate=0.60 must scale shortfall cleanly"
    );
}

#[test]
fn finite_gmwb_maturity_splits_shortfall_to_glwb_payment_and_grows_pool_on_rollup() {
    use crate::annuity::{BenefitBaseGrowth, FeeBasis, FeeFrequency, GlwbSpec};

    let mort = mortality(0.01);
    let crash = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([
            (AssetClass::Equity, -0.30),
            (AssetClass::FixedIncome, -0.10),
        ]),
    };
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &crash,
    };
    let mut s = spec(None);
    s.me_rate = 0.02;
    s.admin_rate = 0.0;
    s.glwb = Some(GlwbSpec {
        fee_rate: 0.0075,
        fee_frequency: FeeFrequency::Annual,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::RollUp {
            rate: 0.05,
            cap_multiple: None,
            stop_age: None,
            stop_on_withdrawal: false,
        },
        finite_balance: true,
        withdrawal_start_age: 20,
        for_life_min_age: 120,
        gawa_grid: vec![(0, 0.05)],
    });
    let mut st = at_issue(s.issue_age);
    st.contract.maturity_month = Some(24);
    let mut m24 = None;
    for m in 1..=24u32 {
        let prem = if m == 1 { 100_000.0 } else { 0.0 };
        let step_out = step(&s, &allocation(), &mut st, &a, prem).unwrap().unwrap();
        if m == 13 {
            // Month 13: 5% roll-up raises gwb 100k -> 105k AND gmwb_balance 100k -> 105k,
            // then anniversary withdrawal takes 5% * 105k = 5,250 leaving 99,750.
            assert!((st.contract.gwb - 105_000.0).abs() < 1e-6);
            assert!((st.contract.gmwb_balance - 99_750.0).abs() < 1e-6);
        }
        if m == 24 {
            m24 = Some(step_out);
        }
    }
    let m24 = m24.expect("matured at month 24");
    assert_eq!(st.inforce, 0.0);
    // C9: maturity_benefit receives AV (to survivors); guarantee excess routes to glwb_payment.
    let av = m24.contract.eom_account_value;
    let eom = m24.bom_inforce * (1.0 - m24.mortality_rate);
    assert!(
        (m24.maturity_benefit - eom * av).abs() < 1e-6,
        "maturity_benefit {} must equal surviving AV {}",
        m24.maturity_benefit,
        eom * av
    );
    let expected_shortfall = eom * (99_750.0 - av).max(0.0);
    assert!(expected_shortfall > 10_000.0);
    assert!(
        (m24.contract.glwb_payment - expected_shortfall).abs() < 1e-5,
        "glwb_payment {} must carry terminal shortfall {expected_shortfall}",
        m24.contract.glwb_payment
    );
}

/// H1 (#495): An in-force lifetime GLWB contract with `has_withdrawn == true`
/// (from prior historical withdrawals) must still take its guaranteed annual
/// withdrawal on anniversaries — both when the loader seeded `gawa` and when
/// `gawa == 0.0` (e.g., prior elective withdrawal before `withdrawal_start_age`
/// or a directly constructed state) — while keeping `stop_on_withdrawal` roll-ups
/// halted and scaling pool cash flows by `inforce < 1.0`.
#[test]
fn inforce_lifetime_glwb_with_prior_withdrawal_takes_guaranteed_withdrawals() {
    let mort = mortality(0.0);
    let returns = menu_returns();
    let a = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &returns,
    };
    let s = DeferredAnnuitySpec {
        issue_age: 60,
        glwb: Some(GlwbSpec {
            growth: BenefitBaseGrowth::RollUp {
                rate: 0.05,
                cap_multiple: None,
                stop_age: None,
                stop_on_withdrawal: true,
            },
            withdrawal_start_age: 65,
            for_life_min_age: 60,
            ..glwb()
        }),
        ..spec(None)
    };

    // Seasoned contract at month 61 (attained age 65, exact anniversary),
    // inforce = 0.75, AV = 80k, GWB = 105k, has_withdrawn = true.
    let make_state = |seeded: bool| {
        let mut st = at_issue(60);
        st.inforce = 0.75;
        st.clock.policy_month = 61;
        st.clock.attained_age_months = 65 * 12;
        st.contract.account_value = 80_000.0;
        st.contract.gwb = 105_000.0;
        st.contract.initial_gwb_base = 100_000.0;
        st.contract.has_withdrawn = true;
        if seeded {
            let pct = s.glwb.as_ref().unwrap().gawa_pct_at(65);
            st.contract.gawa_pct = pct;
            st.contract.gawa = pct * 105_000.0;
            st.contract.gawa_remaining = st.contract.gawa;
        }
        st.contract.credit = CreditState::SeparateAccount {
            subaccounts: vec![48_000.0, 32_000.0],
        };
        st
    };

    let expected_pct = s.glwb.as_ref().unwrap().gawa_pct_at(65);
    assert!((expected_pct - 0.0555).abs() < 1e-12);
    let expected_gawa = expected_pct * 105_000.0;

    for seeded in [true, false] {
        let mut st = make_state(seeded);
        let out = step(&s, &allocation(), &mut st, &a, 0.0)
            .expect("step ok")
            .expect("inforce");
        // Stop-on-withdrawal roll-up must stay halted (`gwb` drops by `expected_gawa`
        // from 105k, never rolls up 5% first).
        assert!(
            (st.contract.gawa - expected_gawa).abs() < 1e-6,
            "seeded={seeded}: expected gawa={expected_gawa}, got {}",
            st.contract.gawa
        );
        assert!(
            (out.contract.withdrawal - 0.75 * expected_gawa).abs() < 1e-6,
            "seeded={seeded}: expected pool withdrawal {}, got {}",
            0.75 * expected_gawa,
            out.contract.withdrawal
        );
        assert!(
            (st.contract.gwb - (105_000.0 - expected_gawa)).abs() < 1e-6,
            "seeded={seeded}: expected gwb={}, got {}",
            105_000.0 - expected_gawa,
            st.contract.gwb
        );
    }
}

#[test]
fn separate_account_returns_fail_loud_on_missing_class_short_series_and_rebalancing_off_menu() {
    let mort = mortality(0.0);

    // 1. Blended path: missing asset class or truncated scenario fails loudly instead of 0.0.
    let short_path = VulReturnAssumption::Scenario {
        allocations: allocation(),
        return_series: HashMap::from([
            (AssetClass::Equity, vec![0.01; 2]),
            (AssetClass::FixedIncome, vec![0.005; 2]),
        ]),
    };
    let s = spec(None);
    assert!(fund_factor(options_of(&s), &allocation(), &short_path, 2).is_ok());
    assert!(matches!(
        fund_factor(options_of(&s), &allocation(), &short_path, 3),
        Err(crate::ActuarialError::MissingData(_))
    ));

    let missing_class = VulReturnAssumption::Deterministic {
        allocations: allocation(),
        returns: HashMap::from([(AssetClass::Equity, 0.08)]),
    };
    assert!(matches!(
        fund_factor(options_of(&s), &allocation(), &missing_class, 1),
        Err(crate::ActuarialError::MissingData(_))
    ));

    // 2. Split rebalancing: an allocation containing a class absent from `options` (MoneyMarket)
    //    must be rejected at rebalance rather than silently dropping that share of AV.
    let mut s_annual = spec(None);
    if let Crediting::SeparateAccount { rebalancing, .. } = &mut s_annual.crediting {
        *rebalancing = RebalancingCadence::Annual;
    }
    let off_menu_alloc = HashMap::from([
        (AssetClass::Equity, 0.5),
        (AssetClass::FixedIncome, 0.3),
        (AssetClass::MoneyMarket, 0.2),
    ]);
    let full_returns = VulReturnAssumption::Deterministic {
        allocations: off_menu_alloc.clone(),
        returns: HashMap::from([
            (AssetClass::Equity, 0.08),
            (AssetClass::FixedIncome, 0.045),
            (AssetClass::MoneyMarket, 0.02),
        ]),
    };
    let basis = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &full_returns,
    };
    let mut st = at_issue(s_annual.issue_age);
    st.clock.policy_month = 13; // Annual rebalance falls due on policy anniversary month 13.
    st.contract.account_value = 100_000.0;
    st.contract.credit = CreditState::SeparateAccount {
        subaccounts: vec![60_000.0, 40_000.0],
    };
    let err = step(&s_annual, &off_menu_alloc, &mut st, &basis, 0.0)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("MoneyMarket") && err.contains("investment options"),
        "expected off-menu rebalancing error, got: {err}"
    );

    // 3. Split growth: short scenario series propagates MissingData through `step`.
    let basis_short = Basis {
        mortality: &mort,
        underwriting: None,
        lapse: None,
        withdrawal_utilization: 0.0,
        returns: &short_path,
    };
    let mut st_split = at_issue(s_annual.issue_age);
    st_split.clock.policy_month = 3;
    st_split.contract.account_value = 100_000.0;
    st_split.contract.credit = CreditState::SeparateAccount {
        subaccounts: vec![60_000.0, 40_000.0],
    };
    assert!(matches!(
        step(&s_annual, &allocation(), &mut st_split, &basis_short, 0.0),
        Err(crate::ActuarialError::MissingData(_))
    ));
}
