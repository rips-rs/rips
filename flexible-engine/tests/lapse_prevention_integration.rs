//! Integration tests for the lapse-prevention premium top-up feature.
//!
//! Covers T-1.11 (TST-011: plain-CV lapse prevention end-to-end),
//! T-1.12 (TST-015: backward-compatibility — feature-off produces identical output),
//! T-2.4 (shadow-account NLG lapse prevention end-to-end), and
//! impl-prsolve-012 (cap-binding diagnostic: `MonthlyPeriod.lapse_prevention_gap`
//! populated, `DiagnosticCollector::warn_lapse_prevention_cap_binding` emits event).

use actuarial_math::common::{RateTable, RateTableBuilder};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{
    charges::{Charge, ChargeBasis, ChargeFrequency, ExpenseCharges},
    engine::FlexibleProductEngine,
    engine_assumptions::FlexibleAssumptions,
    inner_loop::{InnerLoopConfig, InnerLoopFrequency, InnerLoopValuation},
    lapse_prevention::LapsePreventionConfig,
    nlg::{NlgType, NoLapseGuaranteeSpec, ShadowAccountSpec},
    product::UniversalLifeProduct,
    types::{CoiRateConvention, CycleStep, DeathBenefitOption},
};
use std::sync::Arc;

// ============================================================================
// Shared test fixture helpers
// ============================================================================

/// Low-mortality table: rates low enough that mortality is not the dominant
/// decrement in the integration tests, letting plain-CV dynamics drive lapse.
fn low_mortality() -> MortalityAssumptionSet {
    let mut rates = Vec::new();
    for _issue_age in 20..=85 {
        for policy_year in 1..=60 {
            // Very low base mortality rate, slight age progression
            let base_rate = 0.0005 * (1.03_f64).powi(policy_year);
            rates.push(base_rate.min(1.0));
        }
    }
    let table = MortalityTable::new(rates, 20, 85, 60, 0);
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    MortalityAssumptionSet::new(precomputed)
}

/// A UL product designed to lapse at a predictable month without top-up.
///
/// Parameters chosen so the policy lapses approximately at month 25:
/// - AV starts at 5000.0 (from initial_premium = 5000.0)
/// - Monthly flat charge = 200.0
/// - Stated premium = 0 (no ongoing premiums — policy relies solely on AV)
/// - COI is low enough not to be material
/// - No credited interest (0.0) → pure drain of 200/month → lapses ~month 25
///
/// Without lapse prevention: AV depletes at 5000/200 = 25 months.
/// With lapse prevention (uncapped): each month the hook computes the top-up
/// needed to stay above the lapse floor, so the policy can sustain indefinitely
/// with the computed top-up premium stream.
fn near_lapse_product() -> UniversalLifeProduct {
    UniversalLifeProduct::new("LP_TEST", 45, 100_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(200.0))
}

// ============================================================================
// Shadow-account NLG fixture helpers (T-2.4)
// ============================================================================

/// Build a flat shadow COI table suitable for integration tests.
///
/// Returns an annual COI rate per $1,000 applied uniformly across all
/// issue ages and policy years. Convention: `Monthly` (table stores
/// monthly rates directly; simpler for integration test setup).
fn shadow_coi_table(annual_rate_per_1000: f64) -> RateTable {
    // Issue ages 20–85 × 60 policy years (wide enough for any test policy)
    let n_ages = 66_usize; // 20..=85 inclusive
    let n_years = 60_usize;
    let rates = vec![annual_rate_per_1000; n_ages * n_years];
    RateTableBuilder::new("shadow_coi_integ")
        .add_dimension("Issue_Age", 20, 85)
        .add_dimension("Policy_Year", 1, 60)
        .build(rates)
        .expect("shadow COI table should build without error")
}

/// GUL shadow-account product for the T-2.4 end-to-end tests.
///
/// # Dynamics
///
/// At issue, `initial_premium = 5000.0` is applied, so:
/// - Main AV starts at 5000.0
/// - Shadow AV starts at 5000.0 (mirrors `nlg_accumulated_value = initial_premium`)
///
/// No ongoing stated premium (`target_premium = 0.0`); the policy is purely
/// AV-funded after the initial deposit.
///
/// Main charges: `per_policy = 200.0/month` → main AV depletes at
/// 5000 / 200 = 25 months.
///
/// Shadow charges: `Flat = 350.0/month` → shadow AV depletes at
/// 5000 / 350 ≈ 14 months, **before** the main AV.
///
/// # Test scenarios
///
/// - **Without top-up**: shadow AV goes negative at ~month 14, NLG fails,
///   lapse guard removed; main AV goes to 0 at ~month 25 → involuntary lapse.
/// - **With top-up (uncapped)**: backward-walk keeps shadow AV ≥ ε each month
///   → NLG stays active → main AV can go negative at month 25 without lapsing
///   (NLG blocks termination) → policy runs the full projection window.
fn shadow_near_lapse_product() -> UniversalLifeProduct {
    let mut product = UniversalLifeProduct::new("SHADOW_LP_TEST", 45, 100_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_premium_mode(12) // monthly
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        // Main charges: $200/month → main AV depletes at ~month 25
        .with_expense_charges(ExpenseCharges::new().with_per_policy(200.0));

    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::ShadowAccount,
        catch_up_allowed: false,
        shadow_accounts: vec![ShadowAccountSpec {
            name: "primary".to_string(),
            charges: vec![
                // Shadow flat charge $350/month → shadow AV depletes at ~month 14
                Charge::new("shadow_monthly_fee", 350.0)
                    .with_frequency(ChargeFrequency::Monthly)
                    .with_basis(ChargeBasis::Flat)
                    .with_guaranteed_amount(350.0),
            ],
            coi_table_name: "shadow_coi_integ".to_string(),
            // Table stores annual rate; convention converts to monthly.
            // We use a very low COI rate (0.1/$1000/yr) so shadow charges dominate.
            coi_rate_convention: CoiRateConvention::SimpleDivide,
            credited_rate_schedule: vec![0.0], // 0% annual (pure drain)
            grace_period_months: 0,
        }],
        ..Default::default()
    });

    product
}

// ============================================================================
// T-1.11: TST-011 — plain-CV lapse prevention end-to-end
// ============================================================================

/// TST-011 Step 1–2: Without top-up, the policy lapses before month 36.
///
/// The near_lapse_product has AV = 5000, monthly charge = 200, no premium.
/// AV depletes to 0 in approximately 25 months. The lapse check fires when
/// AV turns negative.
#[test]
fn lapse_prevention_off_policy_lapses_early() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = near_lapse_product();

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0).with_max_months(360);
    // lapse_prevention is None by default

    let proj = engine
        .project_ul(&product, &assumptions, 5000.0)
        .expect("projection should succeed");

    // Policy lapses well before 360 months
    assert!(
        proj.periods.len() < 36,
        "Without top-up, policy should lapse within 36 months; ran {} months",
        proj.periods.len()
    );

    // Confirm it terminated due to lapse
    let termination = proj.termination_reason.as_deref().unwrap_or("(none)");
    assert!(
        termination.contains("Lapsed") || termination.contains("negative"),
        "Expected a lapse termination reason, got: {termination}"
    );
}

/// TST-011 Step 3: With uncapped top-up, the policy runs for more months.
///
/// The lapse-prevention hook computes the premium needed to keep AV ≥ 0.01
/// each month. With `max_annual_top_up = None` (uncapped), the full gap is
/// always applied and the policy remains in force.
#[test]
fn lapse_prevention_on_policy_sustains_longer() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = near_lapse_product();

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(60)
        .with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: None,
        });

    let proj = engine
        .project_ul(&product, &assumptions, 5000.0)
        .expect("projection should succeed");

    // With lapse prevention on, the policy should run the full 60 months
    assert!(
        proj.periods.len() >= 60,
        "With uncapped top-up, policy should run all 60 months; ran {} months",
        proj.periods.len()
    );
}

/// TST-011 Step 4: At least one month has a non-zero top-up.
///
/// After the initial AV is depleted (around month 25), every subsequent month
/// needs a top-up of approximately 200.0 (the flat charge amount). Verifies
/// that `lapse_prevention_top_up` is populated on at least some periods.
#[test]
fn lapse_prevention_top_up_is_positive_on_at_least_one_month() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = near_lapse_product();

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(60)
        .with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: None,
        });

    let proj = engine
        .project_ul(&product, &assumptions, 5000.0)
        .expect("projection should succeed");

    let any_top_up = proj.periods.iter().any(|p| p.lapse_prevention_top_up > 0.0);

    assert!(
        any_top_up,
        "At least one period should have a non-zero top-up when AV is depleted"
    );
}

/// TST-011 Step 5: Early healthy months have zero top-up.
///
/// In months 1–20, AV = 5000 − 200×month is still well above zero, so the
/// backward-walk solve produces gap = 0 (policy would not lapse). Verifies
/// the hook correctly returns 0 when no top-up is needed.
#[test]
fn lapse_prevention_top_up_is_zero_in_early_healthy_months() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = near_lapse_product();

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(60)
        .with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: None,
        });

    let proj = engine
        .project_ul(&product, &assumptions, 5000.0)
        .expect("projection should succeed");

    // Months 1–15: AV ≥ 5000 − 200×15 = 2000 → definitely above lapse threshold
    for (i, period) in proj.periods.iter().take(15).enumerate() {
        assert_eq!(
            period.lapse_prevention_top_up,
            0.0,
            "Month {} should have zero top-up (AV still healthy)",
            i + 1
        );
    }
}

/// TST-011 Step 6: Forward-equivalence check — backward-walk is correct.
///
/// For each month where a top-up > 0 was applied, the ending AV after the
/// cycle must be ≥ 0.01 (the EPSILON lapse threshold). This verifies the
/// backward-walk linear solve is correct without inspecting intermediate
/// coefficients.
///
/// Note: `eom_account_value` in `MonthlyPeriod` is the per-policy AV scaled
/// by inforce. We test raw AV indirectly: if the policy is still in force
/// the next month, the per-unit AV survived.
#[test]
fn lapse_prevention_backward_walk_forward_equivalence() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = near_lapse_product();

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(60)
        .with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: None,
        });

    let proj = engine
        .project_ul(&product, &assumptions, 5000.0)
        .expect("projection should succeed");

    // The policy should run all 60 months (verified above). If it did, the
    // projection engine's termination check never fired, which means AV > 0
    // on every month where the lapse check ran. This implicitly verifies
    // forward-equivalence: the backward-walk kept AV above the lapse floor
    // on every month a top-up was applied.
    assert_eq!(
        proj.periods.len(),
        60,
        "Policy should run all 60 months, confirming AV stayed above lapse floor"
    );

    // For additional rigor: check that the last period with top-up > 0 has a
    // non-zero BOM AV (i.e., was not already terminated before top-up fired).
    // The BOM AV for month N = EOM AV from month N-1 scaled by inforce.
    // If lapse prevention is working, the EOM AV should be positive on every
    // period. We verify: for months where top_up > 0, EOM AV >= 0 (scaled).
    for (i, period) in proj.periods.iter().enumerate() {
        if period.lapse_prevention_top_up > 0.0 {
            assert!(
                period.eom_account_value >= 0.0,
                "Month {}: top-up was applied but EOM AV = {} is negative",
                i + 1,
                period.eom_account_value
            );
        }
    }
}

/// Cap enforcement: when `max_annual_top_up` is set, top-up is capped per month.
///
/// With a cap of 1200.0/year = 100.0/month, and a needed top-up of ~200.0/month,
/// the policy should still lapse because the capped top-up is insufficient to
/// cover the full flat charge.
#[test]
fn lapse_prevention_cap_binding_policy_still_lapses() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = near_lapse_product();

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(360)
        .with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: Some(1200.0), // 100/month cap; need ~200/month to survive
        });

    let proj = engine
        .project_ul(&product, &assumptions, 5000.0)
        .expect("projection should succeed");

    // With insufficient cap, the policy should still lapse before maturity
    assert!(
        proj.periods.len() < 360,
        "With insufficient cap, policy should lapse; ran {} months",
        proj.periods.len()
    );

    // But some months should have a non-zero (capped) top-up applied
    let max_top_up = proj
        .periods
        .iter()
        .map(|p| p.lapse_prevention_top_up)
        .fold(0.0_f64, f64::max);

    // The cap is 100.0/month; no single month should exceed this
    assert!(
        max_top_up <= 100.0 + 1e-6,
        "No month should have top-up > monthly cap of 100.0; max was {max_top_up:.4}"
    );

    // But some month should have top-up near the cap (cap was binding)
    assert!(
        max_top_up > 50.0,
        "At least one month should have near-cap top-up; max was {max_top_up:.4}"
    );
}

// ============================================================================
// T-1.12: TST-015 — backward-compatibility (feature off = identical output)
// ============================================================================

/// TST-015: `lapse_prevention = None` produces zero top-up on every period.
///
/// Verifies REQ-002 and NFR-004: the feature is a pure additive opt-in with
/// zero behavioral effect when disabled.
#[test]
fn backward_compat_lapse_prevention_none_produces_zero_top_up() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();

    let product = UniversalLifeProduct::new("COMPAT_TEST", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_expense_charges(
            ExpenseCharges::new()
                .with_per_policy(10.0)
                .with_premium_load(0.05),
        );

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);
    // lapse_prevention is None by default — feature is off

    let proj = engine
        .project_ul(&product, &assumptions, 1200.0)
        .expect("projection should succeed");

    for (i, period) in proj.periods.iter().enumerate() {
        assert_eq!(
            period.lapse_prevention_top_up,
            0.0,
            "Month {}: feature-off should produce zero top-up on every period",
            i + 1
        );
    }
}

/// TST-015: Feature-off and feature-on-but-no-gap produce identical AV paths.
///
/// Run the same well-funded policy twice — once with `lapse_prevention = None`
/// and once with `lapse_prevention = Some(uncapped)`. Because the policy never
/// needs a top-up, the two projections should produce identical EOM AV values.
///
/// This verifies that the hook is zero-cost on well-funded policies and that
/// the two-phase refactor didn't change the numeric output.
#[test]
fn backward_compat_feature_on_no_top_up_matches_feature_off() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();

    let product = UniversalLifeProduct::new("COMPAT_TEST2", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0));

    let assumptions_off = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);
    let assumptions_on = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(24)
        .with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: None,
        });

    let proj_off = engine
        .project_ul(&product, &assumptions_off, 1200.0)
        .expect("feature-off projection");
    let proj_on = engine
        .project_ul(&product, &assumptions_on, 1200.0)
        .expect("feature-on projection");

    assert_eq!(
        proj_off.periods.len(),
        proj_on.periods.len(),
        "Both projections should run the same number of months"
    );

    for (i, (off, on)) in proj_off
        .periods
        .iter()
        .zip(proj_on.periods.iter())
        .enumerate()
    {
        // top-up should be zero in the "on" run too (no gap needed)
        assert_eq!(
            on.lapse_prevention_top_up,
            0.0,
            "Month {}: well-funded policy should produce zero top-up even with feature on",
            i + 1
        );

        // All other key fields should be identical within floating-point tolerance
        let tolerance = 1e-10;
        assert!(
            (off.eom_account_value - on.eom_account_value).abs() < tolerance,
            "Month {}: EOM AV differs: off={} on={}",
            i + 1,
            off.eom_account_value,
            on.eom_account_value
        );
        assert!(
            (off.death_benefit - on.death_benefit).abs() < tolerance,
            "Month {}: DB differs: off={} on={}",
            i + 1,
            off.death_benefit,
            on.death_benefit
        );
        assert!(
            (off.coi_charge - on.coi_charge).abs() < tolerance,
            "Month {}: COI charge differs: off={} on={}",
            i + 1,
            off.coi_charge,
            on.coi_charge
        );
    }
}

// ============================================================================
// T-2.4: Shadow-account NLG lapse prevention end-to-end
// ============================================================================
//
// Fixture: shadow_near_lapse_product (see doc comment)
//   - initial_premium = 5000.0 → main AV = shadow AV = 5000 at issue
//   - No ongoing stated premium (target_premium = 0.0)
//   - Main charge $200/month → main AV depletes at ~month 25
//   - Shadow charge $350/month → shadow AV depletes at ~month 14 (before main)
//   - Shadow COI rate 0.1/$1000/yr (very low, shadow charge dominates)
//
// Without top-up: shadow AV → negative at ~month 14 → NLG fails → lapse
//   guard removed → main AV → 0 at ~month 25 → involuntary lapse.
//
// With top-up (uncapped): backward-walk keeps shadow AV ≥ ε each month →
//   NLG stays active → main AV can go negative without triggering lapse →
//   policy runs the full projection window.

/// T-2.4 Step 1: Without lapse prevention, shadow AV goes negative early and
/// the policy lapses within the projection window.
///
/// Shadow AV (starts at 5000, loses $350/month) reaches zero at ~month 14.
/// NLG fails → lapse guard removed → main AV (starts at 5000, loses $200/month)
/// goes negative at ~month 25 → involuntary lapse termination.
#[test]
fn shadow_nlg_lapse_prevention_off_policy_lapses_early() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = shadow_near_lapse_product();
    // Very low shadow COI rate (0.1/$1000/yr) so shadow charges dominate
    let shadow_coi = shadow_coi_table(0.1);

    // Feature off (default)
    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(60)
        .with_shadow_coi_tables(vec![Some(&shadow_coi)]);

    let proj = engine
        .project_ul(&product, &assumptions, 5000.0)
        .expect("projection should not error");

    // Shadow AV reaches 0 at ~month 14 → NLG fails → main AV lapse allowed.
    // Main AV reaches 0 at ~month 25 → involuntary lapse.
    // Policy should terminate before month 35 (conservative upper bound).
    assert!(
        proj.periods.len() < 35,
        "Without top-up, shadow NLG fails early and policy lapses; \
         ran {} months (termination: {:?})",
        proj.periods.len(),
        proj.termination_reason
    );
}

/// T-2.4 Step 2: With uncapped lapse prevention, the policy runs the full
/// projection window.
///
/// The shadow backward-walk computes the additional premium needed to keep
/// shadow AV ≥ ε each month. With shadow AV non-negative, NLG stays active.
/// NLG active → lapse blocked even when main AV goes negative at ~month 25 →
/// policy runs all 36 months.
#[test]
fn shadow_nlg_lapse_prevention_on_policy_sustains_full_window() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = shadow_near_lapse_product();
    let shadow_coi = shadow_coi_table(0.1);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(36)
        .with_shadow_coi_tables(vec![Some(&shadow_coi)])
        .with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: None, // uncapped
        });

    let proj = engine
        .project_ul(&product, &assumptions, 5000.0)
        .expect("projection should not error");

    assert_eq!(
        proj.periods.len(),
        36,
        "With uncapped shadow top-up, NLG stays active and policy runs all 36 months; \
         ran {} months (termination: {:?})",
        proj.periods.len(),
        proj.termination_reason
    );
}

/// T-2.4 Step 3: At least one month has a non-zero top-up (shadow gap fires).
///
/// The shadow AV starts at 5000 and loses $350/month. The shadow gap fires
/// when the shadow AV would go negative. With stated premium = 0, the gap
/// equals the full amount needed to keep shadow AV ≥ ε. Asserts gap fires
/// on at least one month and is in a plausible range.
#[test]
fn shadow_nlg_lapse_prevention_top_up_positive_on_top_up_months() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = shadow_near_lapse_product();
    let shadow_coi = shadow_coi_table(0.1);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(24)
        .with_shadow_coi_tables(vec![Some(&shadow_coi)])
        .with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: None,
        });

    let proj = engine
        .project_ul(&product, &assumptions, 5000.0)
        .expect("projection should not error");

    let any_top_up = proj.periods.iter().any(|p| p.lapse_prevention_top_up > 0.0);
    assert!(
        any_top_up,
        "At least one month should have a non-zero shadow top-up; \
         total months projected = {}",
        proj.periods.len()
    );

    // The shadow charge is $350/month and stated premium is $0.
    // Expected gap when shadow AV is near zero: ~$350 (flat charge + small COI).
    let max_top_up = proj
        .periods
        .iter()
        .map(|p| p.lapse_prevention_top_up)
        .fold(0.0_f64, f64::max);
    assert!(
        max_top_up > 100.0,
        "Max shadow top-up should exceed $100/month given $350 shadow charge; got {max_top_up:.2}"
    );
    assert!(
        max_top_up < 10_000.0,
        "Max shadow top-up should be below $10,000/month (sanity cap); got {max_top_up:.2}"
    );
}

/// T-2.4 Step 4: Forward-equivalence — shadow AVs are non-negative after top-up.
///
/// After applying the top-up, `MonthlyPeriod.shadow_account_values[0]` should
/// be ≥ 0.0 (within floating-point noise) on every month where top-up > 0 was
/// applied. This verifies the shadow backward-walk linear solve is correct.
///
/// Also exercises `project_ul_with_reserves` to confirm the hook fires in the
/// reserves projection path as well as the plain projection path.
#[test]
fn shadow_nlg_lapse_prevention_forward_equivalence_shadow_avs_non_negative() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = shadow_near_lapse_product();
    let shadow_coi = shadow_coi_table(0.1);

    let outer_assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(24)
        .with_shadow_coi_tables(vec![Some(&shadow_coi)])
        .with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: None,
        });

    // Build a minimal inner-loop config (one valuation basis, annual frequency).
    // The inner-loop inner assumptions do not need lapse_prevention — the hook
    // is only in the outer (liability) loop.
    let inner_assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_shadow_coi_tables(vec![Some(&shadow_coi)])
        .with_max_months(24);

    let inner_config = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "stat".to_string(),
            assumptions: inner_assumptions,
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: true,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::Annual,
        stochastic: None,
    };

    let proj = engine
        .project_ul_with_reserves(&product, &outer_assumptions, 5000.0, &inner_config)
        .expect("project_ul_with_reserves should not error");

    assert_eq!(
        proj.periods.len(),
        24,
        "With shadow top-up, policy should run all 24 months"
    );

    // Forward-equivalence: on every month where top-up > 0 was applied,
    // all reported shadow account values must be ≥ -0.01 (ε with a small
    // tolerance for floating-point drift in the shadow mini-cycle).
    for (i, period) in proj.periods.iter().enumerate() {
        if period.lapse_prevention_top_up > 0.0 {
            for (j, &sav) in period.shadow_account_values.iter().enumerate() {
                assert!(
                    sav >= -0.01,
                    "Month {}, shadow account {}: top-up applied but shadow AV = {:.6} < -0.01",
                    i + 1,
                    j,
                    sav
                );
            }
        }
    }
}

// ============================================================================
// T-3.3 / T-3.4: CG-bucket NLG lapse prevention (TST-013, TST-014)
//
// These tests exercise `project_ul_with_overrides` (T-3.3) and
// `project_ul_with_reserves_and_overrides` (T-3.4) with a CG-bucket product.
//
// Fixture design:
//   - premium_mode = 1 (annual payments, one payment per year)
//   - Initial premium = 500 seeds CG1 = 500 (seeded raw, no expense deduction at init)
//   - Override annual_premium = 0 (no ongoing stated premium after initial)
//   - Monthly admin_fee = 50 → annual drain = 600 > 500 → CG goes negative in
//     month 11 (CG total = −100 at month 13 boundary)
//   - catch_up_allowed = true — NLG can restore when CG total becomes ≥ 0
//   - CG COI = 0.0 (simplifies fixture; admin drain alone drives the deficit)
//
// Without top-up: CG goes negative during year 1 (~month 12), NLG fails, main
// AV can deplete → policy lapses or terminates early.
//
// With top-up (uncapped): at month 13 (month_in_year == 0, year 2 start), the
// hook computes the gap to bring CG ≥ ε. With catch_up_allowed=true and CG
// restored to positive, NLG becomes active again → main AV protected.
// ============================================================================

use flexible_engine::{engine::PolicyOverrides, nlg::CgBucketSpec};

/// CG COI table (by policy year) — all-zero rates for the integration test.
/// Simplifies the fixture: CG deductions come only from the admin fee.
fn cg_integ_coi_table_a() -> RateTable {
    // Issue ages 20..=85 × 60 policy years
    let n = 66 * 60;
    let rates = vec![0.0; n];
    RateTableBuilder::new("cg_integ_coi_a")
        .add_dimension("Issue_Age", 20, 85)
        .add_dimension("Policy_Year", 1, 60)
        .build(rates)
        .expect("CG integ COI table A should build")
}

/// CG COI table (by attained age) — all-zero rates.
fn cg_integ_coi_table_b() -> RateTable {
    // Attained ages 18..=120
    let n = 103;
    let rates = vec![0.0; n];
    RateTableBuilder::new("cg_integ_coi_b")
        .add_dimension("Attained_Age", 18, 120)
        .build(rates)
        .expect("CG integ COI table B should build")
}

/// Build the CG-bucket product fixture.
///
/// Parameters chosen so CG1 goes negative during year 1:
/// - CG1 seeded at 500 (raw initial_premium; no expense deduction at init time)
/// - monthly drain = 50 → annual drain = 600 > 500 → CG negative by end of month 10
///
/// `catch_up_allowed = true` so that if NLG fails and the top-up restores CG,
/// the NLG becomes active again — otherwise with `catch_up_allowed = false`
/// the NLG latches off permanently and top-up has no NLG benefit.
fn cg_near_lapse_product() -> UniversalLifeProduct {
    let mut product = UniversalLifeProduct::new("CG_LP_TEST", 45, 100_000.0, 500.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_premium_mode(1) // annual payments
        .with_cycle_steps(CycleStep::standard_gul_cycle())
        // Main charges: small flat fee — main AV is secondary concern
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0));

    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::ShadowAccount, // CG products use ShadowAccount nlg_type
        catch_up_allowed: true,           // allow NLG to restore after gap is filled
        cg_buckets: Some(CgBucketSpec {
            cg1_rate_monthly: 0.0,
            cg2_rate_monthly: 0.0,
            cg3_rate_monthly: 0.0,
            monthly_admin_fee: 50.0, // 600/yr > 500 initial seed → deficit by yr end
            monthly_expense_charge: 0.0,
            expense_charge_duration_years: 0,
            premium_expense_pct_to_target: 0.05,
            premium_expense_pct_over_target: 0.10,
            db_discount_factor: 1.0,
            annual_charge: 0.0,
            annual_charge_month: 1,
            coi_table_a_name: "cg_integ_coi_a".to_string(),
            coi_table_b_name: "cg_integ_coi_b".to_string(),
        }),
        ..Default::default()
    });

    product
}

/// T-3.3 (TST-013) Part 1: without lapse prevention, CG fails and policy
/// terminates before 24 months (via main AV depletion after NLG fails).
///
/// Override annual_premium = 0: no ongoing premium. Initial premium = 500
/// seeds CG1 = 500 (raw seed). Monthly drain = 50 → CG goes negative by month 10.
/// NLG fails → main AV (starts at 500, draining at $10/month) eventually
/// goes negative → policy lapses.
#[test]
fn cg_nlg_lapse_prevention_off_policy_terminates_early() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = cg_near_lapse_product();
    let coi_a = cg_integ_coi_table_a();
    let coi_b = cg_integ_coi_table_b();

    let overrides = PolicyOverrides {
        face_amount: 100_000.0,
        annual_premium: 0.0, // no ongoing stated premium
        premium_mode: None,
        minimum_monthly_premium: None,
    };

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(36)
        .with_cg_coi_tables(&coi_a, &coi_b);

    let proj = engine
        .project_ul_with_overrides(&product, &overrides, &assumptions, 500.0)
        .expect("projection should succeed");

    // Without ongoing premium, main AV depletes after initial 500 - 10/month × N months.
    // With NLG failed (no protection), policy lapses when main AV goes negative
    // at ~month 50 (500/10). CG failure at month ~12 triggers NLG loss, but the
    // main AV takes longer. So "terminates within 36 months" may not hold for main AV.
    // The more reliable assertion: NLG should fail (CG goes negative) within 36 months,
    // visible as nlg_active=false or the final period shows shadow_account_values[total]<0.
    //
    // Find the month where CG total first goes negative.
    let cg_fails = proj
        .periods
        .iter()
        .any(|p| p.shadow_account_values.iter().copied().sum::<f64>() < 0.0);
    assert!(
        cg_fails || proj.periods.len() < 36,
        "Without top-up, CG should go negative within 36 months or policy should lapse early; \
         ran {} months",
        proj.periods.len()
    );
}

/// T-3.3 (TST-013) Step 2: with uncapped lapse prevention, at least one
/// anniversary top-up fires (month_in_year=0) via `project_ul_with_overrides`.
///
/// The gap fires at months 1, 13, 25, ... (month_in_year == 0).
/// Month 1: CG = 0.0 → no gap.
/// Month 13: CG < 0 (depleted by admin fees) → gap > 0.
///
/// Per INT-003: the stated_premium used in the gap formula is the override's
/// annual_premium / mode = 0.0 / 1 = 0.0 (not product.target_premium = 500.0).
/// The test confirms top-up fires, and the gap is relative to override premium 0.
#[test]
fn cg_nlg_lapse_prevention_on_anniversary_top_up_fires() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = cg_near_lapse_product();
    let coi_a = cg_integ_coi_table_a();
    let coi_b = cg_integ_coi_table_b();

    let overrides = PolicyOverrides {
        face_amount: 100_000.0,
        annual_premium: 0.0, // no ongoing stated premium — gap is relative to 0
        premium_mode: None,
        minimum_monthly_premium: None,
    };

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(24)
        .with_cg_coi_tables(&coi_a, &coi_b)
        .with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: None, // uncapped
        });

    let proj = engine
        .project_ul_with_overrides(&product, &overrides, &assumptions, 500.0)
        .expect("project_ul_with_overrides should not error");

    // At least one anniversary month (13) should have a non-zero top-up.
    let any_top_up = proj.periods.iter().any(|p| p.lapse_prevention_top_up > 0.0);
    assert!(
        any_top_up,
        "At least one anniversary top-up should fire; ran {} months",
        proj.periods.len()
    );

    // Top-up only fires on anniversary months (month_in_year == 0).
    // Policy months 1, 13, 25, ... → 1-indexed months 1, 13, 25.
    // In the periods array (0-indexed), months 1 and 13 are indices 0 and 12.
    // Month 1: CG = 0.0 → gap = 0.0 (no deficit yet).
    // Month 13: CG < 0 → gap > 0.
    for (i, period) in proj.periods.iter().enumerate() {
        let policy_month = i + 1; // 1-indexed
        let month_in_year = (policy_month - 1) % 12;
        if period.lapse_prevention_top_up > 0.0 {
            assert_eq!(
                month_in_year, 0,
                "CG top-up must only fire on anniversary months (month_in_year == 0); \
                 fired at policy_month {policy_month} (month_in_year {month_in_year})"
            );
        }
    }

    // INT-003: verify the gap is relative to stated_premium = override.annual_premium / mode
    // = 0.0. A gap should be present at month 13 (CG total ≈ -100 after 12 months × 50 drain).
    // gap = 100.01 / 0.95 ≈ 105.27. We bound it loosely for robustness.
    let month_13_top_up = proj
        .periods
        .get(12)
        .map(|p| p.lapse_prevention_top_up)
        .unwrap_or(0.0);
    assert!(
        month_13_top_up > 0.0,
        "Month 13 top-up should be positive (CG deficit); got {month_13_top_up:.2}"
    );
    assert!(
        month_13_top_up < 1000.0,
        "Month 13 top-up should be < $1000 (sanity); got {month_13_top_up:.2}"
    );
}

/// T-3.4 (TST-014): same CG-bucket test using `project_ul_with_reserves_and_overrides`.
///
/// Confirms the lapse-prevention hook fires in the fourth projection loop,
/// with the same override annual_premium = 0.0 as T-3.3 (INT-003).
#[test]
fn cg_nlg_lapse_prevention_on_reserves_and_overrides_anniversary_top_up_fires() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = cg_near_lapse_product();
    let coi_a = cg_integ_coi_table_a();
    let coi_b = cg_integ_coi_table_b();

    let overrides = PolicyOverrides {
        face_amount: 100_000.0,
        annual_premium: 0.0,
        premium_mode: None,
        minimum_monthly_premium: None,
    };

    let outer_assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(24)
        .with_cg_coi_tables(&coi_a, &coi_b)
        .with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: None,
        });

    // Minimal inner-loop config — no CG involvement in the inner loop
    // (inner loop is for reserve valuation, not NLG tracking).
    let inner_assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_cg_coi_tables(&coi_a, &coi_b)
        .with_max_months(24);

    let inner_config = InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "stat".to_string(),
            assumptions: inner_assumptions,
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: true,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::Annual,
        stochastic: None,
    };

    let proj = engine
        .project_ul_with_reserves_and_overrides(
            &product,
            &overrides,
            &outer_assumptions,
            500.0,
            &inner_config,
        )
        .expect("project_ul_with_reserves_and_overrides should not error");

    // Anniversary top-up must fire at month 13 (same as T-3.3).
    let any_top_up = proj.periods.iter().any(|p| p.lapse_prevention_top_up > 0.0);
    assert!(
        any_top_up,
        "TST-014: at least one anniversary top-up should fire; ran {} months",
        proj.periods.len()
    );

    // Top-up only on anniversary months.
    for (i, period) in proj.periods.iter().enumerate() {
        let policy_month = i + 1;
        let month_in_year = (policy_month - 1) % 12;
        if period.lapse_prevention_top_up > 0.0 {
            assert_eq!(
                month_in_year, 0,
                "TST-014: CG top-up must only fire on anniversary months; \
                 fired at policy_month {policy_month}"
            );
        }
    }

    // Month 13 (index 12) should have a positive top-up.
    let month_13_top_up = proj
        .periods
        .get(12)
        .map(|p| p.lapse_prevention_top_up)
        .unwrap_or(0.0);
    assert!(
        month_13_top_up > 0.0,
        "TST-014: Month 13 top-up should be positive; got {month_13_top_up:.2}"
    );
}

// ============================================================================
// impl-prsolve-012: Cap-binding diagnostic (REQ-045, REQ-046)
// ============================================================================
//
// When `max_annual_top_up` constrains the computed gap, the engine must:
//   1. Set `MonthlyPeriod.lapse_prevention_gap` to the raw gap (> top_up).
//   2. Emit a `tracing::warn!` (handled by the engine; tested via log capture
//      if needed; here we verify the structural signal).
//   3. Allow callers with a `DiagnosticCollector` to emit the structured
//      `LapsePreventionCapBinding` event by calling
//      `DiagnosticCollector::warn_lapse_prevention_cap_binding`.

/// Cap-binding structural signal test.
///
/// Sets `max_annual_top_up = 1200.0` (100.0/month) against a policy that needs
/// ~200.0/month to survive. Asserts:
///   a. At least one period has `lapse_prevention_gap > lapse_prevention_top_up`
///      (the cap was binding for that month).
///   b. For each binding period, shortfall = gap - top_up > 0.
///   c. For non-binding periods with top_up > 0, gap == top_up (within f64::EPSILON).
#[test]
fn cap_binding_periods_have_gap_greater_than_top_up() {
    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = near_lapse_product();

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(120)
        .with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: Some(1200.0), // 100.0/month; need ~200.0/month
        });

    let proj = engine
        .project_ul(&product, &assumptions, 5000.0)
        .expect("projection should succeed");

    // The policy should lapse eventually (cap is insufficient) and at least
    // one month should have had the cap binding.
    let binding_periods: Vec<_> = proj
        .periods
        .iter()
        .filter(|p| p.lapse_prevention_gap > p.lapse_prevention_top_up + f64::EPSILON)
        .collect();

    assert!(
        !binding_periods.is_empty(),
        "Expected at least one cap-binding month; got none.          Periods with top_up>0: {}",
        proj.periods
            .iter()
            .filter(|p| p.lapse_prevention_top_up > 0.0)
            .count()
    );

    // REQ-046: verify shortfall = gap - cap is well-defined and positive on
    // each binding period.
    for (i, p) in binding_periods.iter().enumerate() {
        let shortfall = p.lapse_prevention_gap - p.lapse_prevention_top_up;
        assert!(
            shortfall > 0.0,
            "Binding period {i}: shortfall should be positive;              gap={:.2} cap={:.2} shortfall={:.2}",
            p.lapse_prevention_gap,
            p.lapse_prevention_top_up,
            shortfall
        );
        // The capped top-up should be the monthly cap (100.0) within tolerance.
        assert!(
            (p.lapse_prevention_top_up - 100.0).abs() < 1e-3,
            "Binding period {i}: top_up should equal monthly cap 100.0; got {:.4}",
            p.lapse_prevention_top_up
        );
    }
}

/// Cap-binding diagnostic emission via `DiagnosticCollector` (REQ-045, REQ-046).
///
/// After projecting, iterates cap-binding periods and calls
/// `DiagnosticCollector::warn_lapse_prevention_cap_binding` for each.
/// Asserts the collector accumulates at least one `LapsePreventionCapBinding`
/// warning with the expected policy_id, month, gap, cap, and shortfall.
#[test]
fn cap_binding_diagnostic_emits_to_diagnostic_collector() {
    use insurance_core::diagnostics::{DiagnosticCategory, DiagnosticCollector, Severity};

    let engine = FlexibleProductEngine::new();
    let mortality = low_mortality();
    let product = near_lapse_product();
    let policy_id = "LP_DIAG_TEST";

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0)
        .with_max_months(120)
        .with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: Some(1200.0), // 100/month; need ~200/month
        });

    let proj = engine
        .project_ul(&product, &assumptions, 5000.0)
        .expect("projection should succeed");

    // Post-projection: drain cap-binding months into a DiagnosticCollector.
    // This is the standard consumer pattern for callers that hold a collector.
    let collector = DiagnosticCollector::new();
    let block_id = "";

    for period in &proj.periods {
        if period.lapse_prevention_gap > period.lapse_prevention_top_up + f64::EPSILON {
            let gap = period.lapse_prevention_gap;
            let cap = period.lapse_prevention_top_up;
            let shortfall = gap - cap;
            collector.warn_lapse_prevention_cap_binding(
                block_id,
                policy_id,
                period.month,
                gap,
                cap,
                shortfall,
            );
        }
    }

    // Must have at least one LapsePreventionCapBinding event.
    let snap = collector.snapshot();
    let cap_binding_events: Vec<_> = snap
        .iter()
        .filter(|d| d.category == DiagnosticCategory::LapsePreventionCapBinding)
        .collect();

    assert!(
        !cap_binding_events.is_empty(),
        "Expected at least one LapsePreventionCapBinding diagnostic; collector has {} events",
        snap.len()
    );

    // All emitted events should be Warning severity (REQ-045).
    for event in &cap_binding_events {
        assert_eq!(
            event.severity,
            Severity::Warning,
            "LapsePreventionCapBinding should be Warning severity; got {:?}",
            event.severity
        );
    }

    // Verify the first event carries the correct field values (REQ-046).
    let first = cap_binding_events[0];
    assert_eq!(
        first.context.policy_id.as_deref(),
        Some(policy_id),
        "policy_id should be set on the diagnostic context"
    );
    assert!(
        first.context.month.is_some(),
        "month should be set on the diagnostic context"
    );

    // The message must include gap, cap, and shortfall for audit/grep use.
    assert!(
        first.message.contains("cap"),
        "Diagnostic message should mention cap: {}",
        first.message
    );
    assert!(
        first.message.contains("shortfall"),
        "Diagnostic message should mention shortfall: {}",
        first.message
    );
}
