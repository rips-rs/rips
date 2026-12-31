//! UL policy loans, one cycle step at a time (`spec/ul-loans` REQ-601,
//! REQ-602). Each test builds the state and the context by hand and runs the
//! steps it names, so every expected figure is worked from the requirements,
//! not read back from the engine. The working is in each test's comment.
//!
//! Each defect and gap from scope.md has its own test, named for it, which
//! fails on master `49e7c5b5` and passes after the fix.

use super::*;
use crate::context::CycleContext;
use crate::product_config::LoanInterestConvention;

const I_M: f64 = 0.005; // monthly loan rate
const CREDITED: f64 = 0.004; // the block's monthly credited rate

fn product(convention: LoanInterestConvention, loan_credited: f64) -> UniversalLifeProduct {
    let mut p = UniversalLifeProduct::new("UL_LOAN_STEP", 45, 100_000.0, 6_000.0);
    p.loan_spec = Some(PolicyLoanSpec {
        loan_interest_rate_monthly: I_M,
        loan_credited_rate_monthly: loan_credited,
        interest_convention: convention,
        preferred_loan_after_year: 0,
        preferred_interest_rate_monthly: 0.0,
        preferred_credited_rate_monthly: 0.0,
    });
    p
}

fn state(av: f64, inforce: f64, balance: f64, accrued: f64) -> PolicyState {
    let mut s = PolicyState::with_details(av, 100_000.0, 45);
    s.inforce = inforce;
    s.policy_month = 1;
    s.loan_state = Some(LoanState {
        loan_balance: balance,
        loaned_av: balance,
        accrued_interest: accrued,
        overloan: false,
    });
    s
}

fn context(month: u32, utilization: f64, surrender_charge: f64) -> CycleContext {
    let mut c = CycleContext::new(month);
    c.credited_rate = CREDITED;
    c.loan_utilization_rate = utilization;
    c.surrender_charge = surrender_charge;
    c
}

/// Run `steps` on one month, returning the period.
fn run(
    steps: &[CycleStep],
    s: &mut PolicyState,
    c: &mut CycleContext,
    p: &UniversalLifeProduct,
) -> MonthlyPeriod {
    let engine = FlexibleProductEngine::new();
    let mut period = MonthlyPeriod::new(s.policy_month, s.account_value * s.inforce, s.inforce);
    for &step in steps {
        engine
            .execute_step(step, s, c, &mut period, p)
            .expect("execute_step succeeds");
    }
    period
}

fn close(a: f64, b: f64) {
    assert!((a - b).abs() <= 1e-9 * b.abs().max(1.0), "{a} != {b}");
}

/// Defect 6: at zero utilization an opening loan still accrues and
/// capitalises, and the loaned AV still earns the loan credited rate.
///
/// Advance, 1,000 at 0.5% a month: the balance after 13 months is
/// `1000 × 1.005^13 = 1066.7972...`.
///
/// Arrears: 5.00 accrues each month on the unchanged 1,000. The anniversary is
/// policy month 13, whose own accrual is settled with the other twelve, so the
/// balance is `1000 + 13 × 5 = 1065` and nothing is left accrued.
///
/// The loaned AV of 1,000 earns 0.3% instead of the block's 0.4%, so the AV
/// falls by 1.00 a month: 9,987.00 after 13.
#[test]
fn defect_6_zero_utilization_still_accrues() {
    for (convention, balance, accrued) in [
        (
            LoanInterestConvention::Advance,
            1_000.0 * 1.005_f64.powi(13),
            0.0,
        ),
        (LoanInterestConvention::Arrears, 1_065.0, 0.0),
    ] {
        let p = product(convention, 0.003);
        let mut s = state(10_000.0, 1.0, 1_000.0, 0.0);
        for m in 1..=13 {
            s.policy_month = m;
            let mut c = context(m, 0.0, 0.0);
            let period = run(&[CycleStep::MaintainPolicyLoan], &mut s, &mut c, &p);
            assert!(period.loan_interest > 0.0, "{convention:?} month {m}");
            if convention == LoanInterestConvention::Arrears && m < 13 {
                close(
                    s.loan_state.as_ref().unwrap().accrued_interest,
                    5.0 * f64::from(m),
                );
            }
        }
        let loan = s.loan_state.as_ref().unwrap();
        close(loan.loan_balance, balance);
        close(loan.accrued_interest, accrued);
        close(s.account_value, 9_987.0);
        assert!(!loan.overloan);
    }
}

/// Gap 9 and REQ-401/402: the overloan fires on notice and settles in the
/// month.
///
/// AV 1,000, surrender charge 100, so the CSV is 900; in-force 0.8; loan
/// 895 under advance, credited at the block's rate (no two-pool adjustment).
/// - Interest: `895 × 0.005 = 4.475`, so the loan is 899.475, under the CSV.
///   One more month's would add `899.475 × 0.005 = 4.497375`, giving
///   903.972375 > 900, so the notice test fires.
/// - Interest posted: `4.475 × 0.8 = 3.58`.
/// - Surrender benefit: `900 × 0.8 = 720`. AV released: `1000 × 0.8 = 800`.
/// - Loan released: `899.475 × 0.8 = 719.58`. No loss.
///
/// The policyholder nets `720 − 719.58 = 0.42`.
#[test]
fn gap_9_overloan_settles_as_a_surrender() {
    let p = product(LoanInterestConvention::Advance, CREDITED);
    let mut s = state(1_000.0, 0.8, 895.0, 0.0);
    let mut c = context(1, 0.0, 100.0);
    let period = run(
        &[
            CycleStep::MaintainPolicyLoan,
            CycleStep::ApplyMortality,
            CycleStep::RecordEndOfPeriod,
        ],
        &mut s,
        &mut c,
        &p,
    );
    close(period.loan_interest, 3.58);
    close(period.surrender_benefits, 720.0);
    close(period.av_released_at_lapse, 800.0);
    close(period.loan_released_at_surrender, 719.58);
    assert_eq!(period.loan_loss, 0.0);
    close(
        period
            .policy_loan
            .as_ref()
            .unwrap()
            .overloan_surrender_benefit,
        720.0,
    );
    assert!(period.overloan);
    assert_eq!(s.inforce, 0.0);
    assert_eq!(period.death_claims, 0.0, "no one is left to die");
    assert_eq!(period.loan_balance, 0.0);
    assert_eq!(s.loan_owed(), 0.0);
    assert!(
        s.loan_state.as_ref().unwrap().overloan,
        "latched for the reason"
    );
}

/// The overloan's surrender survives a lapse step after it. In the GUL and
/// death-first cycles `ApplyLapse` follows `MaintainPolicyLoan`, on the
/// in-force the overloan has already taken out. It used to assign the
/// surrender benefit and AV released, wiping the overloan's 720 and 800,
/// while the loan released (added) survived. Gap 9's figures, at a 5% lapse
/// rate: the lapse adds nothing, because nobody is left to lapse.
#[test]
fn an_overloan_keeps_its_surrender_through_a_later_lapse_step() {
    let p = product(LoanInterestConvention::Advance, CREDITED);
    for (order, steps) in [
        (
            "GUL",
            [
                CycleStep::MaintainPolicyLoan,
                CycleStep::ApplyLapse,
                CycleStep::ApplyMortality,
                CycleStep::RecordEndOfPeriod,
            ],
        ),
        (
            "death-first",
            [
                CycleStep::MaintainPolicyLoan,
                CycleStep::ApplyMortality,
                CycleStep::ApplyLapse,
                CycleStep::RecordEndOfPeriod,
            ],
        ),
    ] {
        let mut s = state(1_000.0, 0.8, 895.0, 0.0);
        let mut c = context(1, 0.0, 100.0);
        c.lapse_rate = 0.05;
        let period = run(&steps, &mut s, &mut c, &p);
        assert!(period.overloan, "{order}");
        close(period.surrender_benefits, 720.0);
        close(period.av_released_at_lapse, 800.0);
        close(period.loan_released_at_surrender, 719.58);
        assert_eq!(s.inforce, 0.0, "{order}");
    }
}

/// REQ-304 at an overloan: a loan already past the CSV.
///
/// Loan 950 under advance: 4.75 interest makes it 954.75 against a CSV of
/// 900. The whole loan is released, `954.75 × 0.8 = 763.8`; the loss is the
/// excess over the CSV, `54.75 × 0.8 = 43.8`, restored to cash. Cash paid:
/// `720 − 763.8 + 43.8 = 0`.
#[test]
fn an_overloan_past_the_csv_reports_the_excess_as_a_loss() {
    let p = product(LoanInterestConvention::Advance, CREDITED);
    let mut s = state(1_000.0, 0.8, 950.0, 0.0);
    let mut c = context(1, 0.0, 100.0);
    let period = run(&[CycleStep::MaintainPolicyLoan], &mut s, &mut c, &p);
    close(period.loan_released_at_surrender, 763.8);
    close(period.loan_loss, 43.8);
    close(
        period.surrender_benefits - period.loan_released_at_surrender + period.loan_loss,
        0.0,
    );
}

/// Defect 2: the lapse pays the gross CSV and releases the loan beside it.
///
/// AV 10,000, surrender charge 500, so the CSV is 9,500; in-force 0.9; lapse
/// 10%, so 0.09 of a policy lapses. Arrears loan: balance 1,900 plus 100
/// accrued, owed 2,000.
/// - Surrender benefits: `0.09 × 9500 = 855`, gross as before.
/// - Loan released: `0.09 × 2000 = 180`.
#[test]
fn defect_2_lapse_releases_the_loan() {
    let p = product(LoanInterestConvention::Arrears, CREDITED);
    let mut s = state(10_000.0, 0.9, 1_900.0, 100.0);
    let mut c = context(5, 0.0, 500.0);
    c.lapse_rate = 0.1;
    let period = run(&[CycleStep::ApplyLapse], &mut s, &mut c, &p);
    close(period.surrender_benefits, 855.0);
    close(period.loan_released_at_surrender, 180.0);
    assert_eq!(period.loan_loss, 0.0);
}

/// Q-3: a lapse whose loan is past the CSV.
///
/// CSV `2000 − 500 = 1500` against a loan of 2,000: the whole loan is
/// released, `0.09 × 2000 = 180`, and the loss is `0.09 × 500 = 45`.
#[test]
fn q3_lapse_beyond_the_csv_is_a_loss() {
    let p = product(LoanInterestConvention::Arrears, CREDITED);
    let mut s = state(2_000.0, 0.9, 1_900.0, 100.0);
    let mut c = context(5, 0.0, 500.0);
    c.lapse_rate = 0.1;
    let period = run(&[CycleStep::ApplyLapse], &mut s, &mut c, &p);
    close(period.loan_released_at_surrender, 180.0);
    close(period.loan_loss, 45.0);
}

/// Defect 3: the death claim is gross and the loan comes back beside it.
///
/// DB 100,000; q 1%; in-force 0.9, so 0.009 of a policy dies. Owed 2,000.
/// - Claims: `0.009 × 100000 = 900`.
/// - Loan released: `0.009 × 2000 = 18`.
#[test]
fn defect_3_death_releases_the_loan() {
    let p = product(LoanInterestConvention::Arrears, CREDITED);
    let mut s = state(10_000.0, 0.9, 1_900.0, 100.0);
    let mut c = context(5, 0.0, 500.0);
    c.mortality_rate = 0.01;
    c.death_benefit = 100_000.0;
    let period = run(&[CycleStep::ApplyMortality], &mut s, &mut c, &p);
    close(period.death_claims, 900.0);
    close(period.loan_released_at_death, 18.0);
    assert_eq!(period.loan_loss, 0.0);
}

/// Defect 1: maturity scales the loan by the in-force. Both march loops pay
/// maturity through `loans::mature`.
///
/// AV 10,000, in-force 0.6, owed 2,000:
/// - benefit `0.6 × 10000 = 6000`, gross (master paid `6000 − 2000 = 4000`);
/// - released `0.6 × 2000 = 1200`.
#[test]
fn defect_1_maturity_scales_the_loan() {
    let mut s = state(10_000.0, 0.6, 1_900.0, 100.0);
    let mut period = MonthlyPeriod::new(600, 6_000.0, 0.6);
    loans::mature(&mut s, &mut period);
    close(period.maturity_benefit, 6_000.0);
    close(period.loan_released_at_maturity, 1_200.0);
    assert_eq!(period.loan_loss, 0.0);
    assert_eq!(s.loan_owed(), 0.0);

    // An AV short of the loan: the whole loan is released, 0.6 × 2,000 =
    // 1,200, and the loss is 0.6 × 500 = 300.
    let mut s = state(1_500.0, 0.6, 2_000.0, 0.0);
    let mut period = MonthlyPeriod::new(600, 900.0, 0.6);
    loans::mature(&mut s, &mut period);
    close(period.maturity_benefit, 900.0);
    close(period.loan_released_at_maturity, 1_200.0);
    close(period.loan_loss, 300.0);
}

/// Defect 7: the period's loan fields are pool-level; the box holds the
/// per-policy figures.
///
/// Advance; AV 10,000, no surrender charge; in-force 0.5; utilization 25%.
/// - Advance: interest `1000 × 0.005 = 5` (2.50 pooled). The target is
///   `0.25 × 10000 = 2500`, so the advance is `2500 − 1005 = 1495` (747.50
///   pooled). The closing balance is `2500 × 0.5 = 1250` pooled.
/// - Repayment: from 3,000, interest is 15 (7.50 pooled). Repaid
///   `3015 − 2500 = 515` (257.50 pooled).
#[test]
fn defect_7_loan_fields_are_pool_level() {
    let p = product(LoanInterestConvention::Advance, CREDITED);
    let steps = [CycleStep::MaintainPolicyLoan, CycleStep::RecordEndOfPeriod];

    let mut s = state(10_000.0, 0.5, 1_000.0, 0.0);
    let mut c = context(3, 0.25, 0.0);
    let period = run(&steps, &mut s, &mut c, &p);
    close(period.loan_interest, 2.5);
    close(period.loan_advanced, 747.5);
    assert_eq!(period.loan_repaid, 0.0);
    close(period.loan_balance, 1_250.0);

    let mut s = state(10_000.0, 0.5, 3_000.0, 0.0);
    let mut c = context(3, 0.25, 0.0);
    let period = run(&steps, &mut s, &mut c, &p);
    close(period.loan_interest, 7.5);
    close(period.loan_repaid, 257.5);
    assert_eq!(period.loan_advanced, 0.0);
    close(period.loan_balance, 1_250.0);
}

/// Q-2: the per-policy detail, in whole life's box.
#[test]
fn the_ul_loan_fills_the_detail_box() {
    let p = product(LoanInterestConvention::Arrears, CREDITED);
    let mut s = state(10_000.0, 0.5, 1_000.0, 20.0);
    let mut c = context(3, 0.25, 400.0);
    let period = run(&[CycleStep::MaintainPolicyLoan], &mut s, &mut c, &p);
    let d = period
        .policy_loan
        .as_deref()
        .expect("a loan product fills the box");
    // Arrears: 5 more accrues on the 1,000 (25 accrued); the reset moves the
    // balance to 2,500 and leaves the accrued interest.
    assert_eq!(d.principal, 0.0);
    close(d.capitalised_interest, 2_500.0);
    close(d.accrued_interest, 25.0);
    close(d.value, 9_600.0);
    close(d.target, 2_500.0);
    assert_eq!(d.overloan_surrender_benefit, 0.0);

    // A product without loans writes no box.
    let mut bare = p.clone();
    bare.loan_spec = None;
    let mut s = state(10_000.0, 0.5, 0.0, 0.0);
    s.loan_state = None;
    let period = run(&[CycleStep::MaintainPolicyLoan], &mut s, &mut c, &bare);
    assert!(period.policy_loan.is_none());
}

/// REQ-506 / D-4: over 36 months of lapses, resets, interest and deaths,
/// under both conventions, the loan account's running balance equals the
/// asset, `owed × in-force`, every month. The account takes what posts to it:
/// interest and advances in, repayments and releases out. The loss posts
/// against cash, not the loan, so it is not in the sum: a loan that left only
/// as a loss would leave the account above the asset, which this catches.
/// The third run puts the loans past the CSV, so losses occur.
#[test]
fn the_posted_loan_reconciles_to_the_asset_every_month() {
    let steps = [
        CycleStep::ApplyLapse,
        CycleStep::MaintainPolicyLoan,
        CycleStep::ApplyMortality,
        CycleStep::RecordEndOfPeriod,
    ];
    for (convention, surrender_charge) in [
        (LoanInterestConvention::Advance, 300.0),
        (LoanInterestConvention::Arrears, 300.0),
        (LoanInterestConvention::Arrears, 19_500.0),
    ] {
        let p = product(convention, 0.003);
        let mut s = state(20_000.0, 1.0, 3_000.0, 40.0);
        let mut losses = 0.0;
        let mut account = s.loan_owed() * s.inforce;
        for m in 1..=36 {
            s.policy_month = m;
            // Grow the AV a little so the reset moves both ways.
            s.account_value *= if m % 5 == 0 { 0.97 } else { 1.01 };
            let mut c = context(m, 0.2, surrender_charge);
            c.lapse_rate = 0.02;
            c.mortality_rate = 0.003;
            c.death_benefit = 100_000.0;
            let p_ = run(&steps, &mut s, &mut c, &p);
            account += p_.loan_interest + p_.loan_advanced
                - p_.loan_repaid
                - p_.loan_released_at_death
                - p_.loan_released_at_surrender
                - p_.loan_released_at_maturity;
            losses += p_.loan_loss;
            let asset = s.loan_owed() * s.inforce;
            close(account, asset);
            close(p_.loan_balance, asset);
        }
        assert_eq!(
            surrender_charge > 1_000.0,
            losses > 0.0,
            "losses only past the CSV"
        );
    }
}

/// The ruling on D-3: every path ends an overloan, the reserve projection's
/// included, which used to carry on overloaned (`Reported { overloan: false }`).
/// At 150% utilization the reset puts the loan past the AV, so the next month's
/// notice test fires.
#[test]
fn the_reserve_projection_also_ends_an_overloan() {
    let mortality = {
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        let rates: Vec<f64> = (20..=85)
            .flat_map(|_| (1..=102).map(|y| (0.001 * 1.05_f64.powi(y)).min(1.0)))
            .collect();
        let table = MortalityTable::new(rates, 20, 85, 102, 0);
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &table,
            &[],
        ))
    };
    let mut p = product(LoanInterestConvention::Advance, 0.003);
    let credit = p
        .cycle_steps
        .iter()
        .position(|s| *s == CycleStep::CreditInterest)
        .unwrap();
    p.cycle_steps
        .insert(credit + 1, CycleStep::MaintainPolicyLoan);
    let a = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_loan_utilization_rate(1.5);
    let inner = crate::InnerLoopConfig {
        valuations: Vec::new(),
        frequency: crate::InnerLoopFrequency::Annual,
        stochastic: None,
    };
    let engine = FlexibleProductEngine::new();
    let r = engine
        .project_ul_with_reserves(&p, &a, 1_000.0, &inner)
        .unwrap();
    let last = r.periods.last().unwrap();
    assert!(r.periods.len() < 24, "the projection ended early");
    assert!(last.overloan);
    assert_eq!(last.eom_inforce, 0.0);
}

/// Q-1 retired two `f64`s (`984 -> 968`), `MATH-5.3` (#297) boxed
/// `cg_detail` and `snapshot` (`968 -> 616`, saving another 352 bytes), and
/// `spec/va-rider-extensions` Phases 2–3 added 6 VA rider `f64`s (`616 -> 664`).
#[test]
fn the_period_gave_back_sixteen_bytes() {
    assert_eq!(std::mem::size_of::<MonthlyPeriod>(), 664);
}
