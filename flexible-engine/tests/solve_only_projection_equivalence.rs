//! Equivalence tests for `FlexibleProductEngine::project_ul_for_solve`.
//!
//! Verifies that the solve-only projection variant produces an identical
//! maturity-month result to the full `project_ul_with_overrides` path,
//! within a tight 1e-9 absolute tolerance.
//!
//! Three product configurations are tested:
//!
//! 1. **Plain UL** — no NLG, no banded COI, simple expense charges.
//! 2. **NLG-enabled UL (premium funding)** — NLG active, catch-up allowed.
//! 3. **Banded-COI UL** — two NAAR-selected bands with `AbsoluteMonthlyPer1000` rates.
//!
//! The point of slimming is to skip per-month output recording, NOT to skip
//! the cycle math. These tests are the primary regression gate guarding against
//! the solve-only path drifting from the production projection over time.

use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{
    SolveMaturityState,
    charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec, ExpenseCharges},
    engine::{FlexibleProductEngine, PolicyOverrides},
    engine_assumptions::FlexibleAssumptions,
    nlg::NoLapseGuaranteeSpec,
    product::UniversalLifeProduct,
    types::{CycleStep, PremiumStrategy},
};

/// Tight tolerance: 1e-9 absolute difference in final CV.
const EQUIV_TOL: f64 = 1e-9;

// ── Helpers ───────────────────────────────────────────────────────────────────

fn flat_mortality() -> MortalityAssumptionSet {
    // 0.1% per year for all issue ages 20–85, durations 1–100.
    let rates = vec![0.001_f64; 66 * 100];
    let table = MortalityTable::new(rates, 20, 85, 100, 0);
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    MortalityAssumptionSet::new(precomputed)
}

/// Run both projections with the given annual premium and return
/// `(full_cv, full_db, solve_state)`.
fn compare_projections(
    product: &UniversalLifeProduct,
    assumptions: &FlexibleAssumptions<'_>,
    annual_premium: f64,
) -> (f64, f64, SolveMaturityState) {
    let engine = FlexibleProductEngine::new();
    let overrides = PolicyOverrides {
        face_amount: product.face_amount,
        annual_premium,
        premium_mode: None,
        minimum_monthly_premium: None,
    };

    // Full projection (ground truth).
    let full_proj = engine
        .project_ul_with_overrides(product, &overrides, assumptions, 0.0)
        .expect("full projection should succeed");

    let full_last = full_proj
        .periods
        .last()
        .expect("full projection must have at least one period");
    let full_cv = full_last.surrender_value;
    let full_db = full_last.death_benefit;

    // Solve-only projection (the new thin path).
    let solve_state = engine
        .project_ul_for_solve(product, &overrides, assumptions)
        .expect("solve-only projection should succeed");

    (full_cv, full_db, solve_state)
}

// ── Test 1: Plain UL ──────────────────────────────────────────────────────────

/// Plain UL: issue age 40, $100K face, maturity 65, 4% credited rate,
/// standard expense charges. No NLG, no banded COI.
#[test]
fn equivalence_plain_ul() {
    let mortality = flat_mortality();
    let product = UniversalLifeProduct::new("EQUIV_PLAIN", 40, 100_000.0, 0.0)
        .with_corridor_factor(1.0)
        .with_expense_charges(
            ExpenseCharges::new()
                .with_per_policy(10.0) // $10/month flat fee
                .with_premium_load(0.05), // 5% premium load
        )
        .with_maturity_age(65);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let annual_premium = 3_500.0; // arbitrary mid-range premium

    let (full_cv, full_db, solve_state) =
        compare_projections(&product, &assumptions, annual_premium);

    assert!(
        (solve_state.surrender_value - full_cv).abs() < EQUIV_TOL,
        "Plain UL: surrender_value mismatch: solve={} full={} diff={}",
        solve_state.surrender_value,
        full_cv,
        (solve_state.surrender_value - full_cv).abs()
    );
    assert!(
        (solve_state.death_benefit - full_db).abs() < EQUIV_TOL,
        "Plain UL: death_benefit mismatch: solve={} full={} diff={}",
        solve_state.death_benefit,
        full_db,
        (solve_state.death_benefit - full_db).abs()
    );
}

// ── Test 2: NLG-enabled UL ────────────────────────────────────────────────────

/// NLG UL: same product with premium-funding NLG enabled (low threshold).
/// NLG active throughout — verifies cycle math runs identically under
/// the NLG path (standard_gul_cycle step ordering).
#[test]
fn equivalence_nlg_enabled_ul() {
    let mortality = flat_mortality();

    let mut product = UniversalLifeProduct::new("EQUIV_NLG", 40, 100_000.0, 0.0)
        .with_corridor_factor(1.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(5.0))
        .with_maturity_age(65);

    // Attach premium-funding NLG with an empty schedule table name so the
    // threshold = 0 and NLG always passes, validating the NLG code path
    // without a real rate-table fixture.
    product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: flexible_engine::nlg::NlgType::PremiumFunding,
        catch_up_allowed: true,
        test_frequency: flexible_engine::product_config::NlgTestFrequency::Monthly,
        accumulate_with_interest: false,
        accumulation_rate_monthly: 0.0,
        schedule_table_name: String::new(),
        shadow_accounts: Vec::new(),
        cg_buckets: None,
        guarantee_months: None,
    });

    // Use the GUL cycle steps which include EvaluateNoLapseGuarantee.
    product.cycle_steps = CycleStep::standard_gul_cycle();

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let annual_premium = 3_500.0;

    let (full_cv, full_db, solve_state) =
        compare_projections(&product, &assumptions, annual_premium);

    assert!(
        (solve_state.surrender_value - full_cv).abs() < EQUIV_TOL,
        "NLG UL: surrender_value mismatch: solve={} full={} diff={}",
        solve_state.surrender_value,
        full_cv,
        (solve_state.surrender_value - full_cv).abs()
    );
    assert!(
        (solve_state.death_benefit - full_db).abs() < EQUIV_TOL,
        "NLG UL: death_benefit mismatch: solve={} full={} diff={}",
        solve_state.death_benefit,
        full_db,
        (solve_state.death_benefit - full_db).abs()
    );
}

// ── Test 3: Banded-COI UL ─────────────────────────────────────────────────────

/// Banded-COI UL: two NAAR-selected bands with absolute monthly-per-1000 rates.
/// Band 0: NAAR < $50K → 0.15/1000/month.
/// Band 1: NAAR >= $50K → 0.10/1000/month (bulk discount).
/// Verifies the banded-COI selection logic runs identically in both paths.
#[test]
fn equivalence_banded_coi_ul() {
    let mortality = flat_mortality();

    let banded_spec = BandedCoiSpec {
        bands: vec![
            BandedCoiBand {
                upper_naar: Some(50_000.0),
                rate_multiplier: 1.0, // ignored for AbsoluteMonthlyPer1000
                rate_basis: BandedCoiRateBasis::AbsoluteMonthlyPer1000 { rate: 0.15 },
            },
            BandedCoiBand {
                upper_naar: None, // open-ended top band
                rate_multiplier: 1.0,
                rate_basis: BandedCoiRateBasis::AbsoluteMonthlyPer1000 { rate: 0.10 },
            },
        ],
    };

    let mut product = UniversalLifeProduct::new("EQUIV_BANDED", 40, 100_000.0, 0.0)
        .with_corridor_factor(1.0)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(8.0))
        .with_maturity_age(65);

    // Attach banded COI — no base COI table needed (AbsoluteMonthlyPer1000).
    product.banded_coi = Some(banded_spec);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
    let annual_premium = 3_500.0;

    let (full_cv, full_db, solve_state) =
        compare_projections(&product, &assumptions, annual_premium);

    assert!(
        (solve_state.surrender_value - full_cv).abs() < EQUIV_TOL,
        "Banded-COI UL: surrender_value mismatch: solve={} full={} diff={}",
        solve_state.surrender_value,
        full_cv,
        (solve_state.surrender_value - full_cv).abs()
    );
    assert!(
        (solve_state.death_benefit - full_db).abs() < EQUIV_TOL,
        "Banded-COI UL: death_benefit mismatch: solve={} full={} diff={}",
        solve_state.death_benefit,
        full_db,
        (solve_state.death_benefit - full_db).abs()
    );
}

// ── Test 4: Early lapse (policy does not reach maturity) ─────────────────────

/// When the policy lapses before maturity (negative AV), both paths must
/// agree on the termination signal.
///
/// `project_ul_with_overrides` sets `termination_reason != Some("Matured")`.
/// `project_ul_for_solve` returns `reached_maturity = false`.
#[test]
fn equivalence_lapse_before_maturity() {
    let mortality = flat_mortality();

    let product = UniversalLifeProduct::new("EQUIV_LAPSE", 40, 100_000.0, 0.0)
        .with_corridor_factor(1.0)
        .with_expense_charges(
            ExpenseCharges::new()
                .with_per_policy(500.0) // punishing fee — will exhaust AV quickly
                .with_premium_load(0.50),
        )
        .with_maturity_age(65);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.02); // low credited rate

    let engine = FlexibleProductEngine::new();
    let annual_premium = 100.0; // far too low to sustain the policy

    let overrides = PolicyOverrides {
        face_amount: product.face_amount,
        annual_premium,
        premium_mode: None,
        minimum_monthly_premium: None,
    };

    let full_proj = engine
        .project_ul_with_overrides(&product, &overrides, &assumptions, 0.0)
        .expect("full projection should not error");

    // Full projection should have lapsed.
    assert!(
        full_proj.termination_reason.as_deref() != Some("Matured"),
        "expected lapse before maturity, got termination_reason={:?}",
        full_proj.termination_reason
    );

    let solve_state = engine
        .project_ul_for_solve(&product, &overrides, &assumptions)
        .expect("solve-only projection should not error");

    // Solve-only path should also flag non-maturity.
    assert!(
        !solve_state.reached_maturity,
        "solve-only path should report reached_maturity = false when policy lapses"
    );
}

// ── Test 5: cv_minus_db residual consistency ──────────────────────────────────

/// The bisection objective function uses `surrender_value - death_benefit`.
/// Verify that the residual computed via `project_ul_for_solve` matches
/// the residual that `project_ul_with_overrides` would produce.
///
/// This is the core correctness guarantee: the solver converges to the
/// SAME answer it would reach using the full projection.
#[test]
fn residual_matches_full_projection() {
    let mortality = flat_mortality();
    let product = UniversalLifeProduct::new("EQUIV_RESIDUAL", 35, 100_000.0, 0.0)
        .with_corridor_factor(1.0)
        .with_expense_charges(ExpenseCharges::new())
        .with_maturity_age(60);

    // Use the assumptions in solve mode (Level strategy, no lapse prevention).
    let assumptions = FlexibleAssumptions {
        premium_strategy: PremiumStrategy::Level,
        lapse_prevention: None,
        ..FlexibleAssumptions::new(&mortality, 0.04)
    };

    let engine = FlexibleProductEngine::new();

    for &annual_premium in &[1_000.0_f64, 3_000.0, 5_000.0] {
        let overrides = PolicyOverrides {
            face_amount: product.face_amount,
            annual_premium,
            premium_mode: None,
            minimum_monthly_premium: None,
        };

        // Full projection residual.
        let full_proj = engine
            .project_ul_with_overrides(&product, &overrides, &assumptions, 0.0)
            .expect("full projection ok");
        let full_residual = match full_proj.termination_reason.as_deref() {
            Some("Matured") => {
                let last = full_proj.periods.last().unwrap();
                last.surrender_value - last.death_benefit
            }
            _ => -product.face_amount,
        };

        // Solve-only residual.
        let solve_state = engine
            .project_ul_for_solve(&product, &overrides, &assumptions)
            .expect("solve-only projection ok");
        let solve_residual = if solve_state.reached_maturity {
            solve_state.surrender_value - solve_state.death_benefit
        } else {
            -product.face_amount
        };

        assert!(
            (solve_residual - full_residual).abs() < EQUIV_TOL,
            "residual mismatch at premium={}: solve={} full={} diff={}",
            annual_premium,
            solve_residual,
            full_residual,
            (solve_residual - full_residual).abs()
        );
    }
}
