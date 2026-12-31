//! Uncollectable charges (actuary, 2026-09-29/30): charges the account value
//! cannot pay. The account value keeps the true negative balance; what it
//! owes is one pot, `max(−AV, 0)`, not split by charge. Collected charges —
//! what posts as income — never exceed what was paid in.
//!
//! - A month's charges are collected in their deduction order: the premium
//!   may cover only part of the COI, or not even the loads.
//! - A later premium first collects the pot, then pays the month's charges.
//! - A bucketed (IUL) fund carries what it owes as a deficit beside its
//!   buckets, so it goes negative too: without a no-lapse guarantee it lapses
//!   with no value.

use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::product::ProjectionItem;
use flexible_engine::{
    BasicNlgState, BasicNoLapseGuaranteeSpec, Charge, ChargeBasis, ChargeFrequency, CycleStep,
    FlexibleAssumptions, FlexibleProductEngine, MonthlyPeriod, PolicyState, UniversalLifeProduct,
    fund_bucket::{
        BucketVariant, BucketedAccountValue, ChargeDeductionStrategy, FixedHoldingBucket,
    },
};

const FACE: f64 = 100_000.0;
const EXPENSE: f64 = 40.0; // flat monthly charge
const LOAD: f64 = 0.05; // premium load

fn spec() -> BasicNoLapseGuaranteeSpec {
    BasicNoLapseGuaranteeSpec {
        period_months: 60,
        rate_table_name: None,
    }
}

fn product(guaranteed: bool) -> UniversalLifeProduct {
    let mut p = UniversalLifeProduct::new("UNCOLLECTABLE", 40, FACE, 0.0)
        .with_corridor_factor(1.0)
        .with_charges(vec![
            Charge::new("load", LOAD)
                .with_frequency(ChargeFrequency::PerPremium)
                .with_basis(ChargeBasis::PercentOfPremium),
            Charge::new("admin", EXPENSE).with_frequency(ChargeFrequency::Monthly),
        ])
        .with_maturity_age(65);
    if guaranteed {
        p.basic_nlg = Some(spec());
    }
    p
}

fn project(
    state: &PolicyState,
    product: &UniversalLifeProduct,
    premium: f64,
    months: u32,
) -> (Vec<MonthlyPeriod>, PolicyState) {
    let table = MortalityTable::new(vec![0.002; 66 * 100], 20, 85, 100, 0);
    let mortality = MortalityAssumptionSet::new(
        PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
    );
    let a = FlexibleAssumptions::new(&mortality, 0.0);
    FlexibleProductEngine::new()
        .project_reprojected_path_to_with(state, product, &a, premium, 1, months, None, None)
        .unwrap()
}

/// One month of a guaranteed policy, so a negative opening value stays in force.
fn month(state: PolicyState, premium: f64) -> (MonthlyPeriod, PolicyState) {
    let (path, end) = project(&state, &product(true), premium, 1);
    (path.into_iter().next().expect("in force"), end)
}

fn guaranteed(mut s: PolicyState) -> PolicyState {
    s.policy_month = 12;
    s.attained_age_months = 40 * 12 + 11;
    s.basic_nlg =
        BasicNlgState::for_policy(Some(&spec()), 40, FACE, Some(1.0), None, 0.0, 12).unwrap();
    s
}

fn state(account_value: f64) -> PolicyState {
    guaranteed(PolicyState::new_ul(account_value, FACE, 40))
}

/// Per contract; the month opens with one life.
fn per_life(p: &MonthlyPeriod, amount: f64) -> f64 {
    amount / p.bom_inforce
}

fn collected(p: &MonthlyPeriod, item: ProjectionItem) -> f64 {
    per_life(p, p.item_amount(item))
}

#[test]
fn a_month_that_runs_out_collects_what_there_was_in_deduction_order() {
    // 30 in the account and a 15 premium: the load and the admin charge are
    // collected, and the COI gets the 4.25 left.
    let (p, end) = month(state(30.0), 15.0);
    let load = LOAD * 15.0;
    let coi_collected = 30.0 + 15.0 - load - EXPENSE;
    let coi = per_life(&p, p.coi_charge);
    assert!(coi > coi_collected, "the COI is more than is left: {coi}");
    assert!((collected(&p, ProjectionItem::ExpenseCharges) - (load + EXPENSE)).abs() < 1e-9);
    assert!((collected(&p, ProjectionItem::CoiCharge) - coi_collected).abs() < 1e-9);
    // What went uncollected is exactly the negative account value.
    assert!((per_life(&p, p.coi_charge_shortfall) + end.account_value).abs() < 1e-9);
}

#[test]
fn a_premium_short_of_the_pot_leaves_even_the_loads_unpaid() {
    // Owed 60; a 30 premium collects 30 of the pot and nothing is left for
    // this month's load, admin or COI.
    let (p, end) = month(state(-60.0), 30.0);
    assert!((per_life(&p, p.uncollectable_charges_collected) - 30.0).abs() < 1e-9);
    assert_eq!(collected(&p, ProjectionItem::ExpenseCharges), 0.0);
    assert_eq!(collected(&p, ProjectionItem::CoiCharge), 0.0);
    assert!(end.account_value < -30.0);
}

#[test]
fn a_premium_collects_the_pot_before_this_month() {
    // Owed 60; a 1,000 premium collects it all, then every charge this month.
    let (p, end) = month(state(-60.0), 1_000.0);
    let load = LOAD * 1_000.0;
    assert!((per_life(&p, p.uncollectable_charges_collected) - 60.0).abs() < 1e-9);
    assert!((collected(&p, ProjectionItem::ExpenseCharges) - (load + EXPENSE)).abs() < 1e-9);
    assert!((collected(&p, ProjectionItem::CoiCharge) - per_life(&p, p.coi_charge)).abs() < 1e-9);
    assert!(end.account_value > 0.0);
}

#[test]
fn a_funded_month_collects_every_charge() {
    let (p, _) = month(state(5_000.0), 300.0);
    assert_eq!(p.coi_charge_shortfall, 0.0);
    assert_eq!(p.expense_charges_shortfall, 0.0);
    assert_eq!(p.uncollectable_charges_collected, 0.0);
}

fn iul(guarantee: bool, fixed: f64) -> (UniversalLifeProduct, PolicyState) {
    let product = product(guarantee).with_cycle_steps(CycleStep::standard_iul_cycle());
    let mut bav = BucketedAccountValue::new(ChargeDeductionStrategy::ProRata);
    bav.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
        value: fixed,
        credited_rate_annual: 0.0,
    }));
    let mut s = PolicyState::with_buckets(fixed, FACE, 40, bav);
    s.policy_month = 12;
    s.attained_age_months = 40 * 12 + 11;
    if guarantee {
        s = guaranteed(s);
    }
    (product, s)
}

#[test]
fn a_bucketed_fund_that_runs_short_without_a_guarantee_lapses_with_no_value() {
    // 30 in the buckets and no premium: the 40 admin and the COI exceed it,
    // the fund goes negative, and the next month opens lapsed.
    let (product, s) = iul(false, 30.0);
    let (path, end) = project(&s, &product, 0.0, 12);
    assert_eq!(
        path.len(),
        1,
        "month 12 runs; month 13 opens negative and lapses"
    );
    assert!(
        end.account_value < 0.0,
        "the deficit shows: {}",
        end.account_value
    );
    assert!(end.bucket_deficit > 0.0);
}

#[test]
fn a_guaranteed_bucketed_fund_carries_its_deficit_and_a_premium_repays_it_first() {
    let (product, s) = iul(true, 30.0);
    // The first month pays the $1 Minimum Monthly Premium but runs short; the
    // guarantee keeps it in force.
    let (path, end) = project(&s, &product, 1.0, 1);
    let owed = end.bucket_deficit;
    assert!(owed > 0.0 && (end.account_value + owed).abs() < 1e-9);
    assert_eq!(path.len(), 1);
    // A premium collects the deficit before any of it reaches a bucket.
    let (p, after) = {
        let (path, after) = project(&end, &product, 1_000.0, 1);
        (path.into_iter().next().unwrap(), after)
    };
    assert!((per_life(&p, p.uncollectable_charges_collected) - owed).abs() < 1e-9);
    assert_eq!(after.bucket_deficit, 0.0);
    assert!(after.account_value > 0.0);
}
