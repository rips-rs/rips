//! Integration tests for the premium-suspension behavior assumption (PR-2).
//!
//! Premium suspension is a "non-decrementing decrement": it scales the premium
//! remitted by the surviving full-pay share `paying_fraction(policy_year)`,
//! never the inforce count. These tests exercise the engine wiring end-to-end:
//!
//! - NFR-001: feature-on-but-inert (all-zero vector) == feature-off (None).
//! - T-014: premium is reduced by exactly `paying_fraction` per policy year.
//! - T-012: the two first-class modes — with `lapse_prevention` the suspended
//!   policy is saved by the minimum-to-survive floor; without it the policy
//!   lapses (the UL-as-term case).
//! - T-013: reduced premium can break an NLG funding test, with no special-case
//!   code (REQ-023c).

use actuarial_math::common::{RateTable, RateTableBuilder};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{
    charges::ExpenseCharges,
    engine::FlexibleProductEngine,
    engine_assumptions::FlexibleAssumptions,
    lapse_prevention::LapsePreventionConfig,
    nlg::NoLapseGuaranteeSpec,
    premium_suspension::PremiumSuspensionConfig,
    product::UniversalLifeProduct,
    product_config::NlgTestFrequency,
    types::{CycleStep, DeathBenefitOption},
};

// ============================================================================
// Shared fixtures
// ============================================================================

/// Low-mortality table so neither mortality nor lapse is the dominant decrement
/// — AV/premium dynamics drive the behavior under test.
fn low_mortality() -> MortalityAssumptionSet {
    let mut rates = Vec::new();
    for _issue_age in 20..=85 {
        for policy_year in 1..=60 {
            let base_rate = 0.0005 * (1.03_f64).powi(policy_year);
            rates.push(base_rate.min(1.0));
        }
    }
    let table = MortalityTable::new(rates, 20, 85, 60, 0);
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    MortalityAssumptionSet::new(precomputed)
}

/// A premium-paying UL product. The annual premium (2400, paid monthly = 200/mo)
/// exactly offsets the 200/mo flat charge, so at full pay the AV stays roughly
/// level and the policy survives. Under suspension the remitted premium shrinks
/// and the AV drains toward lapse — making suspension the cause of any lapse.
fn premium_paying_product() -> UniversalLifeProduct {
    UniversalLifeProduct::new("PS_TEST", 45, 100_000.0, 2400.0)
        .with_premium_mode(12)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(200.0))
}

/// Cumulative required-premium NLG schedule: `annual_required × policy_year`,
/// dimensioned `(Issue_Age, Policy_Year)` (mirrors the in-crate NLG fixture).
fn nlg_schedule(annual_required: f64) -> RateTable {
    let (issue_age_min, issue_age_max) = (25_u32, 85_u32);
    let (py_min, py_max) = (1_u32, 40_u32);
    let ages = (issue_age_max - issue_age_min + 1) as usize;
    let years = (py_max - py_min + 1) as usize;
    let mut rates = vec![0.0; ages * years];
    for a in 0..ages {
        for y in 0..years {
            rates[a * years + y] = annual_required * (y + 1) as f64;
        }
    }
    RateTableBuilder::new("ps_nlg_schedule")
        .add_dimension("Issue_Age", issue_age_min, issue_age_max)
        .add_dimension("Policy_Year", py_min, py_max)
        .build(rates)
        .unwrap()
}

/// A premium-funding GUL with an NLG that the full premium keeps funded.
fn nlg_product() -> UniversalLifeProduct {
    let mut product = UniversalLifeProduct::new("PS_NLG_TEST", 45, 500_000.0, 6000.0)
        .with_premium_mode(12)
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        .with_expense_charges(ExpenseCharges::new().with_per_policy(50.0));
    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        catch_up_allowed: false,
        test_frequency: NlgTestFrequency::Monthly,
        accumulate_with_interest: false,
        accumulation_rate_monthly: 0.0,
        schedule_table_name: "ps_nlg".to_string(),
        ..Default::default()
    });
    product
}

// ============================================================================
// NFR-001: feature-on-but-inert == feature-off
// ============================================================================

/// An all-zero suspension vector (`paying_fraction ≡ 1`) is identical to no
/// config at all — the regression-equivalence gate for the wiring.
#[test]
fn suspension_all_zero_vector_matches_none() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = premium_paying_product();

    let off = FlexibleAssumptions::new(&mortality, 0.0).with_max_months(60);
    let inert = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(60)
        .with_premium_suspension(PremiumSuspensionConfig {
            rates: vec![0.0; 10],
        });

    let proj_off = engine.project_ul(&product, &off, 2000.0).unwrap();
    let proj_inert = engine.project_ul(&product, &inert, 2000.0).unwrap();

    assert_eq!(proj_off.periods.len(), proj_inert.periods.len());
    for (a, b) in proj_off.periods.iter().zip(&proj_inert.periods) {
        assert_eq!(a.premium, b.premium, "premium differs at month {}", a.month);
        assert_eq!(
            a.eom_account_value, b.eom_account_value,
            "AV differs at month {}",
            a.month
        );
        assert_eq!(
            a.eom_inforce, b.eom_inforce,
            "inforce differs at month {}",
            a.month
        );
        // Both are unsuspended: share is the neutral 0.0 (None default == all-zero).
        assert_eq!(a.premium_suspended_share, 0.0);
        assert_eq!(b.premium_suspended_share, 0.0);
    }
}

// ============================================================================
// T-014: premium reduced by paying_fraction per policy year
// ============================================================================

/// With `rates = [0.0, 0.5]`, year 1 premium is unchanged and year 2 premium is
/// exactly half the full-pay premium. Mortality and lapse are premium-independent
/// and neither run lapses in the window, so the inforce path is identical between
/// runs and the premium ratio is exactly `paying_fraction`.
#[test]
fn suspension_reduces_premium_by_paying_fraction_per_duration() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = premium_paying_product();

    let base = FlexibleAssumptions::new(&mortality, 0.0).with_max_months(24);
    let susp = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(24)
        .with_premium_suspension(PremiumSuspensionConfig {
            rates: vec![0.0, 0.5],
        });

    let pb = engine.project_ul(&product, &base, 4000.0).unwrap();
    let ps = engine.project_ul(&product, &susp, 4000.0).unwrap();
    assert_eq!(pb.periods.len(), 24, "baseline should survive the window");
    assert_eq!(
        ps.periods.len(),
        24,
        "suspended run should survive the window"
    );

    for (i, (b, s)) in pb.periods.iter().zip(&ps.periods).enumerate() {
        let month = i + 1;
        let policy_year = month.div_ceil(12);
        if policy_year == 1 {
            assert!(
                (b.premium - s.premium).abs() < 1e-9,
                "year 1 month {month}: premium should be unchanged ({} vs {})",
                b.premium,
                s.premium
            );
            assert!(
                s.premium_suspended_share.abs() < 1e-12,
                "year 1 month {month}: suspended share should be 0, got {}",
                s.premium_suspended_share
            );
        } else {
            assert!(
                b.premium > 0.0,
                "baseline year-2 premium should be positive"
            );
            assert!(
                (s.premium - 0.5 * b.premium).abs() < 1e-6,
                "year 2 month {month}: expected half premium, got {} vs {}",
                s.premium,
                b.premium
            );
            assert!(
                (s.premium_suspended_share - 0.5).abs() < 1e-12,
                "year 2 month {month}: suspended share should be 0.5, got {}",
                s.premium_suspended_share
            );
        }
        // The baseline never suspends.
        assert!(b.premium_suspended_share.abs() < 1e-12);
    }
}

// ============================================================================
// T-012: the two first-class modes
// ============================================================================

/// Mode 1 — with `lapse_prevention`, a fully-suspended policy is kept in force
/// by the minimum-to-survive top-up ("resume only to save from lapsing").
#[test]
fn full_suspension_with_lapse_prevention_keeps_policy_in_force() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = premium_paying_product();

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(60)
        .with_premium_suspension(PremiumSuspensionConfig { rates: vec![1.0] })
        .with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: None,
        });

    let proj = engine.project_ul(&product, &assumptions, 2000.0).unwrap();

    assert_eq!(
        proj.periods.len(),
        60,
        "with the save floor a fully-suspended policy stays in force; ran {} months ({:?})",
        proj.periods.len(),
        proj.termination_reason
    );
    // Once the seed AV drains, the top-up funds the minimum to survive — the
    // floor binds because the scheduled premium is fully suspended.
    assert!(
        proj.periods.iter().any(|p| p.lapse_prevention_top_up > 0.0),
        "lapse-prevention top-up should fund the suspended policy"
    );
}

/// Mode 2 — without `lapse_prevention` (the default, off at all times), a
/// fully-suspended policy simply lapses: the UL-as-term case.
#[test]
fn full_suspension_without_lapse_prevention_lapses_like_term() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = premium_paying_product();

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(60)
        .with_premium_suspension(PremiumSuspensionConfig { rates: vec![1.0] });

    let proj = engine.project_ul(&product, &assumptions, 2000.0).unwrap();

    assert!(
        proj.periods.len() < 60,
        "fully-suspended UL with no save floor should lapse; ran {} months",
        proj.periods.len()
    );
    let reason = proj.termination_reason.as_deref().unwrap_or("(none)");
    assert!(
        reason.contains("Lapsed") || reason.contains("negative"),
        "expected a lapse termination, got: {reason}"
    );

    // Sanity: the same product survives at full pay, so the lapse above is
    // caused by the suspension, not the product design.
    let full_pay = FlexibleAssumptions::new(&mortality, 0.0).with_max_months(60);
    let proj_full = engine.project_ul(&product, &full_pay, 2000.0).unwrap();
    assert_eq!(
        proj_full.periods.len(),
        60,
        "full-pay product should survive the horizon"
    );
}

// ============================================================================
// T-013: suspension can break an NLG funding test (no special-casing, REQ-023c)
// ============================================================================

#[test]
fn suspension_breaks_nlg_funding_test() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = nlg_product();
    // Cumulative required = 300 × policy_year. The seed (100) pre-funds
    // `nlg_accumulated_value`, so a suspended (zero-premium) policy is stuck at
    // 100 and is underfunded from year 1, while the full premium keeps pace.
    let schedule = nlg_schedule(300.0);

    // Full pay accumulates premium and keeps the funding test passing.
    let full = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(36)
        .with_nlg_schedule(&schedule);
    let proj_full = engine.project_ul(&product, &full, 100.0).unwrap();
    assert!(
        proj_full.periods.iter().all(|p| p.nlg_active),
        "full premium should keep the NLG funding test passing"
    );

    // Suspending all premium accumulates nothing, so the funding test fails —
    // emergent from the reduced premium, no special-case code.
    let susp = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(36)
        .with_nlg_schedule(&schedule)
        .with_premium_suspension(PremiumSuspensionConfig { rates: vec![1.0] });
    let proj_susp = engine.project_ul(&product, &susp, 100.0).unwrap();
    assert!(
        proj_susp.periods.iter().any(|p| !p.nlg_active),
        "suspended premium should break the NLG funding test"
    );
}
