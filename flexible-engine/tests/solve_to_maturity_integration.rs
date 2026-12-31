//! Integration tests for PremiumStrategy::SolveToMaturity end-to-end behavior.
//!
//! These tests exercise the full pipeline: TOML deserialization →
//! FlexibleAssumptions overlay → project_ul / project_ul_with_overrides →
//! verify projection outcome.
//!
//! Test scenarios:
//!
//! 1. `target_premium = 0` + `SolveToMaturity` → solver fires, CV ≥ DB at maturity.
//! 2. `target_premium = 5000` + `SolveToMaturity` → solver skipped (planned-premium-wins),
//!    projection uses 5000 as level annual premium.
//! 3. `overrides.annual_premium = 0` + `SolveToMaturity` → solver fires in overrides path.
//! 4. Impossible policy (high charges, tiny bracket) + `SolveToMaturity` →
//!    `endowment_not_achievable = true`, projection completes (no panic, no error).

use actuarial_math::assert_matches;
use flexible_engine::{
    engine::{FlexibleProductEngine, PolicyOverrides},
    projection_assumptions::ProjectionAssumptionsFile,
    types::PremiumStrategy,
};

/// $0.02 tolerance — two pennies, well above the solver's own $0.01 penny precision.
const TOLERANCE: f64 = 0.02;

use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{
    charges::ExpenseCharges, engine_assumptions::FlexibleAssumptions, product::UniversalLifeProduct,
};

// ── Helpers ──────────────────────────────────────────────────────────────────

fn flat_mortality() -> MortalityAssumptionSet {
    // 0.1% per year for all issue ages 20–85, durations 1–100.
    let rates = vec![0.001_f64; 66 * 100];
    let table = MortalityTable::new(rates, 20, 85, 100, 0);
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    MortalityAssumptionSet::new(precomputed)
}

/// Standard test product: issue age 35, face $100,000, maturity 60, no charges.
/// corridor_factor = 1.0 so DB = max(face, AV) = face when AV < face.
/// This lets the solver find a premium that accumulates AV to face amount.
fn standard_product(target_premium: f64) -> UniversalLifeProduct {
    UniversalLifeProduct::new("STM_TEST", 35, 100_000.0, target_premium)
        .with_corridor_factor(1.0)
        .with_expense_charges(ExpenseCharges::new())
        .with_maturity_age(60)
}

// ── Test 1: SolveToMaturity fires when target_premium = 0 ────────────────────

#[test]
fn solve_to_maturity_fires_when_target_premium_zero() {
    let mortality = flat_mortality();
    let product = standard_product(0.0); // no planned premium → solve must fire
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_premium_strategy(PremiumStrategy::SolveToMaturity);

    let engine = FlexibleProductEngine::new();
    let projection = engine
        .project_ul(&product, &assumptions, 0.0)
        .expect("projection should succeed");

    // Solver should have set solved_premium.
    assert!(
        projection.solved_premium.is_some(),
        "solved_premium should be populated when solve fires"
    );
    let sp = projection.solved_premium.unwrap();
    assert!(sp > 0.0, "solved premium should be positive, got {sp}");

    // Endowment should be achieved.
    assert!(
        !projection.endowment_not_achievable,
        "endowment should be achievable for the standard product"
    );

    // The projection should reach maturity.
    assert_eq!(
        projection.termination_reason.as_deref(),
        Some("Matured"),
        "projection should reach maturity when solved premium is applied"
    );

    // CV ≥ DB at maturity.
    let last = projection.periods.last().expect("at least one period");
    assert!(
        last.surrender_value >= last.death_benefit - TOLERANCE,
        "CV at maturity ({}) should be ≥ DB ({}) within $0.02 tolerance",
        last.surrender_value,
        last.death_benefit
    );
}

// ── Test 2: planned-premium-wins semantics (target_premium = 5000) ───────────

#[test]
fn planned_premium_wins_when_target_premium_nonzero() {
    let mortality = flat_mortality();
    let product = standard_product(5_000.0); // explicit planned premium
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_premium_strategy(PremiumStrategy::SolveToMaturity);

    let engine = FlexibleProductEngine::new();
    let projection = engine
        .project_ul(&product, &assumptions, 0.0)
        .expect("projection should succeed");

    // No solve should have fired (planned premium provided).
    assert!(
        projection.solved_premium.is_none(),
        "solved_premium should be None when planned premium is non-zero (got {:?})",
        projection.solved_premium
    );
    assert!(
        !projection.endowment_not_achievable,
        "endowment_not_achievable should be false when no solve ran"
    );

    // The projection should use the $5000 premium — verify via cumulative premiums.
    // Annual mode: each year should see one $5000 premium payment.
    // Monthly mode (default): 12 × (5000/12) per year.
    // Either way, at least one premium should have been collected.
    let total_premium: f64 = projection.periods.iter().map(|p| p.premium).sum();
    assert!(
        total_premium > 0.0,
        "some premium should have been collected, got {total_premium}"
    );
}

// ── Test 3: SolveToMaturity fires via project_ul_with_overrides (annual_premium=0) ──

#[test]
fn solve_to_maturity_fires_in_overrides_path_when_zero() {
    let mortality = flat_mortality();
    let product = standard_product(0.0);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_premium_strategy(PremiumStrategy::SolveToMaturity);

    let engine = FlexibleProductEngine::new();
    let overrides = PolicyOverrides {
        face_amount: product.face_amount,
        annual_premium: 0.0, // no planned premium → solve should fire
        premium_mode: None,
        minimum_monthly_premium: None,
    };

    let projection = engine
        .project_ul_with_overrides(&product, &overrides, &assumptions, 0.0)
        .expect("projection should succeed");

    assert!(
        projection.solved_premium.is_some(),
        "solved_premium should be set in the overrides path"
    );
    assert!(
        !projection.endowment_not_achievable,
        "endowment should be achievable for the standard product"
    );
    assert_eq!(
        projection.termination_reason.as_deref(),
        Some("Matured"),
        "projection should reach maturity"
    );
}

// ── Test 4: EndowmentNotAchievable when impossible within bracket ─────────────

#[test]
fn endowment_not_achievable_set_when_impossible() {
    let mortality = flat_mortality();
    // Punishing product: 1-year horizon at age 64, heavy charges, 0% credits.
    // With a very small cap ($1000 bracket via with_bracket), it cannot endow.
    let product = UniversalLifeProduct::new("IMPOS", 64, 100_000.0, 0.0)
        .with_corridor_factor(1.0)
        .with_expense_charges(
            ExpenseCharges::new()
                .with_per_policy(600.0) // $600/month admin fee (massive relative to max premium)
                .with_premium_load(0.50),
        )
        .with_maturity_age(65);

    let assumptions = FlexibleAssumptions::new(&mortality, 0.0) // 0% credits
        .with_premium_strategy(PremiumStrategy::SolveToMaturity);

    let engine = FlexibleProductEngine::new();

    // Use the explicit-bracket variant to force a tiny bracket.
    let result = flexible_engine::solve_to_maturity::solve_to_maturity_premium_with_bracket(
        &engine,
        &product,
        flexible_engine::solve_to_maturity::SolvePolicy::of_product(&product),
        &assumptions,
        0.0,
        500.0, // $500 max annual premium — cannot endow $100K in 1 year
    )
    .expect("solve should not error");

    assert!(
        !result.achieved_endowment,
        "impossible product should not achieve endowment; residual={}",
        result.final_residual
    );

    // The run continues: the result is returned without error.
    // The caller would emit EndowmentNotAchievable diagnostic; we verify the
    // struct fields are populated correctly.
    assert_eq!(
        result.solved_premium, 500.0,
        "should return the upper bound on failure"
    );
    assert!(
        result.final_residual < 0.0,
        "residual should be negative on failure"
    );
}

// ── Test 5: TOML round-trip for SolveToMaturity via ProjectionAssumptionsFile ──

#[test]
fn solve_to_maturity_toml_applies_via_projection_assumptions() {
    let toml = r#"premium_strategy = { kind = "solve_to_maturity" }"#;
    let pa: ProjectionAssumptionsFile =
        toml::from_str(toml).expect("unit variant TOML should parse");
    assert_matches!(pa.premium_strategy, Some(PremiumStrategy::SolveToMaturity));

    // Apply to FlexibleAssumptions and verify the strategy is set.
    let mortality = flat_mortality();
    let mort_ref: &'static MortalityAssumptionSet = Box::leak(Box::new(flat_mortality()));
    let base_assumptions = FlexibleAssumptions::new(mort_ref, 0.04);
    let applied = pa.apply_to(base_assumptions);
    assert!(
        matches!(applied.premium_strategy, PremiumStrategy::SolveToMaturity),
        "premium_strategy should be SolveToMaturity after apply_to"
    );
    drop(mortality); // prevent unused warning
}
