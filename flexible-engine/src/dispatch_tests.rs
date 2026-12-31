use super::*;

// ---- spot-rate-discount PR-3 ----

/// Shared synthetic cash-flow path for the discount tests. Non-round values
/// are chosen so bit-level differences cannot be masked.
fn discount_test_path() -> Vec<crate::output::MonthlyPeriod> {
    use crate::output::MonthlyPeriod;
    let mk = |dc: f64, sb: f64, prem: f64| MonthlyPeriod {
        death_claims: dc,
        surrender_benefits: sb,
        premium: prem,
        bom_inforce: 1000.0,
        death_benefit: 500_000.0,
        ..Default::default()
    };
    vec![
        mk(100.5, 50.25, 200.75),
        mk(110.3, 55.10, 210.90),
        mk(121.7, 60.40, 198.30),
        mk(133.9, 66.80, 187.60),
        mk(147.2, 73.40, 175.10),
    ]
}

/// REQ-201 (spec/numerical-hardening): a prospective reserve that is positive
/// only by rounding noise must yield NO duration — otherwise the noise-fed
/// ratio would drive the R6 duration-targeting tilt.
#[test]
fn duration_is_none_when_prospective_is_noise() {
    use crate::output::MonthlyPeriod;
    // Benefits and premiums offset exactly each month (well-priced business
    // taken to the limit): prospective is pure accumulation noise, orders of
    // magnitude below the 1e-6 × pv_benefits materiality floor.
    let mk = |amt: f64| MonthlyPeriod {
        death_claims: amt,
        premium: amt,
        ..Default::default()
    };
    let path: Vec<MonthlyPeriod> = (0..360).map(|m| mk(1000.0 + m as f64)).collect();
    let mut duration = None;
    let prospective = compute_cash_flow_prospective(
        &path,
        0,
        &DiscountSource::Flat(0.0425),
        Some(&mut duration),
        None,
        None,
    );
    assert!(
        prospective.abs() < 1e-6,
        "offsetting flows should net to ~0, got {prospective}"
    );
    assert_eq!(duration, None, "noise-level PV must not produce a duration");
}

/// A materially positive reserve still gets a duration (the guard must not
/// suppress real reserves).
#[test]
fn duration_present_for_material_reserve() {
    let path = discount_test_path();
    let mut duration = None;
    let prospective = compute_cash_flow_prospective(
        &path,
        0,
        &DiscountSource::Flat(0.0425),
        Some(&mut duration),
        None,
        None,
    );
    // discount_test_path is premium-heavy (net asset) — flip to a
    // benefit-heavy variant to get a real positive liability.
    if prospective <= 0.0 {
        use crate::output::MonthlyPeriod;
        let heavy: Vec<MonthlyPeriod> = discount_test_path()
            .into_iter()
            .map(|mut p| {
                p.death_claims *= 10.0;
                p
            })
            .collect();
        let mut d2 = None;
        let p2 = compute_cash_flow_prospective(
            &heavy,
            0,
            &DiscountSource::Flat(0.0425),
            Some(&mut d2),
            None,
            None,
        );
        assert!(p2 > 0.0);
        let d2 = d2.expect("material reserve must yield a duration");
        assert!(d2 > 0.0 && d2 < 70.0, "duration in plausible years: {d2}");
    }
}

/// Golden value of `compute_cash_flow_prospective(path, 0, 0.0425, None, None, None)`
/// captured from the pre-feature `f64`/`powi` implementation.
const FLAT_GOLDEN_BITS: u64 = 0xc04a_cbe6_a094_5ca0;

/// TST-011 — flat-mode bit-equivalence. `DiscountSource::Flat` MUST reproduce
/// the pre-feature result exactly (no ULP drift). Regression sentinel.
#[test]
fn tst011_flat_mode_bit_equivalence() {
    let path = discount_test_path();
    let r =
        compute_cash_flow_prospective(&path, 0, &DiscountSource::Flat(0.0425), None, None, None);
    assert_eq!(r.to_bits(), FLAT_GOLDEN_BITS, "value = {r:?}");
}

/// TST-012 — a spot curve whose nodes are all the same rate reproduces the
/// flat result within tight relative tolerance (the arithmetic path differs:
/// `(1+r)^(-t/12)` via `powf` vs flat's `(1/(1+r)^(1/12)).powi(t)`).
#[test]
fn tst012_curve_equals_flat() {
    use actuarial_math::interest::SpotCurve;
    let path = discount_test_path();
    let golden = f64::from_bits(FLAT_GOLDEN_BITS);
    let flat_curve = SpotCurve::new(vec![
        (12, 0.0425),
        (60, 0.0425),
        (120, 0.0425),
        (240, 0.0425),
        (360, 0.0425),
    ]);
    let r = compute_cash_flow_prospective(
        &path,
        0,
        &DiscountSource::Curve(flat_curve),
        None,
        None,
        None,
    );
    assert!(
        (r - golden).abs() <= 1e-6 * golden.abs(),
        "curve-equals-flat: {r} vs golden {golden}"
    );
}

/// TST-013 — an upward-sloping spot curve discounts long-dated benefits more
/// heavily than a flat curve at the short-end rate, so the prospective PV is
/// strictly smaller. Confirms the term structure is applied per tenor.
#[test]
fn tst013_upward_curve_discounts_more_than_short_flat() {
    use crate::output::MonthlyPeriod;
    use actuarial_math::interest::SpotCurve;
    // 130-month benefits-only path so tenors span the curve's 12/60/120 nodes.
    let path: Vec<MonthlyPeriod> = (0..130)
        .map(|i| MonthlyPeriod {
            death_claims: 100.0 + i as f64,
            bom_inforce: 1000.0,
            death_benefit: 500_000.0,
            ..Default::default()
        })
        .collect();
    let flat =
        compute_cash_flow_prospective(&path, 0, &DiscountSource::Flat(0.03), None, None, None);
    let curve = SpotCurve::new(vec![(12, 0.03), (60, 0.04), (120, 0.05), (360, 0.055)]);
    let curved =
        compute_cash_flow_prospective(&path, 0, &DiscountSource::Curve(curve), None, None, None);
    assert!(
        curved > 0.0 && flat > 0.0,
        "benefits-only PVs should be positive"
    );
    assert!(
        curved < flat,
        "curve {curved} should discount more than short-flat {flat}"
    );
    assert!(
        (flat - curved) / flat > 0.01,
        "term-structure effect should be material: flat {flat}, curve {curved}"
    );
}

use crate::FlexibleAssumptions;
use crate::reserve_recipe::{
    AdequacyRatioSpec, AggregationSpec, DeficiencySpec, ExpenseAllowanceSpec, FloorKind,
    FloorsSpec, ModalFactor, OffsetKind, OffsetsSpec, ProjectionAnchor, ProjectionPathSpec,
    ProjectionsSpec, ReserveRecipe, ValuationPremiumSpec,
};
use crate::types::DeathBenefitOption;
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};

fn flat_mortality(q_annual: f64) -> MortalityAssumptionSet {
    let mut rates = Vec::new();
    for _issue_age in 20..=85 {
        for _policy_year in 1..=102 {
            rates.push(q_annual);
        }
    }
    let table = MortalityTable::new(rates, 20, 85, 102, 0);
    let pre = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    MortalityAssumptionSet::new(pre)
}

fn dispatcher_inputs<'a>(
    recipe: &'a ReserveRecipe,
    engine: &'a FlexibleProductEngine,
    product: &'a UniversalLifeProduct,
    assumptions: &'a FlexibleAssumptions<'a>,
    alt_min: Option<&'a FlexibleAssumptions<'a>>,
    state: &'a PolicyState,
    gross_annual_premium: f64,
) -> DispatcherInputs<'a> {
    DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe,
        engine,
        product,
        assumptions,
        alt_min_assumptions: alt_min,
        prescribed_assumptions: None,
        scenario_registry: None,
        state,
        gross_annual_premium,
        actual_premium_mode: product.premium_mode,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    }
}

// ── Identity recipe → engine bit-identity ─────────────────────────

#[test]
fn identity_recipe_short_circuits_to_engine_reserve() {
    // Phase 0 identity recipe must produce the same reserve as the
    // engine's existing path. The breakdown is degenerate
    // (prospective = nsl, no floors apart from Zero, no offsets).
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("PHASE5_IDENT", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let recipe = ReserveRecipe::default(); // Phase 0 identity
    assert!(recipe.is_identity_inner());

    let inputs = dispatcher_inputs(
        &recipe,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        1200.0,
    );
    let breakdown = compute_reserve_breakdown(&inputs).expect("identity must succeed");

    // Identity invariants.
    assert_eq!(breakdown.adequacy_ratio, 1.0);
    assert_eq!(breakdown.deficiency_addition, 0.0);
    assert!(breakdown.offset_values.is_empty());
    assert_eq!(breakdown.offset_total, 0.0);
    assert_eq!(breakdown.nsl, breakdown.floored_reserve);
    assert!(breakdown.invariant_residual() < 1e-9);
}

// ── Full UL-CRVM recipe at issue → zero-reserve invariant ─────────

#[test]
fn ul_crvm_recipe_at_issue_satisfies_zero_reserve_invariant() {
    // Full UL-CRVM recipe (dual projections + Alpha/Beta + UlCrvm1980 +
    // r-ratio) at issue. The prospective reserve is zero by the at-issue
    // invariant; with no floors/offsets, nsl = 0.
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("PHASE5_ULCRVM", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let recipe = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![
                ProjectionPathSpec {
                    name: "at_issue".into(),
                    anchor: ProjectionAnchor::AtIssue,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Some(crate::reserve_recipe::PathFundingSpec::HybridSeed),
                },
                ProjectionPathSpec {
                    name: "reprojected".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Default::default(),
                },
            ],
        },
        valuation_premium: ValuationPremiumSpec::TwoTierAlphaBeta {
            solve_against: "at_issue".into(),
        },
        expense_allowance: ExpenseAllowanceSpec::UlCrvm1980,
        adequacy_ratio: AdequacyRatioSpec::Unity,
        deficiency: DeficiencySpec::Disabled,
        floors: FloorsSpec::default(),
        offsets: OffsetsSpec::default(),
        aggregation: AggregationSpec::Single,
        stochastic_exclusion: Default::default(),
        reported_reserve_rule: Default::default(),
        reserve_formula: Default::default(),
        projection_basis: Default::default(),
        requires_earned_rate: false,
        premium_mode: Default::default(),
        guaranteed_policy_premium: None,
        nge_crediting: None,
        sr_discount: Default::default(),
    };

    let inputs = dispatcher_inputs(
        &recipe,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        1200.0,
    );
    let breakdown = compute_reserve_breakdown(&inputs).expect("UL-CRVM dispatcher must succeed");

    // Phase 9: prospective_reserve at v=0 = Alpha + E (the carrier
    // received Alpha at issue; E is the expense allowance carry).
    // Phase 2's "zero" invariant applies to (prospective − Alpha − E),
    // which equals at_issue_reserve_residual ≈ 0. With UlCrvm1980 E
    // and the synthetic Alpha solve, this should be > 0 at issue.
    assert!(
        breakdown.prospective_reserve > 0.0,
        "at-issue prospective reserve = Alpha + E (positive); got {}",
        breakdown.prospective_reserve
    );
    // No floors → floored_reserve = subtotal.
    assert_eq!(breakdown.floored_reserve, breakdown.subtotal);
    // No offsets → nsl = floored_reserve.
    assert_eq!(breakdown.nsl, breakdown.floored_reserve);
    assert!(breakdown.invariant_residual() < 1e-9);
}

// ── audit-perf P3: solve-cache byte-identity ─────────────────────

#[test]
fn cached_at_issue_solve_is_byte_identical_to_fresh_derivation() {
    // NFR-001 lock for the solve cache. Injecting the firing-invariant
    // at-issue solve — which also skips the at-issue path build in Phase 1
    // (`skip_at_issue_path`) — must produce a bit-identical
    // `ReserveBreakdown` versus deriving it fresh, at every valuation
    // month. This is the byte-identity guarantee the orchestrator relies on
    // when it memoizes the solve across a policy's reserve firings.
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("P3_CACHE", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();

    let recipe = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![
                ProjectionPathSpec {
                    name: "at_issue".into(),
                    anchor: ProjectionAnchor::AtIssue,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Some(crate::reserve_recipe::PathFundingSpec::HybridSeed),
                },
                ProjectionPathSpec {
                    name: "reprojected".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Default::default(),
                },
            ],
        },
        valuation_premium: ValuationPremiumSpec::TwoTierAlphaBeta {
            solve_against: "at_issue".into(),
        },
        expense_allowance: ExpenseAllowanceSpec::UlCrvm1980,
        adequacy_ratio: AdequacyRatioSpec::Unity,
        deficiency: DeficiencySpec::Disabled,
        floors: FloorsSpec::default(),
        offsets: OffsetsSpec::default(),
        aggregation: AggregationSpec::Single,
        stochastic_exclusion: Default::default(),
        reported_reserve_rule: Default::default(),
        reserve_formula: Default::default(),
        projection_basis: Default::default(),
        requires_earned_rate: false,
        premium_mode: Default::default(),
        guaranteed_policy_premium: None,
        nge_crediting: None,
        sr_discount: Default::default(),
    };

    // The recipe must be recognized as a cacheable at-issue solve.
    assert_eq!(recipe.cacheable_at_issue_solve(), Some("at_issue"));

    // Build the solve exactly as `build_projection_map` would: to-maturity
    // horizon, gross-premium seed, no face override.
    let at_issue_horizon = (product.maturity_age - product.issue_age) * 12;
    let path = engine
        .project_at_issue_path(&product, &assumptions, 1200.0, at_issue_horizon, None)
        .unwrap();
    let solve = derive_at_issue_solve(
        &path,
        &assumptions,
        product.issue_age,
        None,
        &recipe.valuation_premium,
        &recipe.expense_allowance,
    )
    .unwrap();

    // Fresh-derived vs cache-injected must match bit-for-bit at every
    // firing month (the cached solve is firing-invariant).
    for vm in [1u32, 13, 61, 121] {
        let mut state = PolicyState::from_ul_product(&product, 1200.0);
        state.policy_month = vm;
        state.attained_age_months = product.issue_age * 12 + (vm - 1);

        let fresh_inputs = dispatcher_inputs(
            &recipe,
            &engine,
            &product,
            &assumptions,
            None,
            &state,
            1200.0,
        );
        let fresh = compute_reserve_breakdown(&fresh_inputs).unwrap();

        let cached_inputs = DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            precomputed_solve: Some(&solve),
            ..fresh_inputs
        };
        let cached = compute_reserve_breakdown(&cached_inputs).unwrap();

        assert_eq!(
            fresh.prospective_reserve.to_bits(),
            cached.prospective_reserve.to_bits(),
            "prospective_reserve drift at vm={vm}"
        );
        assert_eq!(
            fresh.crvm_reserve.to_bits(),
            cached.crvm_reserve.to_bits(),
            "crvm_reserve drift at vm={vm}"
        );
        assert_eq!(
            fresh.nsl.to_bits(),
            cached.nsl.to_bits(),
            "nsl drift at vm={vm}"
        );
        assert_eq!(
            fresh.subtotal.to_bits(),
            cached.subtotal.to_bits(),
            "subtotal drift at vm={vm}"
        );
    }
}

// ── DPA offset produces negative NSL contribution ─────────────────

#[test]
fn ul_crvm_with_dpa_offset_reduces_nsl() {
    // UL-CRVM at issue with a DPA offset. Prospective is zero; DPA
    // produces a negative offset; nsl should equal -DPA at month 0.
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("PHASE5_DPA", 35, 100_000.0, 1133.31)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1133.31);

    let mut recipe = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![
                ProjectionPathSpec {
                    name: "at_issue".into(),
                    anchor: ProjectionAnchor::AtIssue,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Some(crate::reserve_recipe::PathFundingSpec::HybridSeed),
                },
                ProjectionPathSpec {
                    name: "reprojected".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Default::default(),
                },
            ],
        },
        valuation_premium: ValuationPremiumSpec::TwoTierAlphaBeta {
            solve_against: "at_issue".into(),
        },
        expense_allowance: ExpenseAllowanceSpec::UlCrvm1980,
        adequacy_ratio: AdequacyRatioSpec::Unity,
        deficiency: DeficiencySpec::Disabled,
        floors: FloorsSpec::default(),
        offsets: OffsetsSpec {
            stack: vec![OffsetKind::DeferredPremiumAsset {
                modal_factor: ModalFactor::LevelModal,
            }],
        },
        aggregation: AggregationSpec::Single,
        stochastic_exclusion: Default::default(),
        reported_reserve_rule: Default::default(),
        reserve_formula: Default::default(),
        projection_basis: Default::default(),
        requires_earned_rate: false,
        premium_mode: Default::default(),
        guaranteed_policy_premium: None,
        nge_crediting: None,
        sr_discount: Default::default(),
    };
    // Use annual mode (premium_mode = 1) so DPA at month 0 is a clean
    // -annual_premium = -1133.31. That's the simplest dispatch case
    // to verify end-to-end.
    recipe.offsets.stack[0] = OffsetKind::DeferredPremiumAsset {
        modal_factor: ModalFactor::LevelModal,
    };

    let inputs = dispatcher_inputs(
        &recipe,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        1133.31,
    );
    let breakdown = compute_reserve_breakdown(&inputs).expect("dispatcher must succeed");

    // Phase 9: prospective at v=0 = Alpha + E (positive). With
    // E=0 (UlCrvm1980 may produce E > 0 here), prospective ≈ Alpha.
    assert!(breakdown.prospective_reserve >= 0.0);
    // DPA offset is negative (since premium_mode = 12 by default but
    // UniversalLifeProduct::new sets it to 1 = annual; either way
    // month 0 is fully unearned so DPA = -annual).
    assert!(breakdown.offset_total < 0.0);
    // NSL = floored_reserve + offset_total.
    assert!((breakdown.nsl - breakdown.floored_reserve - breakdown.offset_total).abs() < 1e-9);
    assert!(breakdown.invariant_residual() < 1e-9);
}

// ── Phase 12: VM-20 SR fan-out + CTE aggregation ─────────────────

/// Builds a synthetic 16-scenario AIRG-style registry, loads
/// vm20_stochastic_reserve from the workspace library, dispatches
/// with the registry supplied, and verifies the fan-out + CTE(70)
/// aggregation produces the right shape.
#[test]
fn phase12_workspace_library_vm20_stochastic_reserve_dispatches() {
    use crate::scenario_registry::ScenarioRegistry;
    use crate::valuation_method::ValuationMethodLibrary;
    use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");

    let entry = lib
        .get("vm20_stochastic_reserve")
        .expect("Phase 12 requires `vm20_stochastic_reserve` in the workspace library");
    let recipe = entry.as_recipe();

    // Recipe shape sanity.
    assert_eq!(
        recipe.requires_scenario_set_fanout(),
        Some("airg_2017_baseline")
    );
    assert!(recipe.requires_scenario_aggregation());
    assert!(recipe.validate_scenario_bindings().is_ok());

    // Build a synthetic 16-scenario AIRG-style registry. Each
    // scenario has a different first-month risk-free rate so the
    // scenario-proxy assumptions vary, producing different per-
    // scenario reserves the CTE will sort.
    let mut registry = ScenarioRegistry::new();
    let scenarios: Vec<GeneratedScenario> = (1..=16)
        .map(|i| GeneratedScenario {
            scenario_index: i - 1,
            months: vec![GeneratedMonth {
                month: 0,
                // Range from ~2.5% to ~5.5% across scenarios.
                risk_free_rate: 0.025 + 0.002 * (i as f64),
                credit_spread: 0.01,
                yield_curve: vec![(12, 0.04)],
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.0; 3],
                derived: Vec::new(),
            }],
        })
        .collect();
    registry
        .register_generated_set("airg_2017_baseline", scenarios)
        .unwrap();
    assert_eq!(registry.len(), 16);

    // Synthetic basic + prescribed assumptions (NPR floor needs prescribed).
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let prescribed_mort = flat_mortality(0.007);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(360);

    let product = UniversalLifeProduct::new("PHASE12_VM20_SR", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: Some(&prescribed_assumptions),
        scenario_registry: Some(&registry),
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown =
        compute_reserve_breakdown(&inputs).expect("vm20_stochastic_reserve fan-out must succeed");

    // Per-scenario detail: 16 breakdowns, one per AIRG scenario.
    let scenarios = breakdown
        .scenario_breakdowns
        .as_ref()
        .expect("scenario_breakdowns set");
    assert_eq!(
        scenarios.len(),
        16,
        "VM-20 SR must fan out to 16 AIRG scenarios"
    );

    // Aggregation metadata: CTE(70), worst-N count = ceil(0.3 × 16) = 5.
    use crate::aggregation::AggregationKind;
    let agg = breakdown
        .aggregation_metadata
        .as_ref()
        .expect("aggregation_metadata set");
    assert_eq!(agg.kind, AggregationKind::Cte);
    assert_eq!(agg.scenario_count, 16);
    assert_eq!(agg.cte_worst_n_count, Some(5));
    assert_eq!(agg.cte_level, Some(0.7));

    // Internal arithmetic identities hold.
    assert!(
        breakdown.invariant_residual() < 1e-9,
        "ReserveBreakdown drift: {}",
        breakdown.invariant_residual()
    );

    // CTE reserve = average of the worst 5 scenario NSLs (by sort order).
    let mut sorted_nsls: Vec<f64> = scenarios.iter().map(|b| b.nsl).collect();
    sorted_nsls.sort_by(|a, b| b.partial_cmp(a).unwrap());
    let expected_cte = sorted_nsls.iter().take(5).sum::<f64>() / 5.0;
    assert!(
        (breakdown.nsl - expected_cte).abs() < 1e-9,
        "breakdown.nsl = {} should equal mean of worst 5 = {}",
        breakdown.nsl,
        expected_cte
    );
}

#[test]
fn pr3_cir_loaded_set_flows_through_vm20_sr_dispatch() {
    // engine-scenario-registry PR-3 golden: a CIR scenario set loaded from a
    // config file (the production load path, `load_cir_set`) fans out through
    // the full VM-20 SR reserve dispatch and produces a CTE(70) reserve. This
    // exercises config → load → register → fan-out → reserve end-to-end, and
    // pins determinism (seeded reload reproduces the reserve bit-for-bit).
    use crate::scenario_registry::ScenarioRegistry;
    use crate::valuation_method::ValuationMethodLibrary;
    use actuarial_math::scenario::load_cir_set;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let cir_path = crate::test_fixtures::cir_test_set_path();
    let lib = ValuationMethodLibrary::from_directory(lib_path).expect("library loads");
    let entry = lib.get("vm20_stochastic_reserve").expect("recipe present");
    let recipe = entry.as_recipe();
    let set_name = recipe
        .requires_scenario_set_fanout()
        .expect("recipe fans out over a scenario set");

    // Load the CIR set from the config file and register it under the recipe's
    // referenced set name — the production loader path.
    let scenarios = load_cir_set(&cir_path).expect("CIR set loads");
    assert_eq!(scenarios.len(), 16, "fixture declares 16 scenarios");
    let mut registry = ScenarioRegistry::new();
    registry
        .register_generated_set(set_name, scenarios)
        .unwrap();
    assert!(registry.get(&format!("{set_name}_001")).is_some());

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let prescribed_mort = flat_mortality(0.007);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("PR3_CIR_SR", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: Some(&prescribed_assumptions),
        scenario_registry: Some(&registry),
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs).expect("CIR SR fan-out must succeed");
    assert_eq!(
        breakdown.scenario_breakdowns.as_ref().map(|v| v.len()),
        Some(16),
        "VM-20 SR must fan out to the 16 loaded CIR scenarios"
    );
    assert!(
        breakdown.invariant_residual() < 1e-9,
        "ReserveBreakdown drift: {}",
        breakdown.invariant_residual()
    );

    // Determinism (regression gate): reload the same seeded config, recompute,
    // and the reserve must be bit-identical.
    let scenarios2 = load_cir_set(&cir_path).expect("CIR set reloads");
    let mut registry2 = ScenarioRegistry::new();
    registry2
        .register_generated_set(set_name, scenarios2)
        .unwrap();
    let inputs2 = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        scenario_registry: Some(&registry2),
        ..inputs
    };
    let breakdown2 = compute_reserve_breakdown(&inputs2).expect("CIR SR fan-out reproduces");
    assert_eq!(
        breakdown.nsl, breakdown2.nsl,
        "seeded CIR reserve must be deterministic across reloads"
    );
}

#[test]
fn phase12_vm20_sr_missing_scenario_registry_errors() {
    // SR recipe with scenario_set but no registry supplied → clear error.
    use crate::valuation_method::ValuationMethodLibrary;
    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let entry = lib.get("vm20_stochastic_reserve").unwrap();
    let recipe = entry.as_recipe();

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(120);
    let prescribed_mort = flat_mortality(0.007);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(120);
    let product = UniversalLifeProduct::new("PHASE12_NO_REG", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: Some(&prescribed_assumptions),
        scenario_registry: None, // omitted on purpose
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 120,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let err = compute_reserve_breakdown(&inputs).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("scenario_registry"));
}

#[test]
fn phase12_vm20_sr_empty_scenario_set_errors() {
    // Registry has no scenarios matching the set prefix → clear error.
    use crate::scenario_registry::ScenarioRegistry;
    use crate::valuation_method::ValuationMethodLibrary;
    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let entry = lib.get("vm20_stochastic_reserve").unwrap();
    let recipe = entry.as_recipe();

    let registry = ScenarioRegistry::new(); // empty

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(120);
    let prescribed_mort = flat_mortality(0.007);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(120);
    let product = UniversalLifeProduct::new("PHASE12_EMPTY_SET", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: Some(&prescribed_assumptions),
        scenario_registry: Some(&registry),
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 120,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let err = compute_reserve_breakdown(&inputs).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("matches 0 scenarios"));
}

// ── Phase 11: VM-20 DR workspace library integration ─────────────

/// Loads `vm20_deterministic_reserve` from the workspace library and
/// dispatches it end-to-end. Verifies the recipe shape
/// (CashFlowMethod, NPR floor, DPA), dispatches with
/// prescribed_assumptions supplied, and confirms the breakdown is
/// internally consistent. Also covers the missing-prescribed-assumptions
/// error path.
#[test]
fn phase11_workspace_library_vm20_deterministic_reserve_dispatches() {
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");

    let entry = lib
        .get("vm20_deterministic_reserve")
        .expect("Phase 11 requires `vm20_deterministic_reserve` in the workspace library");
    let recipe = entry.as_recipe();

    // Recipe shape sanity.
    assert!(!recipe.is_identity_inner());
    match &recipe.valuation_premium {
        ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer,
            naer_config,
        } => {
            assert!(*discount_at_naer);
            assert!(naer_config.is_some());
        }
        _ => panic!("vm20_deterministic_reserve must use CashFlowMethod"),
    }
    // Floor stack includes NetPremiumReserve.
    assert!(recipe.floors.stack.iter().any(|f| matches!(
        f,
        crate::reserve_recipe::FloorKind::NetPremiumReserve { .. }
    )));

    // Synthetic assumptions: basic basis (carrier's best estimate of
    // future cash flows) and prescribed basis (VM-20 §3 NPR).
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    // Prescribed basis: slightly higher mortality (CSO 2017-flavored
    // vs basic) and lower interest (3.5% vs 4.0%).
    let prescribed_mort = flat_mortality(0.007);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(360);

    let product = UniversalLifeProduct::new("PHASE11_VM20_DR", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: Some(&prescribed_assumptions),
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs)
        .expect("vm20_deterministic_reserve dispatch must succeed");

    // Internal arithmetic identities hold.
    assert!(
        breakdown.invariant_residual() < 1e-9,
        "ReserveBreakdown drift: residual = {}",
        breakdown.invariant_residual()
    );

    // Floor stack ran with [Zero, CSV, NPR] — three values.
    assert_eq!(breakdown.floor_values.len(), 3);
    // NPR (index 2) was evaluated and is positive.
    assert!(breakdown.floor_values[2] > 0.0);

    // No offsets: the VM-20 DPA was removed (see vm20_recipes_carry_no_dpa_offset).
    assert_eq!(breakdown.offset_total, 0.0);
}

/// VM-20 DPA removal (decision `vm20-no-dpa`): none of the shipped
/// `vm20_*` entries may carry an offset stack. VM-20 §2's due-and-
/// deferred premium asset is a COMPARISON adjustment — it reduces the
/// anniversary-dated AggNPR when testing `max(DR, SR)` against it
/// (Minimum Reserve = AggNPR + max(0, max(DR,SR) − (AggNPR − DDPA))) —
/// and never subtracts from the reported result. RIPS's NPR is
/// computed as-of the valuation month (`npr::compute_npr`), the same
/// basis as its DR/SR, so the anniversary-vs-reporting-date mismatch
/// the DDPA corrects does not exist here; the old slot-7 offset
/// instead wrote the post-floor, post-max reserve down by a GROSS
/// unearned annual premium — wrong placement, wrong sign composition
/// vs the §2 formula (DR-binding case is DR + DDPA, not DR − DPA),
/// and gross rather than valuation-net.
#[test]
fn vm20_recipes_carry_no_dpa_offset() {
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");

    // Dispatch-level pin on the DR: NSL equals the floored reserve.
    let entry = lib.get("vm20_deterministic_reserve").unwrap();
    let recipe = entry.as_recipe();
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let prescribed_mort = flat_mortality(0.007);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("VM20_NO_DPA", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);
    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: Some(&prescribed_assumptions),
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let b = compute_reserve_breakdown(&inputs)
        .expect("vm20_deterministic_reserve dispatch must succeed");
    println!(
        "VM-20 DR at anniversary: floored={:.2} offset_total={:.2} nsl={:.2}",
        b.floored_reserve, b.offset_total, b.nsl
    );

    // Config pin: every vm20_* entry is offset-free.
    let mut vm20_count = 0;
    for name in lib.names() {
        if !name.starts_with("vm20_") {
            continue;
        }
        vm20_count += 1;
        let r = lib.get(name).unwrap().as_recipe();
        assert!(
            !r.requires_offsets(),
            "{name} must not carry an offset stack"
        );
    }
    assert!(
        vm20_count >= 7,
        "expected the seven shipped vm20_* entries, found {vm20_count}"
    );

    assert_eq!(b.offset_total, 0.0);
    assert_eq!(b.nsl, b.floored_reserve);
    assert!(b.nsl >= 0.0);
}

#[test]
fn phase11_vm20_dr_missing_prescribed_assumptions_errors() {
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let entry = lib.get("vm20_deterministic_reserve").unwrap();
    let recipe = entry.as_recipe();

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(120);
    let product = UniversalLifeProduct::new("PHASE11_VM20_NOPRESCRIBED", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: None,
        scenario_registry: None, // omitted on purpose
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 120,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let err = compute_reserve_breakdown(&inputs).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("prescribed_assumptions"));
}

// ── Phase 10: CashFlowMethod end-to-end ──────────────────────────

#[test]
fn phase10_cash_flow_method_dispatches_with_basis_discount() {
    // CashFlowMethod with discount_at_naer = false uses the basis
    // discount rate; produces a coherent breakdown end-to-end.
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("PHASE10_CFM", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let recipe = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None, // Phase 10: no scenario binding
                scenario_set: None,
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: false,
            naer_config: None,
        },
        expense_allowance: ExpenseAllowanceSpec::None,
        adequacy_ratio: AdequacyRatioSpec::Unity,
        deficiency: DeficiencySpec::Disabled,
        floors: FloorsSpec::default(),
        offsets: OffsetsSpec::default(),
        aggregation: AggregationSpec::Single,
        stochastic_exclusion: Default::default(),
        reported_reserve_rule: Default::default(),
        reserve_formula: Default::default(),
        projection_basis: Default::default(),
        requires_earned_rate: false,
        premium_mode: Default::default(),
        guaranteed_policy_premium: None,
        nge_crediting: None,
        sr_discount: Default::default(),
    };

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs).expect("CashFlowMethod must dispatch");

    // Internal arithmetic identities hold.
    assert!(breakdown.invariant_residual() < 1e-9);
    // CashFlowMethod doesn't run Alpha/Beta — no segments + no
    // selector_choice on the breakdown.
    assert!(breakdown.segments.is_none());
    assert!(breakdown.selector_choice.is_none());
    // R6: no duration accumulation requested ⇒ field stays None.
    assert!(breakdown.liability_duration.is_none());
}

/// workbook-reserve-validation PR-4 (T-231) regression: on an
/// AtValuation-anchored path the CashFlowMethod PV must start at the
/// PATH HEAD (its first entry IS the first future month). The pre-fix
/// code skipped `valuation_month_index` entries unconditionally,
/// dropping the first v months of flows and mis-dating the rest — DR/SR
/// were wrong at every non-issue valuation (v = 0 masked it in every
/// other test here).
#[test]
fn cfm_prospective_anchors_at_valuation_path_head_for_non_issue_dispatch() {
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("PR4_CFM_V24", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    // A mid-life state: policy month 25 (valuation_month_index = 24).
    let mut state = PolicyState::from_ul_product(&product, 1200.0);
    state.policy_month = 25;
    state.attained_age_months += 24;
    state.account_value = 2_000.0;

    let recipe = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: false,
            naer_config: None,
        },
        expense_allowance: ExpenseAllowanceSpec::None,
        adequacy_ratio: AdequacyRatioSpec::Unity,
        deficiency: DeficiencySpec::Disabled,
        floors: FloorsSpec::default(),
        offsets: OffsetsSpec::default(),
        aggregation: AggregationSpec::Single,
        stochastic_exclusion: Default::default(),
        reported_reserve_rule: Default::default(),
        reserve_formula: Default::default(),
        projection_basis: Default::default(),
        requires_earned_rate: false,
        premium_mode: Default::default(),
        guaranteed_policy_premium: None,
        nge_crediting: None,
        sr_discount: Default::default(),
    };
    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs).expect("CFM must dispatch at v>0");

    // The dispatcher's reprojected path, rebuilt with identical args.
    let path = engine
        .project_reprojected_path(
            &state,
            &product,
            &assumptions,
            1200.0 / product.premium_mode.max(1) as f64,
            12 / product.premium_mode.max(1),
            360,
            None,
        )
        .expect("reprojection");
    let expected = compute_cash_flow_prospective(
        &path,
        0, // AtValuation path: zero entries precede the valuation month
        &DiscountSource::Flat(assumptions.discount_rate),
        None,
        None,
        None,
    );
    assert!(
        (breakdown.prospective_reserve - expected).abs() < 1e-9,
        "CFM prospective {} must anchor at the path head ({})",
        breakdown.prospective_reserve,
        expected
    );
    // Teeth: the pre-fix skip(24) walk yields a materially different PV.
    let prefix_bug = compute_cash_flow_prospective(
        &path,
        24,
        &DiscountSource::Flat(assumptions.discount_rate),
        None,
        None,
        None,
    );
    assert!(
        (breakdown.prospective_reserve - prefix_bug).abs() > 1e-6,
        "regression guard is vacuous — skip(24) matched the anchored PV"
    );
}

#[test]
fn face_override_threading_equals_product_clone() {
    // P4 (perf): the dispatcher injects a per-policy face via
    // `face_amount_override` instead of cloning the product. This must be
    // byte-identical to the old behavior (clone the product, bake the face
    // in, no override). Face differs from the product's default.
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("P4_FACE", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let face = 250_000.0;

    // The per-policy state carries the per-policy death benefit in both
    // arms (the override is orthogonal to state); seed it from the faced
    // product so the comparison isolates the product-face injection.
    let mut faced = product.clone();
    faced.face_amount = face;
    let state = PolicyState::from_ul_product(&faced, 1200.0);

    let recipe = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: false,
            naer_config: None,
        },
        ..Default::default()
    };

    let mk = |product: &UniversalLifeProduct, override_face: Option<f64>| {
        compute_reserve_breakdown(&DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe: &recipe,
            engine: &engine,
            product,
            face_amount_override: override_face,
            assumptions: &assumptions,
            alt_min_assumptions: None,
            prescribed_assumptions: None,
            scenario_registry: None,
            state: &state,
            gross_annual_premium: 1200.0,
            actual_premium_mode: product.premium_mode,
            horizon_months: 360,
            precomputed_solve: None,
            policy_gmp: None,
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        })
        .unwrap()
    };

    // Threaded: original product + override. Clone: faced product, no override.
    let threaded = mk(&product, Some(face));
    let cloned = mk(&faced, None);

    assert_eq!(threaded.nsl.to_bits(), cloned.nsl.to_bits());
    assert_eq!(
        threaded.prospective_reserve.to_bits(),
        cloned.prospective_reserve.to_bits()
    );
    assert_eq!(
        threaded.floored_reserve.to_bits(),
        cloned.floored_reserve.to_bits()
    );
}

#[test]
fn r6_cash_flow_method_populates_liability_duration_only_when_gated() {
    // The CashFlowMethod dispatch surfaces a positive Macaulay liability
    // duration on the breakdown when (and only when) the basis assumptions
    // request accumulation (REQ-520 gating).
    let mort = flat_mortality(0.005);
    let product = UniversalLifeProduct::new("R6_CFM_DUR", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let recipe = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: false,
            naer_config: None,
        },
        ..Default::default()
    };

    // Zero modeled premium ⇒ benefits dominate ⇒ a positive prospective
    // net liability, so the duration is well-defined when gated on.
    // Gated OFF (default) ⇒ None.
    let off = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let inputs_off = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &off,
        alt_min_assumptions: None,
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 0.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let bd_off = compute_reserve_breakdown(&inputs_off).unwrap();
    assert!(bd_off.liability_duration.is_none(), "off ⇒ None");

    // Gated ON ⇒ Some, positive, finite, bounded by the horizon (years).
    let mut on = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    on.accumulate_liability_duration = true;
    let inputs_on = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &on,
        alt_min_assumptions: None,
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 0.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let bd_on = compute_reserve_breakdown(&inputs_on).unwrap();
    assert!(bd_on.prospective_reserve > 0.0, "expected positive net PV");
    let d = bd_on.liability_duration.expect("positive PV ⇒ duration");
    assert!(d > 0.0 && d < 30.0, "duration {d} out of plausible range");
    // The reserve itself is byte-identical with and without accumulation.
    assert_eq!(bd_off.nsl.to_bits(), bd_on.nsl.to_bits());
}

#[test]
fn phase11_cash_flow_method_with_naer_constant_dispatches() {
    // Phase 11: discount_at_naer = true with naer_config = Some
    // (Constant strategy) dispatches end-to-end. Phase 10's previous
    // "errors_until_phase_11" expectation is now superseded — Phase 11
    // wired the NAER discount path.
    use crate::naer::{NaerConfig, ReinvestmentStrategy};

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(120);
    let product = UniversalLifeProduct::new("PHASE11_NAER_CONST", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let recipe = ReserveRecipe {
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(NaerConfig {
                gross_yield: 0.045,
                default_charge: 0.0010,
                expense_charge: 0.0015,
                reinvestment_strategy: ReinvestmentStrategy::Constant,
            }),
        },
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Default::default(),
            }],
        },
        ..Default::default()
    };
    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 120,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs)
        .expect("CashFlowMethod with NAER Constant must dispatch");
    assert!(breakdown.invariant_residual() < 1e-9);
}

#[test]
fn phase11_cash_flow_method_with_naer_missing_config_errors_clearly() {
    // discount_at_naer = true with naer_config = None must error
    // with a clear message.
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(120);
    let product = UniversalLifeProduct::new("PHASE11_NAER_MISSING", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let recipe = ReserveRecipe {
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: None,
        },
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Default::default(),
            }],
        },
        ..Default::default()
    };
    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 120,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let err = compute_reserve_breakdown(&inputs).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("naer_config"));
}

#[test]
fn phase11_naer_portfolio_rollover_without_scenario_errors() {
    // PortfolioRollover requires a bound scenario (Phase 12+). Phase 11
    // dispatch errors clearly.
    use crate::naer::{NaerConfig, ReinvestmentStrategy};
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(120);
    let product = UniversalLifeProduct::new("PHASE11_ROLLOVER_NYI", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let recipe = ReserveRecipe {
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(NaerConfig {
                gross_yield: 0.045,
                default_charge: 0.0010,
                expense_charge: 0.0015,
                reinvestment_strategy: ReinvestmentStrategy::PortfolioRollover {
                    spread_over_treasury: 0.015,
                },
            }),
        },
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Default::default(),
            }],
        },
        ..Default::default()
    };
    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 120,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let err = compute_reserve_breakdown(&inputs).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("Phase 12+"));
}

// ── Phase 9: per-aggregation-evaluation loop ─────────────────────

#[test]
fn phase9_cte_aggregation_with_single_scenario_returns_that_scenario() {
    // CTE on N=1 returns the single scenario's NSL — verifies the
    // aggregation loop wires through correctly even before scenario
    // binding lands in Phase 10.
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_min_mort = flat_mortality(0.008);
    let alt_min_assumptions = FlexibleAssumptions::new(&alt_min_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("PHASE9_CTE_N1", 35, 100_000.0, 1133.31)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1133.31);

    // Same recipe as ul_crvm but with CTE(70) aggregation.
    let recipe = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![
                ProjectionPathSpec {
                    name: "at_issue".into(),
                    anchor: ProjectionAnchor::AtIssue,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Some(crate::reserve_recipe::PathFundingSpec::HybridSeed),
                },
                ProjectionPathSpec {
                    name: "reprojected".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Default::default(),
                },
            ],
        },
        valuation_premium: ValuationPremiumSpec::TwoTierAlphaBeta {
            solve_against: "at_issue".into(),
        },
        expense_allowance: ExpenseAllowanceSpec::UlCrvm1980,
        adequacy_ratio: AdequacyRatioSpec::Unity,
        deficiency: DeficiencySpec::Disabled,
        floors: FloorsSpec::default(),
        offsets: OffsetsSpec::default(),
        aggregation: AggregationSpec::Cte { level: 0.7 },
        stochastic_exclusion: Default::default(),
        reported_reserve_rule: Default::default(),
        reserve_formula: Default::default(),
        projection_basis: Default::default(),
        requires_earned_rate: false,
        premium_mode: Default::default(),
        guaranteed_policy_premium: None,
        nge_crediting: None,
        sr_discount: Default::default(),
    };

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: Some(&alt_min_assumptions),
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1133.31,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown =
        compute_reserve_breakdown(&inputs).expect("CTE aggregation with N=1 must succeed");

    // Aggregation populated.
    let scenario_breakdowns = breakdown
        .scenario_breakdowns
        .as_ref()
        .expect("scenario_breakdowns set");
    assert_eq!(scenario_breakdowns.len(), 1);
    let agg_meta = breakdown
        .aggregation_metadata
        .as_ref()
        .expect("aggregation_metadata set");
    use crate::aggregation::AggregationKind;
    assert_eq!(agg_meta.kind, AggregationKind::Cte);
    assert_eq!(agg_meta.scenario_count, 1);

    // CTE(70) on a single-element vector returns that element.
    let inner_nsl = scenario_breakdowns[0].nsl;
    assert!(
        (breakdown.nsl - inner_nsl).abs() < 1e-12,
        "CTE on N=1 must return the single scenario's NSL"
    );
}

#[test]
fn phase9_weighted_avg_with_single_scenario_returns_that_scenario() {
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("PHASE9_WAVG_N1", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    // Default identity recipe with WeightedAvg aggregation override.
    let recipe = ReserveRecipe {
        aggregation: AggregationSpec::WeightedAvg { weights: None },
        ..Default::default()
    };
    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs).expect("WeightedAvg with N=1 must succeed");
    let inner = &breakdown.scenario_breakdowns.as_ref().unwrap()[0];
    // simple mean of one value = the value
    assert!((breakdown.nsl - inner.nsl).abs() < 1e-12);
}

// ── Phase 9: non-issue dispatch ──────────────────────────────────

#[test]
fn phase9_zero_policy_month_returns_clear_error() {
    // policy_month is 1-indexed; 0 is invalid.
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(120);
    let product = UniversalLifeProduct::new("PHASE9_ZERO_MONTH", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let mut state = PolicyState::from_ul_product(&product, 1200.0);
    state.policy_month = 0;

    let recipe = ReserveRecipe::default();
    let inputs = dispatcher_inputs(
        &recipe,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        1200.0,
    );
    let err = compute_reserve_breakdown(&inputs).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("1-indexed"));
}

#[test]
fn phase9_identity_recipe_dispatches_at_non_issue_month() {
    // Identity recipe dispatched at policy_month = 13 (year 2 anniversary)
    // hands off to project_inner_loop, which already handles arbitrary
    // policy_month — should produce a coherent breakdown.
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("PHASE9_IDENT_NONISSUE", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let mut state = PolicyState::from_ul_product(&product, 1200.0);
    state.policy_month = 13;
    state.attained_age_months = 35 * 12 + 12; // age 36

    let recipe = ReserveRecipe::default();
    let inputs = dispatcher_inputs(
        &recipe,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        1200.0,
    );
    let breakdown = compute_reserve_breakdown(&inputs)
        .expect("identity dispatch at non-issue month must succeed");
    assert!(breakdown.invariant_residual() < 1e-9);
}

#[test]
fn phase9_ul_crvm_dispatches_at_non_issue_month_with_coherent_breakdown() {
    // Full UL-CRVM recipe (TwoTierAlphaBeta + alt-min + floors + DPA)
    // at policy_month = 13 (start of year 2). Verifies the new
    // prospective_reserve_at_month wiring + month_in_year DPA + valuation
    // month index propagation through floors are all internally consistent.
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_min_mort = flat_mortality(0.008);
    let alt_min_assumptions = FlexibleAssumptions::new(&alt_min_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("PHASE9_ULCRVM_NONISSUE", 35, 100_000.0, 1133.31)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let mut state = PolicyState::from_ul_product(&product, 1133.31);
    state.policy_month = 13;
    state.attained_age_months = 35 * 12 + 12;

    let recipe = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![
                ProjectionPathSpec {
                    name: "at_issue".into(),
                    anchor: ProjectionAnchor::AtIssue,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Some(crate::reserve_recipe::PathFundingSpec::HybridSeed),
                },
                ProjectionPathSpec {
                    name: "reprojected".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Default::default(),
                },
            ],
        },
        valuation_premium: ValuationPremiumSpec::TwoTierAlphaBeta {
            solve_against: "at_issue".into(),
        },
        expense_allowance: ExpenseAllowanceSpec::UlCrvm1980,
        adequacy_ratio: AdequacyRatioSpec::Unity,
        deficiency: DeficiencySpec::Disabled,
        floors: FloorsSpec {
            stack: vec![FloorKind::Zero, FloorKind::CashSurrenderValue],
        },
        offsets: OffsetsSpec {
            stack: vec![OffsetKind::DeferredPremiumAsset {
                modal_factor: ModalFactor::LevelModal,
            }],
        },
        aggregation: AggregationSpec::Single,
        stochastic_exclusion: Default::default(),
        reported_reserve_rule: Default::default(),
        reserve_formula: Default::default(),
        projection_basis: Default::default(),
        requires_earned_rate: false,
        premium_mode: Default::default(),
        guaranteed_policy_premium: None,
        nge_crediting: None,
        sr_discount: Default::default(),
    };

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: Some(&alt_min_assumptions),
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1133.31,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs)
        .expect("UL-CRVM dispatch at non-issue month must succeed");

    // Internal arithmetic identities hold.
    assert!(
        breakdown.invariant_residual() < 1e-9,
        "ReserveBreakdown drift at non-issue: residual = {}",
        breakdown.invariant_residual()
    );

    // At month 13 (start of year 2) with E > 0, the prospective
    // reserve = E / (l[12] × v_12) — small positive, NOT zero
    // (non-trivial result distinguishing this from at-issue).
    assert!(
        breakdown.prospective_reserve > 0.0,
        "at month 13 with E > 0, prospective should be positive (E carry); \
         got {}",
        breakdown.prospective_reserve
    );
}

// ── Missing alt-min assumptions returns clear error ───────────────

#[test]
fn alt_min_recipe_without_alt_min_assumptions_errors() {
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(120);
    let product = UniversalLifeProduct::new("PHASE5_ALTMIN", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let recipe = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![
                ProjectionPathSpec {
                    name: "at_issue".into(),
                    anchor: ProjectionAnchor::AtIssue,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Some(crate::reserve_recipe::PathFundingSpec::HybridSeed),
                },
                ProjectionPathSpec {
                    name: "reprojected".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Default::default(),
                },
            ],
        },
        valuation_premium: ValuationPremiumSpec::TwoTierAlphaBeta {
            solve_against: "at_issue".into(),
        },
        expense_allowance: ExpenseAllowanceSpec::UlCrvm1980,
        adequacy_ratio: AdequacyRatioSpec::Unity,
        deficiency: DeficiencySpec::AltMinBasis {
            assumption_set: "alt_min_test".into(),
            gate_premium: Default::default(),
        },
        floors: FloorsSpec::default(),
        offsets: OffsetsSpec::default(),
        aggregation: AggregationSpec::Single,
        stochastic_exclusion: Default::default(),
        reported_reserve_rule: Default::default(),
        reserve_formula: Default::default(),
        projection_basis: Default::default(),
        requires_earned_rate: false,
        premium_mode: Default::default(),
        guaranteed_policy_premium: None,
        nge_crediting: None,
        sr_discount: Default::default(),
    };
    let inputs = dispatcher_inputs(
        &recipe,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        1200.0,
    );
    let err = compute_reserve_breakdown(&inputs).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("alt_min_assumptions"));
}

/// Deficient-premium golden fix (2026-07-15): the deficiency gate
/// compares LEVEL MONTHLY equivalents — gross_annual/12 vs the (monthly)
/// basic Beta. The pre-fix code compared annual gross to monthly Beta,
/// biasing the gate ×12 against firing (deficiency was unreachable for
/// any self-sustaining policy).
#[test]
fn deficiency_gate_compares_level_monthly_equivalents() {
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    // Alt-min: heavier mortality + lower discount — conservative, so the
    // alt-min reserve exceeds basic and the addition is positive when
    // the gate opens.
    let alt_mort = flat_mortality(0.010);
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, 0.03).with_max_months(360);
    let product = UniversalLifeProduct::new("GATE_UNITS", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let recipe = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![
                ProjectionPathSpec {
                    name: "at_issue".into(),
                    anchor: ProjectionAnchor::AtIssue,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Some(crate::reserve_recipe::PathFundingSpec::HybridSeed),
                },
                ProjectionPathSpec {
                    name: "reprojected".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Default::default(),
                },
            ],
        },
        valuation_premium: ValuationPremiumSpec::TwoTierAlphaBeta {
            solve_against: "at_issue".into(),
        },
        expense_allowance: ExpenseAllowanceSpec::UlCrvm1980,
        adequacy_ratio: AdequacyRatioSpec::Unity,
        deficiency: DeficiencySpec::AltMinBasis {
            assumption_set: "alt_min_test".into(),
            gate_premium: Default::default(),
        },
        floors: FloorsSpec::default(),
        offsets: OffsetsSpec::default(),
        aggregation: AggregationSpec::Single,
        stochastic_exclusion: Default::default(),
        reported_reserve_rule: Default::default(),
        reserve_formula: Default::default(),
        projection_basis: Default::default(),
        requires_earned_rate: false,
        premium_mode: Default::default(),
        guaranteed_policy_premium: None,
        nge_crediting: None,
        sr_discount: Default::default(),
    };

    let dispatch = |gross: f64| {
        let inputs = DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe: &recipe,
            engine: &engine,
            product: &product,
            assumptions: &assumptions,
            alt_min_assumptions: Some(&alt_assumptions),
            prescribed_assumptions: None,
            scenario_registry: None,
            state: &state,
            gross_annual_premium: gross,
            actual_premium_mode: product.premium_mode,
            horizon_months: 360,
            precomputed_solve: None,
            policy_gmp: None,
            face_amount_override: None,
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        };
        compute_reserve_breakdown(&inputs).expect("alt-min dispatch")
    };

    // Read the basic Beta (monthly) off a first dispatch.
    let probe = dispatch(1200.0);
    let beta_monthly = probe.beta.expect("TwoTierAlphaBeta emits beta");
    let beta_annualized = beta_monthly * 12.0;
    assert!(
        probe.alpha.is_some(),
        "sanity: the Alpha/Beta solve ran on the basic basis"
    );

    // 10% below the annualized Beta → deficient, and the conservative
    // alt-min basis produces a positive addition. (Beta itself moves
    // WEAKLY with gross — the at-issue construct's opening AV is the
    // gross annual premium — so the bracket must be wider than the
    // Beta drift; 10% dwarfs it.)
    let deficient = dispatch(beta_annualized * 0.9);
    assert!(
        deficient.deficiency_addition > 0.0,
        "gross {:.4}/yr (10% under Beta {:.4}/mo ×12) must fire the gate; addition = {}",
        beta_annualized * 0.9,
        beta_monthly,
        deficient.deficiency_addition
    );

    // 10% above → fully priced, no addition. (Under the pre-fix
    // annual-vs-monthly comparison BOTH cases returned zero.)
    let priced = dispatch(beta_annualized * 1.1);
    assert_eq!(
        priced.deficiency_addition, 0.0,
        "gross above the annualized Beta must not fire the gate"
    );
}

// ── Phase 6 integration: dispatcher dispatches the flexible-UL CRVM library entry ──

/// Loads the workspace valuation-method library, looks up the
/// `ul_crvm_model_reg` entry (which replaced Phase 6's `ul_crvm_basic`,
/// retired 2026-09-29), and dispatches a real
/// reserve evaluation through the recipe end-to-end. This is the
/// canonical demonstration that Phases 1-5 compose into a working
/// pre-VM-20 statutory reserve calc driven entirely by config (no
/// product-specific code paths in the engine).
#[test]
fn phase6_workspace_library_ul_crvm_dispatches() {
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");

    let entry = lib
        .get("ul_crvm_model_reg")
        .expect("the workspace library must ship `ul_crvm_model_reg`");
    let recipe = entry.as_recipe();

    // Engine-gating helpers should reflect the full UL-CRVM shape.
    assert!(recipe.requires_at_issue_projection());
    assert!(recipe.requires_alpha_beta_solve());
    assert_eq!(recipe.requires_alt_min_basis(), Some("alt_min_1980_cso"));
    // No DPA offset on flexible-premium UL: the r-ratio handles funding
    // adequacy, so the offsets stack is empty.
    assert!(!recipe.requires_offsets());
    assert!(!recipe.is_identity_inner());
    // audit-perf P3: the production statutory recipe must engage the
    // solve cache (its at-issue TwoTier solve is firing-invariant). The
    // alt-min deficiency overlay re-solves recursively with `None`, so
    // only the basic basis solve is cached — exactly as intended.
    assert!(
        recipe.cacheable_at_issue_solve().is_some(),
        "ul_crvm_model_reg must engage the at-issue solve cache"
    );

    // Build a synthetic product + basic + alt-min assumptions and
    // dispatch the recipe at issue. The at-issue zero-reserve invariant
    // (Phase 2) means prospective ≈ Alpha + E; with no DPA offset the
    // NSL is just the floored prospective (CSV floor binds when AV > it).
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    // Alt-min basis with slightly higher mortality (the regulator's
    // conservative case) — the deficiency overlay's recursive solve
    // must produce a coherent breakdown under it.
    let alt_min_mort = flat_mortality(0.008);
    let alt_min_assumptions = FlexibleAssumptions::new(&alt_min_mort, 0.035).with_max_months(360);

    let product = UniversalLifeProduct::new("PHASE6_UL_CRVM", 35, 100_000.0, 1133.31)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1133.31);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: Some(&alt_min_assumptions),
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1133.31,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs)
        .expect("ul_crvm_model_reg dispatch must succeed at issue");

    // Phase 9: at-issue prospective = Alpha + E (positive).
    assert!(
        breakdown.prospective_reserve > 0.0,
        "at-issue prospective should be Alpha + E (positive); got {}",
        breakdown.prospective_reserve
    );

    // No DPA: the offsets stack is empty, so NSL gets no offset.
    assert_eq!(
        breakdown.offset_total, 0.0,
        "no DPA on flexible-premium UL: offset_total = {}",
        breakdown.offset_total
    );
    assert!(breakdown.offset_values.is_empty(), "no offsets");

    // Floor stack ran with Zero + CSV + TabularCost — three values
    // captured (whether or not any bound).
    assert_eq!(
        breakdown.floor_values.len(),
        3,
        "floor stack should evaluate Zero + CSV + TabularCost"
    );

    // Internal arithmetic identities hold.
    assert!(
        breakdown.invariant_residual() < 1e-9,
        "ReserveBreakdown internal arithmetic drifted: residual = {}",
        breakdown.invariant_residual()
    );

    // NSL = floored_reserve + offset_total. With no offset, NSL equals
    // the floored prospective (CSV floor = AV − surrender charge binds
    // whenever AV exceeds the small Alpha+E prospective).
    assert!((breakdown.nsl - breakdown.floored_reserve - breakdown.offset_total).abs() < 1e-9);
}

/// T-321: the workspace library ships `ul_crvm_model_reg` with the
/// full Model Reg shape — GMP-funded single path serving the solve,
/// the GMF-track adequacy slot, and the GMP deficiency gate — and it
/// engages the at-issue solve cache. Loading through the library also
/// proves the REQ-342 binding validation passes at normalize time.
#[test]
fn workspace_library_ul_crvm_model_reg_shape() {
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let entry = lib
        .get("ul_crvm_model_reg")
        .expect("workspace library must ship `ul_crvm_model_reg`");
    let recipe = entry.as_recipe();

    assert!(recipe.requires_at_issue_projection());
    assert!(recipe.requires_alpha_beta_solve());
    assert_eq!(recipe.requires_alt_min_basis(), Some("alt_min_1980_cso"));
    assert!(!recipe.requires_offsets());
    match &recipe.projections {
        ProjectionsSpec::Named { paths } => {
            assert_eq!(paths.len(), 1, "single GMP-funded path — no reprojection");
            assert_eq!(paths[0].name, "gmp_track");
            assert_eq!(paths[0].funding, Some(PathFundingSpec::GmpSolve));
        }
        other => panic!("expected Named projections, got {other:?}"),
    }
    assert!(matches!(
        &recipe.adequacy_ratio,
        AdequacyRatioSpec::RRatioGmfTrack { gmf_path } if gmf_path == "gmp_track"
    ));
    assert!(matches!(
        recipe.deficiency,
        DeficiencySpec::AltMinBasis {
            gate_premium: GatePremiumSpec::Gmp,
            ..
        }
    ));
    // T-320: the Model Reg production entry must engage the solve cache.
    assert_eq!(recipe.cacheable_at_issue_solve(), Some("gmp_track"));
}

/// Regression for issue #6: the flexible-UL CRVM dispatcher must not
/// fail with `ReserveCalculationFailed` for high-issue-age policies
/// whose at-issue path runs past the mortality table's last covered
/// policy year (and the GMP solve with it). Mirrors
/// `phase6_workspace_library_ul_crvm_dispatches`
/// but at issue age 65 with a horizon that crosses the 50-year
/// coverage boundary — the production fixture from Slice 5b.
#[test]
fn ul_crvm_dispatches_for_high_issue_age_past_table_coverage() {
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let entry = lib
        .get("ul_crvm_model_reg")
        .expect("workspace library must ship `ul_crvm_model_reg`");
    let recipe = entry.as_recipe();

    // 51 policy years × 12 = 612 months — one full year past the
    // `flat_mortality` helper's 50-year coverage. At issue age 65
    // this is the production failure shape.
    let horizon_months = 612u32;
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(horizon_months);
    let alt_min_mort = flat_mortality(0.008);
    let alt_min_assumptions =
        FlexibleAssumptions::new(&alt_min_mort, 0.035).with_max_months(horizon_months);

    let product = UniversalLifeProduct::new("ISSUE6_UL_CRVM", 65, 100_000.0, 1133.31)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1133.31);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: Some(&alt_min_assumptions),
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1133.31,
        horizon_months,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };

    let breakdown = compute_reserve_breakdown(&inputs).expect(
        "ul_crvm_model_reg must dispatch for issue age 65 with at-issue path past table coverage",
    );

    // Phase 2 invariant: at-issue prospective = Alpha + E (positive).
    // Pre-fix this never returned — `derive_commutation_path` raised
    // `FlexibleProduct("No mortality rate for issue_age=65, policy_year=51 …")`
    // and the dispatcher propagated the error, surfacing as a
    // `ReserveCalculationFailed` diagnostic in the ALM.
    assert!(
        breakdown.prospective_reserve > 0.0,
        "at-issue prospective should be Alpha + E (positive); got {}",
        breakdown.prospective_reserve
    );
    assert!(
        breakdown.invariant_residual() < 1e-9,
        "ReserveBreakdown internal arithmetic drifted: residual = {}",
        breakdown.invariant_residual()
    );
}

// ── xxx-axxx (T-460/T-461): segmented deficiency dispatch ─────────

/// Programmatic XXX-shaped recipe: Segmented premium (manual
/// boundaries) + segmented_alt_min deficiency on the actual-gross
/// gate.
fn segmented_alt_min_recipe() -> ReserveRecipe {
    use crate::segmentation::SegmentBoundaryRule;
    ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![
                ProjectionPathSpec {
                    name: "at_issue".into(),
                    anchor: ProjectionAnchor::AtIssue,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Some(PathFundingSpec::HybridSeed),
                },
                ProjectionPathSpec {
                    name: "reprojected".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: None,
                },
            ],
        },
        valuation_premium: ValuationPremiumSpec::Segmented {
            solve_against: "at_issue".into(),
            boundary_rule: SegmentBoundaryRule::Manual {
                months: vec![13, 121],
            },
        },
        expense_allowance: ExpenseAllowanceSpec::UlCrvm1980,
        adequacy_ratio: AdequacyRatioSpec::Unity,
        deficiency: DeficiencySpec::SegmentedAltMin {
            assumption_set: "xxx_deficiency_test".into(),
            gate_premium: GatePremiumSpec::ActualGross,
        },
        floors: FloorsSpec::default(),
        offsets: OffsetsSpec::default(),
        aggregation: AggregationSpec::Single,
        stochastic_exclusion: Default::default(),
        reported_reserve_rule: Default::default(),
        reserve_formula: Default::default(),
        projection_basis: Default::default(),
        requires_earned_rate: false,
        premium_mode: Default::default(),
        guaranteed_policy_premium: None,
        nge_crediting: None,
        sr_discount: Default::default(),
    }
}

fn segmented_alt_min_inputs<'a>(
    recipe: &'a ReserveRecipe,
    engine: &'a FlexibleProductEngine,
    product: &'a UniversalLifeProduct,
    assumptions: &'a FlexibleAssumptions<'a>,
    alt: Option<&'a FlexibleAssumptions<'a>>,
    state: &'a PolicyState,
    gross: f64,
) -> DispatcherInputs<'a> {
    DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe,
        engine,
        product,
        assumptions,
        alt_min_assumptions: alt,
        prescribed_assumptions: None,
        scenario_registry: None,
        state,
        gross_annual_premium: gross,
        actual_premium_mode: product.premium_mode,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    }
}

/// The segmented arm reads the cached deficiency-basis solve and stays
/// bit-identical to a cold firing that derives it.
#[test]
fn segmented_alt_min_cache_hit_is_bit_identical_to_cold_firing() {
    use crate::inner_loop::InnerLoopValuation;

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_mort = flat_mortality(0.008);
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, 0.035).with_max_months(360);
    let gross = 240.0;
    let product = UniversalLifeProduct::new("XXX_SEG_CACHE", 35, 100_000.0, gross);
    let engine = FlexibleProductEngine::new();

    let recipe = segmented_alt_min_recipe();
    assert_eq!(recipe.cacheable_at_issue_solve(), Some("at_issue"));
    let valuation = InnerLoopValuation {
        basis_name: "stat".to_string(),
        assumptions: FlexibleAssumptions::new(&mort, 0.04).with_max_months(360),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe.clone()),
        prescribed_assumptions: None,
        alt_min_assumptions: Some(FlexibleAssumptions::new(&alt_mort, 0.035).with_max_months(360)),
        scenario_registry: None,
    };
    let solve = engine
        .build_at_issue_solve(
            &product,
            &valuation,
            gross / 12.0,
            1,
            product.face_amount,
            None,
        )
        .expect("segmented recipe must build a cacheable solve");
    assert!(
        solve
            .alt_min
            .as_ref()
            .is_some_and(|a| a.segment_solves.is_some()),
        "the deficiency-basis segment solves must be cached"
    );

    for vm in [1u32, 25, 121, 241] {
        let mut state = PolicyState::from_ul_product(&product, gross);
        state.policy_month = vm;
        state.attained_age_months = product.issue_age * 12 + (vm - 1);
        let mut cold = segmented_alt_min_inputs(
            &recipe,
            &engine,
            &product,
            &assumptions,
            Some(&alt_assumptions),
            &state,
            gross,
        );
        let fresh = compute_reserve_breakdown(&cold).unwrap();
        cold.precomputed_solve = Some(&solve);
        let cached = compute_reserve_breakdown(&cold).unwrap();

        assert_eq!(
            fresh.deficiency_addition.to_bits(),
            cached.deficiency_addition.to_bits(),
            "deficiency_addition drift at vm={vm}"
        );
        assert_eq!(fresh.crvm_reserve.to_bits(), cached.crvm_reserve.to_bits());
        let (f, c) = (
            fresh.segment_deficiency.unwrap(),
            cached.segment_deficiency.unwrap(),
        );
        assert_eq!(f.len(), c.len());
        for (f, c) in f.iter().zip(&c) {
            assert_eq!(f.deficiency_beta.to_bits(), c.deficiency_beta.to_bits());
            assert_eq!(f.pv_shortfall.to_bits(), c.pv_shortfall.to_bits());
        }
    }
}

/// T-460: the arm fires on a deficient gross, decomposes per segment,
/// and its sum IS the addition (REQ-440/443). The deficiency-basis
/// betas come from the ALT solve (REQ-441) — pinned by recomputing
/// them independently and comparing bit-for-bit.
#[test]
fn segmented_alt_min_dispatch_fires_and_decomposes() {
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_mort = flat_mortality(0.008);
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, 0.035).with_max_months(360);
    // Gross 240/yr = 20/mo sits well below the deficiency-basis
    // segment betas (~40+/mo on this fixture) — every solved segment
    // is deficient.
    let gross = 240.0;
    let product = UniversalLifeProduct::new("XXX_SEG_DEF", 35, 100_000.0, gross);
    let engine = FlexibleProductEngine::new();
    let mut state = PolicyState::from_ul_product(&product, gross);
    state.policy_month = 25; // v = 24
    state.attained_age_months = 35 * 12 + 24;

    let recipe = segmented_alt_min_recipe();
    let inputs = segmented_alt_min_inputs(
        &recipe,
        &engine,
        &product,
        &assumptions,
        Some(&alt_assumptions),
        &state,
        gross,
    );
    let b = compute_reserve_breakdown(&inputs).expect("segmented_alt_min dispatch");

    assert!(
        b.deficiency_addition > 0.0,
        "gross 20/mo below every segment beta must fire: {}",
        b.deficiency_addition
    );
    let segs = b
        .segment_deficiency
        .as_ref()
        .expect("segmented_alt_min must populate segment_deficiency");
    assert_eq!(
        segs.len(),
        3,
        "manual [13, 121] on a to-maturity path = 3 segments"
    );
    let sum: f64 = segs.iter().map(|d| d.pv_shortfall).sum();
    assert!(
        (b.deficiency_addition - sum).abs() < 1e-9,
        "addition {} ≠ per-segment sum {}",
        b.deficiency_addition,
        sum
    );
    assert!(segs.iter().all(|d| d.gate_premium_monthly == gross / 12.0));
    // REQ-441: the betas are the DEFICIENCY-basis per-segment solves —
    // recompute the alt solve independently and compare bit-for-bit.
    let at_issue_horizon = (product.maturity_age * 12).saturating_sub(product.issue_age * 12);
    let alt_path = engine
        .project_at_issue_path(&product, &alt_assumptions, gross, at_issue_horizon, None)
        .unwrap();
    let alt_solve = derive_at_issue_solve(
        &alt_path,
        &alt_assumptions,
        product.issue_age,
        None,
        &recipe.valuation_premium,
        &recipe.expense_allowance,
    )
    .unwrap();
    let want = alt_solve.segment_solves.unwrap();
    for (d, w) in segs.iter().zip(want.iter()) {
        assert_eq!(
            d.deficiency_beta.to_bits(),
            w.alpha_beta.beta.to_bits(),
            "segment beta must be the alt-basis solve's"
        );
    }
    assert!(
        b.invariant_residual() < 1e-9,
        "breakdown arithmetic drift: {}",
        b.invariant_residual()
    );

    // Priced gross (above the betas): the gate closes, the audit
    // still decomposes (deficient = false, zero shortfalls).
    let priced = 1_200.0;
    let inputs2 = segmented_alt_min_inputs(
        &recipe,
        &engine,
        &product,
        &assumptions,
        Some(&alt_assumptions),
        &state,
        priced,
    );
    let b2 = compute_reserve_breakdown(&inputs2).expect("priced dispatch");
    assert_eq!(b2.deficiency_addition, 0.0);
    assert!(
        b2.segment_deficiency
            .as_ref()
            .unwrap()
            .iter()
            .all(|d| !d.deficient && d.pv_shortfall == 0.0)
    );
}

/// T-460: missing alt-min assumptions fail loudly, naming the set.
#[test]
fn segmented_alt_min_requires_alt_assumptions() {
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("XXX_SEG_NOALT", 35, 100_000.0, 240.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 240.0);
    let recipe = segmented_alt_min_recipe();
    let inputs = segmented_alt_min_inputs(
        &recipe,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        240.0,
    );
    let err = compute_reserve_breakdown(&inputs).unwrap_err().to_string();
    assert!(
        err.contains("xxx_deficiency_test"),
        "error must name the assumption set: {err}"
    );
}

/// T-460: a gmp_solve-funded solve path under segmented_alt_min is
/// refused (the deficiency-basis track would need its own alt GMP).
#[test]
fn segmented_alt_min_refuses_gmp_funded_solve_path() {
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_mort = flat_mortality(0.008);
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("XXX_SEG_GMPPATH", 35, 100_000.0, 240.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 240.0);
    let mut recipe = segmented_alt_min_recipe();
    if let ProjectionsSpec::Named { paths } = &mut recipe.projections {
        paths[0].funding = Some(PathFundingSpec::GmpSolve);
    }
    let inputs = segmented_alt_min_inputs(
        &recipe,
        &engine,
        &product,
        &assumptions,
        Some(&alt_assumptions),
        &state,
        240.0,
    );
    let err = compute_reserve_breakdown(&inputs).unwrap_err().to_string();
    assert!(
        err.contains("not supported"),
        "gmp-funded solve path must be refused: {err}"
    );
}

/// T-461: the per-segment deficiency detail reaches the calculation
/// trace (mirroring the per-segment Alpha/Beta leaves).
#[test]
fn segmented_alt_min_trace_emits_per_segment_records() {
    use actuarial_math::trace::TraceCollector;
    use std::collections::HashSet;

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_mort = flat_mortality(0.008);
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("XXX_SEG_TRACE", 35, 100_000.0, 240.0);
    let mut filter = HashSet::new();
    filter.insert("PSEG".to_string());
    let collector = TraceCollector::new(filter);
    let engine = FlexibleProductEngine::new().with_trace_collector(collector.clone());
    let mut state = PolicyState::from_ul_product(&product, 240.0);
    state.policy_month = 25;
    state.attained_age_months = 35 * 12 + 24;

    let recipe = segmented_alt_min_recipe();
    let inputs = segmented_alt_min_inputs(
        &recipe,
        &engine,
        &product,
        &assumptions,
        Some(&alt_assumptions),
        &state,
        240.0,
    );
    let b = compute_reserve_breakdown(&inputs).expect("dispatch");
    crate::reserve_trace::emit_breakdown(&engine, &b, "PSEG", 24, "xxx_stat");

    let snap = collector.snapshot();
    let records = snap.get("PSEG").expect("trace records for PSEG");
    let fields: Vec<&str> = records.iter().map(|r| r.field.as_str()).collect();
    for want in [
        "reserve.xxx_stat.segment_deficiency[0].beta",
        "reserve.xxx_stat.segment_deficiency[0].pv_shortfall",
        "reserve.xxx_stat.segment_deficiency[2].pv_shortfall",
    ] {
        assert!(
            fields.contains(&want),
            "trace missing {want}; got {fields:?}"
        );
    }
}

// ── xxx-axxx (T-481/T-482): era routing + segmented deficiency E2E ──

/// Resolve the era-routed deficiency view + built mortality for an
/// issue date, through the REAL registries (the same resolution path
/// aux_resolver walks).
fn xxx_era_mortality(
    issue: chrono::NaiveDate,
    registry: &actuarial_math::common::RateTableRegistry,
) -> Option<(actuarial_math::mortality::MortalityAssumptionSet, f64, bool)> {
    use crate::assumption_bundle::build_mortality_from_bundle;
    let ar = crate::test_fixtures::assumption_registry();
    let bundle = ar.resolve_bundle("ulsg_xxx_deficiency", issue)?;
    let has_x = bundle
        .effective_mortality_adjustments()
        .iter()
        .any(|a| a.name == "Regulation XXX X-Factor");
    let chars = {
        let mut m = std::collections::HashMap::new();
        m.insert("Gender".to_string(), "M".to_string());
        m.insert("Risk_Class".to_string(), "NS".to_string());
        m
    };
    let mort = build_mortality_from_bundle(bundle, registry, &chars).ok()?;
    Some((mort, bundle.discount_rate(), has_x))
}

/// T-481 (REQ-460/461): the shared bundle_id era-routes by issue
/// date — 2000 → the 1980-CSO vintage (no X-factor row), 2010 → the
/// 2001-CSO vintage (X-factor row present), and a pre-window date
/// resolves to nothing.
#[test]
fn xxx_era_bundles_route_by_issue_date() {
    let ar = crate::test_fixtures::assumption_registry();
    let d = |y: i32, m: u32, day: u32| chrono::NaiveDate::from_ymd_opt(y, m, day).unwrap();

    let era1980 = ar
        .resolve_bundle("ulsg_xxx_deficiency", d(2000, 6, 1))
        .expect("2000 issue resolves the 1980-CSO era");
    assert!(
        !era1980
            .effective_mortality_adjustments()
            .iter()
            .any(|a| a.name == "Regulation XXX X-Factor"),
        "the 1980-CSO era carries no X-factors"
    );
    let era2001 = ar
        .resolve_bundle("ulsg_xxx_deficiency", d(2010, 6, 1))
        .expect("2010 issue resolves the 2001-CSO era");
    assert!(
        era2001
            .effective_mortality_adjustments()
            .iter()
            .any(|a| a.name == "Regulation XXX X-Factor"),
        "the 2001-CSO era carries the X-factor row"
    );
    // REQ-461: an uncovered issue date resolves nothing (the aux
    // resolver surfaces its existing named error on None).
    assert!(
        ar.resolve_bundle("ulsg_xxx_deficiency", d(1970, 6, 1))
            .is_none(),
        "a pre-window issue date must not resolve"
    );
}

/// T-482 (DEC-405 — actuary sign-off before golden pins): the
/// end-to-end XXX dispatch on the REAL workspace data. Asserts:
/// (a) the recipe fires when the gross sits below the deficiency-
/// basis segment betas; (b) the addition strictly DECREASES as the
/// X-factor decreases (the whole point of X-factors); (c) the
/// per-segment decomposition sums to the addition; (d) the two eras
/// produce different additions on the same contract.
#[test]
fn xxx_segmented_deficiency_end_to_end() {
    use crate::product_config::{PolicyInputs, ProductConfigFile};

    let lib = crate::test_fixtures::method_library();
    let entry = lib
        .get("xxx_segmented_deficiency")
        .expect("xxx_segmented_deficiency in library");
    let recipe = entry.as_recipe();
    assert_eq!(recipe.requires_alt_min_basis(), Some("xxx_deficiency"));

    let registry = crate::test_fixtures::rate_table_registry();
    let mut characteristics = std::collections::HashMap::new();
    characteristics.insert("Gender".to_string(), "M".to_string());
    characteristics.insert("Risk_Class".to_string(), "NS".to_string());
    let product_toml = std::fs::read_to_string(
        crate::test_fixtures::products_dir().join("ulsg_reserve_demo.toml"),
    )
    .unwrap();
    let mut config = ProductConfigFile::from_toml(&product_toml).unwrap();
    config.hydrate_with_library(&lib).unwrap();
    let gross = 3_600.0;
    let product = config
        .build_with_registry(
            PolicyInputs {
                issue_age: 45,
                face_amount: 250_000.0,
                target_premium: gross,
                db_option: None,
                premium_mode: None,
                characteristics: characteristics.clone(),
            },
            &registry,
        )
        .unwrap();

    // Statutory (basic) assumptions — the demo statutory bundle.
    use crate::assumption_bundle::{AssumptionBundle, build_mortality_from_bundle};
    let stat_bundle = AssumptionBundle::from_toml(
        &std::fs::read_to_string(
            crate::test_fixtures::assumptions_dir()
                .join("use-cases/ulsg_reserve_demo_statutory_2025Q1.toml"),
        )
        .unwrap(),
    )
    .unwrap();
    let stat_mort = build_mortality_from_bundle(&stat_bundle, &registry, &characteristics).unwrap();
    let stat_rate = stat_bundle.discount.scalar_rate();
    let guar_coi = registry
        .resolve_with_characteristics("coi_ulsg_guar", &characteristics)
        .unwrap();
    let assumptions = FlexibleAssumptions::new(&stat_mort, stat_rate)
        .with_max_months(360)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_discount_rate(stat_rate)
        .with_coi_table(guar_coi);

    let d = |y: i32, m: u32, day: u32| chrono::NaiveDate::from_ymd_opt(y, m, day).unwrap();
    let (mort_2001, dr_2001, has_x_2001) =
        xxx_era_mortality(d(2010, 6, 1), &registry).expect("2001-era view");
    assert!(has_x_2001);
    let (mort_1980, dr_1980, has_x_1980) =
        xxx_era_mortality(d(2000, 6, 1), &registry).expect("1980-era view");
    assert!(!has_x_1980);

    let mut state = PolicyState::from_ul_product(&product, gross);
    state.policy_month = 25; // v = 24
    state.attained_age_months = 45 * 12 + 24;

    let dispatch = |alt: &FlexibleAssumptions| {
        let inputs = DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe: &recipe,
            engine: &FlexibleProductEngine::new(),
            product: &product,
            assumptions: &assumptions,
            alt_min_assumptions: Some(alt),
            prescribed_assumptions: None,
            scenario_registry: None,
            state: &state,
            gross_annual_premium: gross,
            actual_premium_mode: product.premium_mode,
            horizon_months: 360,
            precomputed_solve: None,
            policy_gmp: None,
            face_amount_override: None,
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        };
        compute_reserve_breakdown(&inputs).expect("xxx dispatch")
    };
    let alt_2001 = FlexibleAssumptions::new(&mort_2001, dr_2001)
        .with_max_months(360)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_discount_rate(dr_2001)
        .with_coi_table(guar_coi);
    let alt_1980 = FlexibleAssumptions::new(&mort_1980, dr_1980)
        .with_max_months(360)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_discount_rate(dr_1980)
        .with_coi_table(guar_coi);

    let b_2001 = dispatch(&alt_2001);
    let b_1980 = dispatch(&alt_1980);

    // (a) The gross (300/mo) sits below the later segments' deficiency
    // betas on both eras — the gate fires.
    assert!(
        b_2001.deficiency_addition > 0.0 && b_1980.deficiency_addition > 0.0,
        "XXX gate must fire on both eras: 2001 {} / 1980 {}",
        b_2001.deficiency_addition,
        b_1980.deficiency_addition
    );
    // (c) Per-segment sums tie the addition (both eras).
    for b in [&b_2001, &b_1980] {
        let segs = b.segment_deficiency.as_ref().expect("per-segment audit");
        assert_eq!(segs.len(), 4, "manual [13, 121, 241] = 4 segments");
        let sum: f64 = segs.iter().map(|x| x.pv_shortfall).sum();
        assert!((b.deficiency_addition - sum).abs() < 1e-9);
    }
    // (d) The eras genuinely differ on the same contract.
    assert_ne!(
        b_2001.deficiency_addition.to_bits(),
        b_1980.deficiency_addition.to_bits(),
        "the two eras must produce different additions"
    );

    // (b) X-factor monotonicity — TWO documented facts (T-482 finding,
    // recorded for the DEC-405 sign-off):
    //
    // 1. FULL-HORIZON X: a uniform X < 1 covering every duration must
    //    strictly DECREASE the addition (the Model 830 point — lower
    //    deficiency mortality ⇒ lower deficiency net premiums).
    // 2. PARTIAL vectors INVERT: the demo vector (years 1..14,
    //    reverting to 1.0 after — the ruled tail semantics) yields a
    //    LARGER addition than no X at all, because suppressed early
    //    mortality raises survivorship INTO the uncovered late
    //    segments whose shortfalls dominate the PV. An X vector that
    //    does not cover the deficiency horizon can be
    //    ANTI-conservative-looking yet raise the reserve — the era
    //    bundle's vector length is a real actuarial choice, not a
    //    formality.
    let toml_2001 = std::fs::read_to_string(
        crate::test_fixtures::assumptions_dir().join("use-cases/ulsg_xxx_deficiency_2001cso.toml"),
    )
    .unwrap();
    let start = toml_2001.find("[mortality.x_factor]").unwrap();
    let build_variant = |x_block: &str| {
        let toml = format!("{}{}", &toml_2001[..start], x_block);
        AssumptionBundle::from_toml(&toml).unwrap()
    };
    let no_x_bundle = build_variant("");
    let full_x_block = {
        let rows: Vec<String> = (1..=80).map(|y| format!("[{y}, 0.5]")).collect();
        format!("[mortality.x_factor]\nfactors = [{}]\n\n", rows.join(", "))
    };
    let full_x_bundle = build_variant(&full_x_block);
    let dispatch_bundle = |bundle: &AssumptionBundle| {
        let mort = build_mortality_from_bundle(bundle, &registry, &characteristics).unwrap();
        let alt = FlexibleAssumptions::new(&mort, dr_2001)
            .with_max_months(360)
            .with_projection_basis(crate::ProjectionBasis::Guaranteed)
            .with_discount_rate(dr_2001)
            .with_coi_table(guar_coi);
        dispatch(&alt).deficiency_addition
    };
    let add_no_x = dispatch_bundle(&no_x_bundle);
    let add_full_half_x = dispatch_bundle(&full_x_bundle);
    assert!(
        add_full_half_x < add_no_x,
        "full-horizon X = 0.5 must strictly decrease the addition: {add_full_half_x} vs {add_no_x}"
    );
    // The partial-vector inversion, pinned as a documented fact.
    assert!(
        b_2001.deficiency_addition > add_no_x,
        "the demo's partial X vector is EXPECTED to exceed the no-X addition \
         (survivorship into uncovered segments): with partial X {} vs no X {add_no_x}",
        b_2001.deficiency_addition
    );
}

// ── Phase 8 integration: AG38 recipes from workspace library ──────

/// spec/numerical-hardening follow-up (AG38 §7 DPA removal): the shipped
/// `ag38_section_7_segmented` entry must carry NO offset stack. The
/// engine's CRVM reserve recognizes valuation premiums monthly-due
/// (`commutation::annuity_wl`), so a Deferred Premium Asset — which
/// corrects the annual-premium-at-year-start assumption of annual-mean
/// tabular reserves — double-counts the current year's remaining
/// premiums. Worse, offsets apply AFTER the floor stack, so at every
/// anniversary month (month_in_year = 0) a LevelModal DPA wrote the
/// post-floor NSL down by one full GROSS annual premium, producing
/// negative per-policy statutory liabilities.
#[test]
fn ag38_s7_carries_no_dpa_offset() {
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let entry = lib
        .get("ag38_section_7_segmented")
        .expect("`ag38_section_7_segmented` must exist in the workspace library");
    let recipe = entry.as_recipe();

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_min_mort = flat_mortality(0.008);
    let alt_min_assumptions = FlexibleAssumptions::new(&alt_min_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("AG38_S7_NO_DPA", 35, 100_000.0, 1133.31)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    // policy_month 1 = an anniversary month (month_in_year 0) — the DPA's
    // worst case: the full gross annual premium was deferred.
    let state = PolicyState::from_ul_product(&product, 1133.31);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: Some(&alt_min_assumptions),
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1133.31,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let b =
        compute_reserve_breakdown(&inputs).expect("ag38_section_7_segmented dispatch must succeed");
    println!(
        "AG38 s7 at anniversary: floored={:.2} offset_total={:.2} nsl={:.2}",
        b.floored_reserve, b.offset_total, b.nsl
    );

    assert!(
        !recipe.requires_offsets(),
        "ag38_section_7_segmented must not carry an offset stack"
    );
    assert_eq!(b.offset_total, 0.0, "no offsets may contribute to NSL");
    assert_eq!(
        b.nsl, b.floored_reserve,
        "NSL must equal the floored reserve when no offsets are configured"
    );
    assert!(
        b.nsl >= 0.0,
        "statutory NSL must not go negative: {}",
        b.nsl
    );
}

/// Loads and dispatches `ag38_section_7_segmented` from the workspace
/// library. Verifies the recipe shape (segmentation + selector +
/// unitary floor), the breakdown is internally consistent, and the
/// new audit fields (`segments`, `selector_choice`) populate.
#[test]
fn phase8_workspace_library_ag38_section_7_dispatches() {
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");

    let entry = lib
        .get("ag38_section_7_segmented")
        .expect("Phase 8 requires `ag38_section_7_segmented` in the workspace library");
    let recipe = entry.as_recipe();

    assert!(recipe.requires_at_issue_projection());
    assert!(recipe.requires_segmentation());
    assert_eq!(recipe.requires_alt_min_basis(), Some("alt_min_1980_cso"));
    // No offsets: the AG38 §7 DPA was removed (see ag38_s7_carries_no_dpa_offset).
    assert!(!recipe.requires_offsets());
    assert_matches!(
        recipe.adequacy_ratio,
        crate::reserve_recipe::AdequacyRatioSpec::UnitarySegmentedSelector
    );

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_min_mort = flat_mortality(0.008);
    let alt_min_assumptions = FlexibleAssumptions::new(&alt_min_mort, 0.035).with_max_months(360);

    let product = UniversalLifeProduct::new("PHASE8_AG38_S7", 35, 100_000.0, 1133.31)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1133.31);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: Some(&alt_min_assumptions),
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1133.31,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs)
        .expect("ag38_section_7_segmented dispatch must succeed at issue");

    // Per-segment audit detail populated.
    let segments = breakdown
        .segments
        .as_ref()
        .expect("Segmented recipe must populate breakdown.segments");
    assert!(
        !segments.is_empty(),
        "at least one segment must be derived from the boundary rule"
    );
    // Segment boundaries are 1-indexed and contiguous.
    for s in segments {
        assert!(s.start_policy_month >= 1);
        assert!(s.end_policy_month > s.start_policy_month);
        // At-segment-start reserve is zero by Phase 2's invariant.
        assert_eq!(s.segment_reserve_at_start, 0.0);
    }

    // Selector choice recorded.
    assert!(breakdown.selector_choice.is_some());

    // Internal arithmetic consistent.
    assert!(
        breakdown.invariant_residual() < 1e-9,
        "ReserveBreakdown internal arithmetic drifted: residual = {}",
        breakdown.invariant_residual()
    );

    // Phase 9: at-issue prospective = Alpha + E (positive, not zero).
    assert!(breakdown.prospective_reserve > 0.0);

    // Floor stack ran with Zero + CSV + TabularCost + Unitary —
    // four values captured.
    assert_eq!(breakdown.floor_values.len(), 4);
}

/// xxx-axxx (T-410): loads and dispatches `ag38_section_8d_model_reg`
/// — the §8D shadow-fund construct composed with the Model Reg GMP
/// gate (DEC-402). The fixture is the ULSG lever in miniature:
/// guaranteed COI far below valuation mortality, so the guaranteed
/// track endows on far less than the valuation net premium and the
/// gate FIRES (GMP/12 < Beta) with a strictly positive alt-min
/// addition at a non-issue month. The shape engages the T-320 solve
/// cache and a cache-hit firing is bit-identical to a cold one
/// (REQ-403).
#[test]
fn xxx_axxx_workspace_library_ag38_8d_model_reg_gate_fires() {
    use crate::inner_loop::InnerLoopValuation;
    use crate::valuation_method::ValuationMethodLibrary;
    use actuarial_math::common::rate_table::RateTableBuilder;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let entry = lib
        .get("ag38_section_8d_model_reg")
        .expect("xxx-axxx requires `ag38_section_8d_model_reg` in the workspace library");
    let recipe = entry.as_recipe();

    // Shape: alt-min bound, GMP-cacheable, §8D no-DPA convention.
    assert!(recipe.requires_alpha_beta_solve());
    assert_eq!(recipe.requires_alt_min_basis(), Some("alt_min_1980_cso"));
    assert_eq!(recipe.cacheable_at_issue_solve(), Some("gmp_track"));
    assert!(!recipe.requires_offsets());

    // Guaranteed COI at 0.10 per-$1,000 annual (~1% of the 0.012 flat
    // valuation q) — insurance on the guaranteed track is nearly free,
    // so the GMP mostly funds the endowment accumulation while Beta
    // carries the full valuation mortality cost. That q-vs-COI wedge
    // is the ULSG pricing story in miniature.
    let mort = flat_mortality(0.012);
    let coi = RateTableBuilder::new("XXX_AXXX_CHEAP_GUAR_COI")
        .add_dimension("Issue_Age", 35, 35)
        .add_dimension("Policy_Year", 1, 90)
        .build(vec![0.10; 90])
        .unwrap();
    let assumptions = FlexibleAssumptions::new(&mort, 0.04)
        .with_max_months(360)
        .with_coi_table(&coi);
    // Alt-min at 3%: run to maturity at 121 on a flat table, a higher alt
    // q lowers the alt-min CRVM reserve; the lower rate is what lifts it
    // above the basic one (at 3.5% the addition is zero).
    let alt_mort = flat_mortality(0.018);
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, 0.03)
        .with_max_months(360)
        .with_coi_table(&coi);

    let product = UniversalLifeProduct::new("XXX_AXXX_ULSG_FIXTURE", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let mut state = PolicyState::from_ul_product(&product, 1200.0);
    state.policy_month = 25; // v = 24, the demo valuation month
    state.attained_age_months = 35 * 12 + 24;
    // Well-funded: r = min(1, fund/GMF(24)) = 1 on BOTH bases, so the
    // addition isolates the alt-vs-basic CRVM gap rather than mixing
    // in r-ratio differences (the ULSG demo product does the same —
    // gross ≥ 12×Beta keeps the actual-gross chain non-deficient).
    state.account_value = 5_000.0;

    let mk_inputs = |pre| DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: Some(&alt_assumptions),
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1200.0,
        actual_premium_mode: product.premium_mode,
        horizon_months: 360,
        precomputed_solve: pre,
        policy_gmp: None,
        face_amount_override: None,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&mk_inputs(None))
        .expect("ag38_section_8d_model_reg dispatch must succeed at v = 24");

    // §8D floor stack intact: Zero + CSV + TabularCost +
    // ShadowAccountFunded — four values, shadow floor evaluated.
    assert_eq!(breakdown.floor_values.len(), 4);
    assert!(breakdown.floor_values[3] >= 0.0);

    // Model Reg intermediates emitted: GMP solved, GMF(v) read.
    let gmp_annualized = breakdown
        .guaranteed_maturity_premium_annualized
        .expect("gmp_solve path must emit the annualized GMP");
    assert!(breakdown.guaranteed_maturity_fund.is_some());

    // The gate is OPEN by product design: GMP/12 < Beta (monthly).
    let beta = breakdown.beta.expect("TwoTierAlphaBeta emits beta");
    assert!(
        gmp_annualized / 12.0 < beta,
        "aggressive-guarantee fixture must open the gate: GMP {}/mo ≥ Beta {}/mo",
        gmp_annualized / 12.0,
        beta
    );
    // And it fires with a strictly positive addition (REQ-412 shape).
    assert!(
        breakdown.deficiency_addition > 0.0,
        "open gate with alt-min (q 0.018 @ 3%) above basic (q 0.012 @ 4%) \
         must yield a positive addition at v = 24"
    );
    assert!(
        breakdown.invariant_residual() < 1e-9,
        "ReserveBreakdown internal arithmetic drifted: residual = {}",
        breakdown.invariant_residual()
    );

    // REQ-403: cache-hit ≡ cold firing, bit-for-bit.
    let valuation = InnerLoopValuation {
        basis_name: "stat".to_string(),
        assumptions: FlexibleAssumptions::new(&mort, 0.04)
            .with_max_months(360)
            .with_coi_table(&coi),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe.clone()),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let solve = engine
        .build_at_issue_solve(&product, &valuation, 100.0, 1, product.face_amount, None)
        .expect("GMP-funded recipe must build a cacheable solve");
    assert!(solve.gmp.is_some() && solve.gmf_track.is_some());
    let cached = compute_reserve_breakdown(&mk_inputs(Some(&solve)))
        .expect("cache-hit dispatch must succeed");
    for (label, a, b) in [
        (
            "guaranteed_maturity_fund",
            breakdown.guaranteed_maturity_fund.unwrap(),
            cached.guaranteed_maturity_fund.unwrap(),
        ),
        (
            "adequacy_ratio",
            breakdown.adequacy_ratio,
            cached.adequacy_ratio,
        ),
        ("crvm_reserve", breakdown.crvm_reserve, cached.crvm_reserve),
        (
            "deficiency_addition",
            breakdown.deficiency_addition,
            cached.deficiency_addition,
        ),
        ("nsl", breakdown.nsl, cached.nsl),
    ] {
        assert_eq!(
            a.to_bits(),
            b.to_bits(),
            "cache-hit `{label}` diverged from cold firing: {a} vs {b}"
        );
    }
}

/// xxx-axxx (T-413, REQ-410/411/412): the REAL `ulsg_reserve_demo`
/// product + bundles + rate tables from the workspace data tree.
/// Assumption construction mirrors the ALM wiring in
/// `src/bin/rips-engine/alm_setup.rs` (guaranteed-basis COI attached
/// via `with_coi_table`, credited = bundle discount fallback, aux-COI
/// on the alt-min assumptions). Asserts, at demo month v = 24:
///
/// - `statutory_model_reg` (ag38_section_8d_model_reg): the GMP gate
///   is OPEN (GMP/12 < Beta) with a strictly positive addition, although
///   the policy's gross 4,800/yr sits above Beta.
///
/// Deficiency as a PRODUCT property. (The actual-gross §8D chain it was
/// once contrasted with, `ag38_section_8d_shadow_fund`, was retired
/// 2026-09-29.)
#[test]
fn xxx_axxx_ulsg_reserve_demo_real_data_gate_fires() {
    use crate::assumption_bundle::{AssumptionBundle, build_mortality_from_bundle};
    use crate::product_config::{PolicyInputs, ProductConfigFile};
    use std::collections::HashMap;

    let lib = crate::test_fixtures::method_library();
    let registry = crate::test_fixtures::rate_table_registry();
    let products_dir = crate::test_fixtures::products_dir();
    let assumptions_dir = crate::test_fixtures::assumptions_dir();

    // The golden demo policy: issue-age 45, $250k, M/NS, 4,800/yr.
    let mut characteristics = HashMap::new();
    characteristics.insert("Gender".to_string(), "M".to_string());
    characteristics.insert("Risk_Class".to_string(), "NS".to_string());
    let product_toml =
        std::fs::read_to_string(products_dir.join("ulsg_reserve_demo.toml")).unwrap();
    let mut config = ProductConfigFile::from_toml(&product_toml).expect("product TOML parses");
    config
        .hydrate_with_library(&lib)
        .expect("product's method references resolve against the workspace library");
    let product = config
        .build_with_registry(
            PolicyInputs {
                issue_age: 45,
                face_amount: 250_000.0,
                target_premium: 4_800.0,
                db_option: None,
                premium_mode: None,
                characteristics: characteristics.clone(),
            },
            &registry,
        )
        .expect("product builds with registry (corridor factors attached)");

    // The split COI basis IS the aggressive-guarantee mechanism.
    assert_eq!(
        product.resolved_table("coi", crate::ProjectionBasis::Guaranteed),
        Some("coi_ulsg_guar")
    );
    assert_eq!(
        product.resolved_table("coi", crate::ProjectionBasis::Current),
        Some("coi")
    );
    let guar_coi = registry
        .resolve_with_characteristics("coi_ulsg_guar", &characteristics)
        .expect("guaranteed COI manual resolves for M/NS");

    // Statutory bundle → valuation mortality + discount (alm_setup
    // pattern: credited falls back to the discount rate; guaranteed
    // projection basis; guaranteed COI on the basic assumptions).
    let stat_bundle = AssumptionBundle::from_toml(
        &std::fs::read_to_string(
            assumptions_dir.join("use-cases/ulsg_reserve_demo_statutory_2025Q1.toml"),
        )
        .unwrap(),
    )
    .expect("statutory bundle parses");
    let stat_mort = build_mortality_from_bundle(&stat_bundle, &registry, &characteristics)
        .expect("statutory mortality builds");
    let stat_rate = stat_bundle.discount.scalar_rate();
    let assumptions = FlexibleAssumptions::new(&stat_mort, stat_rate)
        .with_max_months(360)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_discount_rate(stat_rate)
        .with_coi_table(guar_coi);

    // Alt-min bundle, aux-COI attached (deficient-premium golden fix).
    let alt_bundle = AssumptionBundle::from_toml(
        &std::fs::read_to_string(
            assumptions_dir.join("use-cases/ulsg_reserve_demo_altmin_2025Q1.toml"),
        )
        .unwrap(),
    )
    .expect("alt-min bundle parses");
    let alt_mort = build_mortality_from_bundle(&alt_bundle, &registry, &characteristics)
        .expect("alt-min mortality builds");
    let alt_rate = alt_bundle.discount.scalar_rate();
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, alt_rate)
        .with_max_months(360)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_discount_rate(alt_rate)
        .with_coi_table(guar_coi);

    let engine = FlexibleProductEngine::new();
    let mut state = PolicyState::from_ul_product(&product, 4_800.0);
    state.policy_month = 25; // v = 24, the demo valuation month
    state.attained_age_months = 45 * 12 + 24;

    let dispatch = |method: &str| {
        let entry = lib
            .get(method)
            .unwrap_or_else(|| panic!("{method} in library"));
        let recipe = entry.as_recipe();
        let inputs = DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe: &recipe,
            engine: &engine,
            product: &product,
            assumptions: &assumptions,
            alt_min_assumptions: Some(&alt_assumptions),
            prescribed_assumptions: None,
            scenario_registry: None,
            state: &state,
            gross_annual_premium: 4_800.0,
            actual_premium_mode: product.premium_mode,
            horizon_months: 360,
            precomputed_solve: None,
            policy_gmp: None,
            face_amount_override: None,
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        };
        compute_reserve_breakdown(&inputs)
            .unwrap_or_else(|e| panic!("{method} dispatch at v = 24: {e}"))
    };

    // Harness-fidelity pin: this exact construction reproduces the
    // ul-model-reg-gmf golden's GMP on `ul_reserve_demo` bit-for-bit
    // (GOLDEN.md pin) — proving the test wiring (bundle mortality,
    // guaranteed COI attach, corridor factors via build_with_registry,
    // discount fallback) matches the engine's ALM wiring. Without the
    // registry-built corridor factors this diverges wildly at old
    // ages (the corridor caps NAAR on the endowing track).
    {
        let ul_toml = std::fs::read_to_string(products_dir.join("ul_standard.toml")).unwrap();
        let mut ul_cfg = ProductConfigFile::from_toml(&ul_toml).unwrap();
        ul_cfg.hydrate_with_library(&lib).unwrap();
        let ul_product = ul_cfg
            .build_with_registry(
                PolicyInputs {
                    issue_age: 45,
                    face_amount: 250_000.0,
                    target_premium: 3_600.0,
                    db_option: None,
                    premium_mode: None,
                    characteristics: characteristics.clone(),
                },
                &registry,
            )
            .unwrap();
        let ul_bundle = AssumptionBundle::from_toml(
            &std::fs::read_to_string(
                assumptions_dir.join("use-cases/ul_standard_statutory_2025Q1.toml"),
            )
            .unwrap(),
        )
        .unwrap();
        let ul_mort = build_mortality_from_bundle(&ul_bundle, &registry, &characteristics).unwrap();
        let ul_coi = registry
            .resolve_with_characteristics("coi", &characteristics)
            .unwrap();
        let ul_rate = ul_bundle.discount.scalar_rate();
        let ul_assumptions = FlexibleAssumptions::new(&ul_mort, ul_rate)
            .with_max_months(360)
            .with_projection_basis(crate::ProjectionBasis::Guaranteed)
            .with_discount_rate(ul_rate)
            .with_coi_table(ul_coi);
        let ul_solve = crate::solve_to_maturity::solve_guaranteed_maturity_premium(
            &engine,
            &ul_product,
            &ul_assumptions,
            None,
            ul_product.premium_mode,
        )
        .expect("ul_reserve_demo GMP solve");
        // Re-pinned to clean-room synthetic Makeham fixtures (see training-data/decisions/plan1-flexible-engine-synthetic-pins.json).
        assert_eq!(
            ul_solve.gmp_modal.to_bits(),
            4328.043993373285_f64.to_bits(),
            "harness must reproduce the synthetic ul_standard GMP pin \
             bit-for-bit; got {}",
            ul_solve.gmp_modal
        );
    }

    // REQ-411/412: the Model Reg gate FIRES with a positive addition.
    let model_reg = dispatch("ag38_section_8d_model_reg");
    let gmp_annualized = model_reg
        .guaranteed_maturity_premium_annualized
        .expect("gmp_solve path emits the annualized GMP");
    let beta = model_reg.beta.expect("TwoTierAlphaBeta emits beta");
    assert!(
        gmp_annualized / 12.0 < beta,
        "REQ-411: the ULSG guarantees must open the gate — GMP {:.4}/mo ≥ Beta {:.4}/mo \
         (retune the coi_ulsg_guar factor or the guaranteed rate)",
        gmp_annualized / 12.0,
        beta
    );
    assert!(
        model_reg.deficiency_addition > 0.0,
        "REQ-412: a fired gate with a zero addition is a failed tuning \
         (alt_min_crvm {} ≤ basic crvm {})",
        model_reg.alt_min_crvm_reserve.unwrap_or(f64::NAN),
        model_reg.crvm_reserve
    );
    // REQ-420: the alt-min chain travels on the fired breakdown.
    assert!(model_reg.alt_min_gmp_modal.is_some());
    assert!(model_reg.alt_min_guaranteed_maturity_fund.is_some());
    assert!(model_reg.invariant_residual() < 1e-9);

    // REQ-411: the gate fires on the product's guarantees, not on what
    // the policyholder pays — the demo gross sits above Beta.
    assert!(
        4_800.0 / 12.0 >= beta,
        "demo gross must sit above Beta ({beta}/mo)"
    );
}

// ── Phase 13: Stochastic Exclusion Test (SET) workspace integration ─

/// Helper: build a 16-scenario AIRG-style registry whose first-month
/// risk-free rates span 2.7%–5.7%. The deterministic scenario
/// (`airg_2017_baseline_001`) sits at the low end (2.7%), which
/// inflates the deterministic NSL relative to the higher-rate
/// scenarios — useful for shaping a Pass-by-construction test.
fn build_phase13_airg_registry() -> crate::scenario_registry::ScenarioRegistry {
    use crate::scenario_registry::ScenarioRegistry;
    use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};

    let mut registry = ScenarioRegistry::new();
    let scenarios: Vec<GeneratedScenario> = (1..=16)
        .map(|i| GeneratedScenario {
            scenario_index: i - 1,
            months: vec![GeneratedMonth {
                month: 0,
                risk_free_rate: 0.025 + 0.002 * (i as f64),
                credit_spread: 0.01,
                yield_curve: vec![(12, 0.04)],
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.0; 3],
                derived: Vec::new(),
            }],
        })
        .collect();
    registry
        .register_generated_set("airg_2017_baseline", scenarios)
        .unwrap();
    registry
}

/// Phase 13 — `vm20_sr_pbr_unconditional` recipe must compute SR
/// (no SET short-circuit) and stamp `sr_status = Computed`. Identical
/// shape to the Phase 12 recipe except the recipe makes the
/// `Never` choice explicit.
#[test]
fn phase13_pbr_unconditional_computes_sr_and_marks_status_computed() {
    use crate::breakdown::SrStatus;
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let entry = lib
        .get("vm20_sr_pbr_unconditional")
        .expect("Phase 13 requires `vm20_sr_pbr_unconditional` in the workspace library");
    let recipe = entry.as_recipe();

    // SET shape: Never (explicit), aggregation: CTE.
    use crate::reserve_recipe::StochasticExclusionSpec;
    assert_matches!(recipe.stochastic_exclusion, StochasticExclusionSpec::Never);
    assert!(recipe.requires_scenario_aggregation());

    let registry = build_phase13_airg_registry();
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let prescribed_mort = flat_mortality(0.007);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("PHASE13_UNCOND", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: Some(&prescribed_assumptions),
        scenario_registry: Some(&registry),
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs)
        .expect("vm20_sr_pbr_unconditional dispatch must succeed");

    // SR ran end-to-end.
    assert_eq!(breakdown.sr_status, Some(SrStatus::Computed));
    let scenarios = breakdown
        .scenario_breakdowns
        .as_ref()
        .expect("scenario_breakdowns set on Computed path");
    assert_eq!(scenarios.len(), 16);
    // All inner per-scenario breakdowns have sr_status = None
    // (only the outer aggregated breakdown carries SR status).
    assert!(scenarios.iter().all(|b| b.sr_status.is_none()));
}

/// Phase 13 — `vm20_sr_excluded_by_demonstration` recipe must skip
/// SR entirely, evaluate only the deterministic scenario, and stamp
/// `sr_status = SkippedAlways` with the recipe's attestation reference.
#[test]
fn phase13_excluded_by_demonstration_skips_sr_and_records_attestation() {
    use crate::breakdown::SrStatus;
    use crate::reserve_recipe::{ExclusionMethod, StochasticExclusionSpec};
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let entry = lib
        .get("vm20_sr_excluded_by_demonstration")
        .expect("Phase 13 requires `vm20_sr_excluded_by_demonstration` in the workspace library");
    let recipe = entry.as_recipe();

    // Recipe declares Always { method = Demonstration, ... }.
    match &recipe.stochastic_exclusion {
        StochasticExclusionSpec::Always {
            method,
            attestation_ref,
        } => {
            assert_eq!(*method, ExclusionMethod::Demonstration);
            assert_eq!(attestation_ref, "actuarial_memo_2026q1_demo.pdf");
        }
        other => panic!(
            "vm20_sr_excluded_by_demonstration must use Always; got {:?}",
            other
        ),
    }

    let registry = build_phase13_airg_registry();
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let prescribed_mort = flat_mortality(0.007);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("PHASE13_EXCL", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: Some(&prescribed_assumptions),
        scenario_registry: Some(&registry),
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs)
        .expect("vm20_sr_excluded_by_demonstration dispatch must succeed");

    // SR fan-out did NOT run: scenario_breakdowns is empty / aggregation_metadata is absent.
    assert!(
        breakdown.scenario_breakdowns.is_none(),
        "Always-skip must not produce per-scenario breakdowns; got {:?}",
        breakdown.scenario_breakdowns.as_ref().map(|v| v.len())
    );
    assert!(breakdown.aggregation_metadata.is_none());

    // Status stamps the carrier's attestation reference.
    match breakdown.sr_status.as_ref().expect("sr_status must be set") {
        SrStatus::SkippedAlways {
            method,
            attestation_ref,
        } => {
            assert_eq!(*method, ExclusionMethod::Demonstration);
            assert_eq!(attestation_ref, "actuarial_memo_2026q1_demo.pdf");
        }
        other => panic!("expected SkippedAlways; got {:?}", other),
    }
    assert!(breakdown.invariant_residual() < 1e-9);
}

/// Phase 13 — `vm20_sr_with_ratio_test` against a baseline set whose
/// NSLs are tightly clustered (and Pass the 4.5% threshold) must
/// short-circuit SR with `sr_status = SkippedTestPassed`.
///
/// Note: with synthetic flat-mortality + zero floor + zero CSV the
/// per-scenario NSLs collapse to 0 and the primitive's `dr == 0 &&
/// worst == 0` branch yields ratio = 0 (which is `< 0.045` → Pass).
/// That's still a valid integration check — it confirms the gate
/// wiring routes a Pass outcome to `SkippedTestPassed`. The Ratio
/// primitive's full Pass/Fail decision is exhaustively unit-tested
/// in `exclusion.rs`.
#[test]
fn phase13_ratio_test_passes_and_skips_sr() {
    use crate::breakdown::SrStatus;
    use crate::reserve_recipe::{ExclusionTest, StochasticExclusionSpec};
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let entry = lib
        .get("vm20_sr_with_ratio_test")
        .expect("Phase 13 requires `vm20_sr_with_ratio_test` in the workspace library");
    let recipe = entry.as_recipe();

    // Recipe declares Test(Ratio { threshold = 0.06, baseline_scenario = ..._009, deterministic_scenario = ..._012 }).
    match &recipe.stochastic_exclusion {
        StochasticExclusionSpec::Test {
            test:
                ExclusionTest::Ratio {
                    threshold,
                    baseline_set,
                    deterministic_scenario,
                    baseline_scenario,
                    on_missing_published_set,
                    ..
                },
        } => {
            assert!((threshold - 0.06).abs() < 1e-12);
            assert_eq!(baseline_set, "airg_2017_baseline");
            assert_eq!(deterministic_scenario, "airg_2017_baseline_012");
            assert_eq!(baseline_scenario.as_deref(), Some("airg_2017_baseline_009"));
            assert_eq!(
                *on_missing_published_set,
                crate::reserve_recipe::MissingSertPolicy::Generate
            );
        }
        other => panic!("expected Test(Ratio); got {:?}", other),
    }

    let registry = build_phase13_airg_registry();
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let prescribed_mort = flat_mortality(0.007);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("PHASE13_RATIO_PASS", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: Some(&prescribed_assumptions),
        scenario_registry: Some(&registry),
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown =
        compute_reserve_breakdown(&inputs).expect("vm20_sr_with_ratio_test dispatch must succeed");

    // Test passed → SR skipped, status carries ratio audit metadata.
    match breakdown.sr_status.as_ref().expect("sr_status must be set") {
        SrStatus::SkippedTestPassed {
            threshold,
            ratio,
            worst_scenario_reserve,
            dr,
        } => {
            assert!((*threshold - 0.06).abs() < 1e-12);
            assert!(
                *ratio < *threshold,
                "Pass requires ratio ({}) < threshold ({})",
                ratio,
                threshold
            );
            // worst_scenario_reserve and dr are real numbers.
            assert!(worst_scenario_reserve.is_finite());
            assert!(dr.is_finite());
        }
        other => panic!("expected SkippedTestPassed; got {:?}", other),
    }

    // SR fan-out did NOT run.
    assert!(breakdown.scenario_breakdowns.is_none());
    assert!(breakdown.aggregation_metadata.is_none());
    assert!(breakdown.invariant_residual() < 1e-9);
}

/// Phase 13 — When the Ratio Test fails, the gate falls through and
/// the full SR fan-out runs; `sr_status = Computed`.
///
/// The synthetic flat-mortality + zero-floor recipe shape produces
/// all-zero NSLs across the 16 scenarios — the Ratio primitive's
/// `dr == 0 && worst == 0` branch yields ratio = 0, which would
/// trivially satisfy any positive threshold. To exercise the Fail
/// branch deterministically, override the recipe's threshold to a
/// *negative* value (no finite ratio is `< -ε` → always Fail). The
/// primitive's own pass/fail decision logic on positive thresholds
/// is exhaustively unit-tested in `exclusion.rs`; here we verify the
/// dispatcher's wiring of the Fail outcome to full SR fan-out.
#[test]
fn phase13_ratio_test_fails_and_falls_through_to_full_sr() {
    use crate::breakdown::SrStatus;
    use crate::reserve_recipe::{ExclusionTest, StochasticExclusionSpec};
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let entry = lib.get("vm20_sr_with_ratio_test").unwrap();
    let mut recipe = entry.as_recipe().clone();
    // Force Fail outcome: -1.0 threshold means ratio < threshold is
    // false for every finite ratio → the gate must fall through.
    recipe.stochastic_exclusion = StochasticExclusionSpec::Test {
        test: ExclusionTest::Ratio {
            threshold: -1.0,
            baseline_set: "airg_2017_baseline".into(),
            deterministic_scenario: "airg_2017_baseline_001".into(),
            baseline_scenario: None,
            sert_assumption_set: None,
            on_missing_published_set: Default::default(),
        },
    };

    let registry = build_phase13_airg_registry();

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let prescribed_mort = flat_mortality(0.007);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("PHASE13_RATIO_FAIL", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: Some(&prescribed_assumptions),
        scenario_registry: Some(&registry),
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs).expect("dispatch must succeed on Fail path");

    // Test failed → fell through to full SR. sr_status = Computed,
    // scenario_breakdowns populated, aggregation_metadata populated.
    assert_eq!(breakdown.sr_status, Some(SrStatus::Computed));
    assert_eq!(
        breakdown
            .scenario_breakdowns
            .as_ref()
            .map(|v| v.len())
            .unwrap_or(0),
        16
    );
    assert!(breakdown.aggregation_metadata.is_some());
}

// ── Phase 14: reported_reserve_rule MaxOf workspace integration ─────

/// Phase 14 — `vm20_reported_max_npr_dr_sr` recipe must compose
/// per-component reserves (NPR, DR, SR) and report the max in
/// `breakdown.reported_reserve`. The primary breakdown's `nsl` is
/// SR (since `stochastic_exclusion = Never` and `aggregation = Cte`);
/// NPR comes from the floor stack; DR is computed via the internal
/// re-dispatch with SET=Always.
/// The face override reaches every VM-20 nested evaluation: the SR
/// scenario fan-out, the reported-max rule's DR leg, and the Stochastic
/// Exclusion Test's scenario-bound evaluations. A policy valued inside a
/// group whose product carries another member's face must reserve
/// exactly as the same policy valued alone.
#[test]
fn face_override_reaches_vm20_fan_out_dr_and_exclusion_test() {
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let registry = build_phase13_airg_registry();
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let prescribed_mort = flat_mortality(0.007);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(360);
    let engine = FlexibleProductEngine::new();
    let face = 400_000.0;
    let product_at = |f: f64| {
        UniversalLifeProduct::new("FACE_VM20", 35, f, 1200.0)
            .with_db_option(DeathBenefitOption::LevelA)
    };
    let own_product = product_at(face);
    let group_product = product_at(100_000.0);
    let state = PolicyState::from_ul_product(&own_product, 1200.0);

    for method in ["vm20_reported_max_npr_dr_sr", "vm20_sr_with_ratio_test"] {
        let recipe = lib.get(method).expect("library method").as_recipe();
        let dispatch = |product: &UniversalLifeProduct| {
            compute_reserve_breakdown(&DispatcherInputs {
                emit_carry_path: false,
                carry_fund: None,
                recipe: &recipe,
                engine: &engine,
                product,
                assumptions: &assumptions,
                alt_min_assumptions: None,
                prescribed_assumptions: Some(&prescribed_assumptions),
                scenario_registry: Some(&registry),
                state: &state,
                gross_annual_premium: 1200.0,
                horizon_months: 360,
                precomputed_solve: None,
                policy_gmp: None,
                face_amount_override: Some(face),
                actual_premium_mode: own_product.premium_mode,
                named_assumptions: None,
                bound_scenario: None,
                group_exclusion: None,
                valuation_date: None,
            })
            .unwrap_or_else(|e| panic!("{method}: {e}"))
        };
        assert_eq!(dispatch(&group_product), dispatch(&own_product), "{method}");
    }
}

#[test]
fn phase14_reported_max_npr_dr_sr_composes_three_components() {
    use crate::reserve_recipe::ReserveComponent;
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    let entry = lib
        .get("vm20_reported_max_npr_dr_sr")
        .expect("Phase 14 requires `vm20_reported_max_npr_dr_sr` in the library");
    let recipe = entry.as_recipe();

    // Recipe shape sanity: rule references three components.
    let comps = recipe
        .requires_component_max()
        .expect("recipe must declare MaxOf");
    assert_eq!(comps.len(), 3);
    assert!(comps.contains(&ReserveComponent::Npr));
    assert!(comps.contains(&ReserveComponent::Dr));
    assert!(comps.contains(&ReserveComponent::Sr));

    let registry = build_phase13_airg_registry();
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let prescribed_mort = flat_mortality(0.007);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("PHASE14_MAX", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: Some(&prescribed_assumptions),
        scenario_registry: Some(&registry),
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs)
        .expect("vm20_reported_max_npr_dr_sr dispatch must succeed");

    // Phase 14 fields populated.
    let comps_map = breakdown
        .reported_reserve_components
        .as_ref()
        .expect("reported_reserve_components must be populated");
    assert_eq!(comps_map.len(), 3);
    assert!(comps_map.contains_key(&ReserveComponent::Npr));
    assert!(comps_map.contains_key(&ReserveComponent::Dr));
    assert!(comps_map.contains_key(&ReserveComponent::Sr));

    let reported = breakdown
        .reported_reserve
        .expect("reported_reserve must be populated");
    let max_of_components = comps_map
        .values()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(
        (reported - max_of_components).abs() < 1e-9,
        "reported_reserve = {} should equal max of components = {}",
        reported,
        max_of_components
    );

    // Invariant residual (which now also checks Phase 14's max identity).
    assert!(
        breakdown.invariant_residual() < 1e-9,
        "ReserveBreakdown drift: residual = {}",
        breakdown.invariant_residual()
    );

    // Primary SR computation still ran end-to-end.
    assert_eq!(
        breakdown.sr_status,
        Some(crate::breakdown::SrStatus::Computed)
    );
    assert!(breakdown.scenario_breakdowns.is_some());
}

/// esg-vm20-prescribed S3 (REQ-021): `evaluate_dr_component` binds the SET's
/// named deterministic scenario (e.g. the prescribed Scenario 12) so the DR
/// reflects that scenario — and is a strict no-op (DR ignores the registry)
/// when the SET names none (SET = Never), preserving the prior assumption-
/// only DR (NFR-001). Uses a reprojected current-basis recipe (no scenario_set
/// fan-out to overwrite the binding; the proxied discount rate moves the PV).
#[test]
fn phase14_dr_component_binds_named_deterministic_scenario() {
    use crate::reserve_recipe::{ExclusionTest, ReserveRecipe, StochasticExclusionSpec};
    use crate::scenario_registry::ScenarioRegistry;
    use crate::valuation_method::ValuationMethodLibrary;
    use actuarial_math::scenario::{PrescribedVm20Config, PrescribedVm20Generator, UltimateCurve};

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib = ValuationMethodLibrary::from_directory(lib_path).unwrap();
    let base = lib
        .get("best_estimate_pv_continue_current")
        .expect("library must provide best_estimate_pv_continue_current")
        .as_recipe()
        .clone();

    // A flat prescribed Scenario 12 whose month-0 short rate = `short`.
    let scenario_12_at = |short: f64| {
        let nodes = vec![(12, short), (120, short), (360, short)];
        PrescribedVm20Generator::scenario_12(&PrescribedVm20Config {
            observable_curve: nodes.clone(),
            ultimate: UltimateCurve::Explicit(nodes),
            transition_months: 120,
            equity_return_annual: 0.04,
            credit_spread: 0.0,
            tenors: vec![12, 120, 360],
            projection_months: 360,
        })
        .unwrap()
    };
    let mut reg_low = ScenarioRegistry::new();
    reg_low
        .register("scenario_12", scenario_12_at(0.01))
        .unwrap();
    let mut reg_high = ScenarioRegistry::new();
    reg_high
        .register("scenario_12", scenario_12_at(0.08))
        .unwrap();

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("DR_BIND", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let run_dr = |recipe: &ReserveRecipe, reg: &ScenarioRegistry| -> f64 {
        let inputs = DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe,
            engine: &engine,
            product: &product,
            assumptions: &assumptions,
            alt_min_assumptions: None,
            prescribed_assumptions: None,
            scenario_registry: Some(reg),
            state: &state,
            gross_annual_premium: 1200.0,
            horizon_months: 360,
            precomputed_solve: None,
            policy_gmp: None,
            face_amount_override: None,
            actual_premium_mode: product.premium_mode,
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        };
        evaluate_dr_component(&inputs).unwrap()
    };

    // SET names scenario_12 → the DR is bound to it, so a low vs high bound
    // short rate yields different DRs.
    let mut ratio = base.clone();
    ratio.stochastic_exclusion = StochasticExclusionSpec::Test {
        test: ExclusionTest::Ratio {
            threshold: 0.045,
            baseline_set: "scenario_12".into(),
            deterministic_scenario: "scenario_12".into(),
            baseline_scenario: None,
            sert_assumption_set: None,
            on_missing_published_set: Default::default(),
        },
    };
    let dr_low = run_dr(&ratio, &reg_low);
    let dr_high = run_dr(&ratio, &reg_high);
    assert!(
        (dr_low - dr_high).abs() > 1e-6,
        "bound DR should reflect the scenario: low={dr_low}, high={dr_high}"
    );

    // SET = Never (no named scenario) → binding is skipped; the DR ignores
    // the registry entirely (NFR-001 no-op).
    let mut never = base.clone();
    never.stochastic_exclusion = StochasticExclusionSpec::Never;
    assert!(
        (run_dr(&never, &reg_low) - run_dr(&never, &reg_high)).abs() < 1e-12,
        "SET=Never DR must be independent of the registry"
    );
}

/// esg-vm20-prescribed S3 / #300 WS-7: the prescribed VM-20 method
/// (`vm20_prescribed_scenario12_set16`) runs end-to-end against Scenario 12
/// and the 16-scenario GOES SERT set (`vm20_set_16_001..016`), verifying:
/// 1. Non-zero singleton & multi-policy group SERT ratio `(b - a) / c` against
///    Scenario 9 (`vm20_set_16_009`) with benefits-only denominator `c` (`pv_benefits > 0`)
///    and statutory `threshold == 0.06`;
/// 2. Distinct DR under graded `Scenario 12` vs. flat month-0 rates;
/// 3. Unfloored negative NAER compounding (`D[t+1] > D[t]`) and `MultiTenorRollover`
///    sensitivity to 7Y (`84m`) / 20Y (`240m`) curve shifts;
/// 4. Anchored `{set}_` matching (`cir_100` vs `cir_1000` + exact `"scenario_12"`).
#[test]
fn vm20_prescribed_method_runs_end_to_end() {
    use crate::breakdown::SrStatus;
    use crate::prescribed_vm20_registry::register_prescribed_vm20_sets;
    use crate::scenario_registry::ScenarioRegistry;
    use crate::valuation_method::ValuationMethodLibrary;
    use actuarial_math::scenario::prescribed_vm20::SertSetSource;
    use actuarial_math::scenario::{PrescribedVm20Config, PrescribedVm20Generator, UltimateCurve};

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib = ValuationMethodLibrary::from_directory(lib_path).unwrap();
    let recipe = lib
        .get("vm20_prescribed_scenario12_set16")
        .expect("library must provide vm20_prescribed_scenario12_set16")
        .as_recipe()
        .clone();
    let dr_recipe = lib
        .get("vm20_deterministic_reserve")
        .expect("library must provide vm20_deterministic_reserve")
        .as_recipe()
        .clone();

    let cfg = actuarial_math::scenario::prescribed_vm20::load_config(
        &crate::test_fixtures::prescribed_vm20_path(),
    )
    .expect("prescribed_vm20.toml must parse");
    assert!(cfg.tenors.contains(&12));
    assert!(cfg.tenors.contains(&84));
    assert!(cfg.tenors.contains(&240));

    let mut registry = ScenarioRegistry::new();
    assert!(register_prescribed_vm20_sets(&mut registry, &recipe, &cfg).unwrap());
    assert_eq!(
        registry.sert_source("vm20_set_16"),
        Some(&SertSetSource::Generated)
    );

    // 4. Anchored `{set}_` matching: `cir_100` never matches `cir_1000`, and
    //    exact `"scenario_12"` resolves cleanly.
    let stub = ws7_make_curve_scenario(0, 12, |_| {
        (0.03, vec![(12, 0.03), (84, 0.035), (240, 0.04)])
    });
    registry
        .register_generated_set("cir_100", vec![stub.clone(), stub.clone()])
        .unwrap();
    registry
        .register_generated_set("cir_1000", vec![stub.clone(), stub])
        .unwrap();
    assert_eq!(
        registry.matching_set_names("cir_100"),
        vec!["cir_100_001", "cir_100_002"]
    );
    assert_eq!(
        registry.matching_set_names("cir_1000"),
        vec!["cir_1000_001", "cir_1000_002"]
    );
    assert_eq!(
        registry.matching_set_names("scenario_12"),
        vec!["scenario_12"]
    );

    let mort = flat_mortality(0.008);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let prescribed_mort = flat_mortality(0.010);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("VM20_PRESCRIBED", 45, 250_000.0, 2_400.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 25_000.0);

    // 1. Non-zero singleton + group SERT ratio `(b - a) / c` against Scenario 9
    //    (`vm20_set_16_009`) with benefits-only denominator `c > 0` and `threshold == 0.06`.
    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: Some(&prescribed_assumptions),
        scenario_registry: Some(&registry),
        state: &state,
        gross_annual_premium: 2_400.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: Some("2026-03-31"),
    };
    let breakdown = compute_reserve_breakdown(&inputs)
        .expect("prescribed VM-20 method must dispatch end-to-end");
    assert_matches!(
        breakdown.sr_status,
        Some(SrStatus::Computed) | Some(SrStatus::SkippedTestPassed { .. })
    );
    assert!(breakdown.nsl.is_finite() && breakdown.nsl >= 0.0);
    assert!(breakdown.invariant_residual() < 1e-9);

    let meta = breakdown
        .sert_metadata
        .as_ref()
        .expect("statutory SERT audit metadata must be populated");
    assert!((meta.threshold - 0.06).abs() < 1e-12);
    assert!(
        meta.pv_benefits_denom > 0.0,
        "benefits-only denominator c must be positive, got {}",
        meta.pv_benefits_denom
    );
    assert!(
        meta.ratio.abs() > 1e-6,
        "SERT ratio (b - a) / c over 16 GOES SERT scenarios must be non-zero, got {}",
        meta.ratio
    );
    assert!(
        (meta.ratio - (meta.worst_other_adr - meta.baseline_adr) / meta.pv_benefits_denom).abs()
            < 1e-12
    );
    assert_eq!(meta.test_valuation_date.as_deref(), Some("2026-03-31"));
    assert_eq!(meta.sert_source, Some(SertSetSource::Generated));

    // Verify Scenario 9 denominator `c` is strictly PV(benefits_9) (excluding net premiums).
    let scen9 = registry.get("vm20_set_16_009").unwrap();
    let scen9_bd =
        with_scenario_bound_inputs(&inputs, scen9, compute_single_scenario_breakdown).unwrap();
    assert!((meta.baseline_adr - scen9_bd.prospective_reserve).abs() < 1e-9);
    assert!((meta.pv_benefits_denom - scen9_bd.pv_benefits.unwrap()).abs() < 1e-9);
    assert!(
        meta.pv_benefits_denom > meta.baseline_adr + 100.0,
        "benefits-only c ({}) must exceed net ADR a ({}) when premiums > 0",
        meta.pv_benefits_denom,
        meta.baseline_adr
    );

    let state_2 = PolicyState::from_ul_product(&product, 40_000.0);
    let group_decision = evaluate_group_sert(
        &recipe,
        &engine,
        &registry,
        &[
            GroupSertPolicy {
                product: &product,
                face_amount_override: None,
                assumptions: &assumptions,
                alt_min_assumptions: None,
                prescribed_assumptions: Some(&prescribed_assumptions),
                named_assumptions: None,
                state: &state,
                gross_annual_premium: 2_400.0,
                actual_premium_mode: product.premium_mode,
                horizon_months: 360,
                policy_gmp: None,
            },
            GroupSertPolicy {
                product: &product,
                face_amount_override: Some(300_000.0),
                assumptions: &assumptions,
                alt_min_assumptions: None,
                prescribed_assumptions: Some(&prescribed_assumptions),
                named_assumptions: None,
                state: &state_2,
                gross_annual_premium: 3_000.0,
                actual_premium_mode: product.premium_mode,
                horizon_months: 360,
                policy_gmp: None,
            },
        ],
        Some("2026-03-31"),
    )
    .unwrap();
    assert!((group_decision.metadata().threshold - 0.06).abs() < 1e-12);
    assert!(group_decision.metadata().pv_benefits_denom > meta.pv_benefits_denom);
    assert!(group_decision.metadata().ratio.abs() > 1e-6);

    // 2. Distinct DR under graded Scenario 12 vs. flat month-0 rates.
    let scen12_graded = registry.get("scenario_12").unwrap();
    let flat_cfg = PrescribedVm20Config {
        ultimate: UltimateCurve::Explicit(cfg.observable_curve.clone()),
        ..cfg.clone()
    };
    let scen12_flat_m0 = PrescribedVm20Generator::scenario_12(&flat_cfg).unwrap();
    let dr_inputs_base = DispatcherInputs {
        recipe: &dr_recipe,
        ..inputs
    };
    let dr_graded =
        with_scenario_bound_inputs(&dr_inputs_base, scen12_graded, compute_reserve_breakdown)
            .unwrap();
    let dr_flat_m0 =
        with_scenario_bound_inputs(&dr_inputs_base, &scen12_flat_m0, compute_reserve_breakdown)
            .unwrap();
    assert!(
        (dr_graded.prospective_reserve - dr_flat_m0.prospective_reserve).abs() > 10.0,
        "graded Scenario 12 DR prospective ({}) must differ from flat month-0 DR ({})",
        dr_graded.prospective_reserve,
        dr_flat_m0.prospective_reserve
    );

    // 3. MultiTenorRollover sensitivity to 7Y/20Y curve shifts + unfloored negative NAER.
    let dr_paid_up_base = DispatcherInputs {
        gross_annual_premium: 0.0,
        ..dr_inputs_base
    };
    let curve_base = ws7_make_curve_scenario(0, 360, |_| {
        (0.03, vec![(12, 0.03), (84, 0.034), (240, 0.038)])
    });
    let curve_belly_long_up = ws7_make_curve_scenario(0, 360, |_| {
        (0.03, vec![(12, 0.03), (84, 0.054), (240, 0.058)])
    });
    let dr_curve_base =
        with_scenario_bound_inputs(&dr_paid_up_base, &curve_base, compute_reserve_breakdown)
            .unwrap();
    let dr_curve_up = with_scenario_bound_inputs(
        &dr_paid_up_base,
        &curve_belly_long_up,
        compute_reserve_breakdown,
    )
    .unwrap();
    assert!(
        dr_curve_up.prospective_reserve < dr_curve_base.prospective_reserve - 50.0,
        "7Y/20Y +200 bps shift must raise MultiTenorRollover NAER and lower DR PV: base={}, up={}",
        dr_curve_base.prospective_reserve,
        dr_curve_up.prospective_reserve
    );

    let mut neg_dr_recipe = dr_recipe.clone();
    if let ValuationPremiumSpec::CashFlowMethod {
        naer_config: Some(ref mut nc),
        ..
    } = neg_dr_recipe.valuation_premium
    {
        nc.gross_yield = -0.005;
    }
    let deep_neg_curve = ws7_make_curve_scenario(0, 120, |_| {
        (-0.025, vec![(12, -0.025), (84, -0.025), (240, -0.025)])
    });
    // At -2.5% + 150 bps = -1.0% new money blended with -0.5% gross - 25 bps charges < 0,
    // NAER < 0 in every month; compare against a scenario yielding 0.0% NAER.
    let zero_naer_curve = ws7_make_curve_scenario(0, 120, |m| {
        // Choose curve rate so blended NAER == 0.0 across all months when gross_yield = 0.0025.
        let _ = m;
        (-0.0125, vec![(12, -0.0125), (84, -0.0125), (240, -0.0125)])
    });
    let mut zero_dr_recipe = dr_recipe;
    if let ValuationPremiumSpec::CashFlowMethod {
        naer_config: Some(ref mut nc),
        ..
    } = zero_dr_recipe.valuation_premium
    {
        nc.gross_yield = 0.0025;
    }
    let paid_up_inputs = DispatcherInputs {
        recipe: &neg_dr_recipe,
        gross_annual_premium: 0.0,
        horizon_months: 120,
        ..inputs
    };
    let neg_naer_bd =
        with_scenario_bound_inputs(&paid_up_inputs, &deep_neg_curve, compute_reserve_breakdown)
            .unwrap();
    let zero_naer_bd = with_scenario_bound_inputs(
        &DispatcherInputs {
            recipe: &zero_dr_recipe,
            ..paid_up_inputs
        },
        &zero_naer_curve,
        compute_reserve_breakdown,
    )
    .unwrap();
    assert!(
        neg_naer_bd.prospective_reserve > zero_naer_bd.prospective_reserve + 100.0,
        "unfloored negative NAER ({}) must exceed 0%-NAER undiscounted PV ({})",
        neg_naer_bd.prospective_reserve,
        zero_naer_bd.prospective_reserve
    );
}

/// Phase 14 — MaxOf with no NPR floor in the recipe must error
/// when Npr is in the components list.
#[test]
fn phase14_max_of_npr_without_npr_floor_errors() {
    use crate::reserve_recipe::{ReportedReserveRule, ReserveComponent, ReserveRecipe};

    // Default recipe (Phase 0 identity) has no NPR floor.
    let recipe = ReserveRecipe {
        reported_reserve_rule: ReportedReserveRule::MaxOf {
            components: vec![ReserveComponent::Npr],
        },
        ..Default::default()
    };

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(120);
    let product = UniversalLifeProduct::new("PHASE14_NO_NPR", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 120,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let err = compute_reserve_breakdown(&inputs).unwrap_err();
    assert!(
        err.to_string().contains("NetPremiumReserve floor"),
        "expected NPR-floor error; got: {}",
        err
    );
}

/// Phase 14 — MaxOf with empty components list errors clearly.
#[test]
fn phase14_max_of_empty_components_errors() {
    use crate::reserve_recipe::{ReportedReserveRule, ReserveRecipe};

    let recipe = ReserveRecipe {
        reported_reserve_rule: ReportedReserveRule::MaxOf { components: vec![] },
        ..Default::default()
    };

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(60);
    let product = UniversalLifeProduct::new("PHASE14_EMPTY", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 60,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let err = compute_reserve_breakdown(&inputs).unwrap_err();
    assert!(
        err.to_string().contains("components list is empty"),
        "expected empty-components error; got: {}",
        err
    );
}

/// Phase 14 — SingleComputed (default) preserves Phase 0–13 behavior:
/// no Phase 14 fields populated on the resulting breakdown.
#[test]
fn phase14_single_computed_preserves_phase13_shape() {
    use crate::valuation_method::ValuationMethodLibrary;

    let lib_path = std::path::Path::new("../data/valuation-methods");
    let lib =
        ValuationMethodLibrary::from_directory(lib_path).expect("workspace library must load");
    // Use Phase 12's vm20_stochastic_reserve which has SingleComputed
    // (default) reported_reserve_rule.
    let entry = lib.get("vm20_stochastic_reserve").unwrap();
    let recipe = entry.as_recipe();

    assert!(recipe.requires_component_max().is_none());

    let registry = build_phase13_airg_registry();
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let prescribed_mort = flat_mortality(0.007);
    let prescribed_assumptions =
        FlexibleAssumptions::new(&prescribed_mort, 0.035).with_max_months(360);
    let product = UniversalLifeProduct::new("PHASE14_SINGLE", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: Some(&prescribed_assumptions),
        scenario_registry: Some(&registry),
        state: &state,
        gross_annual_premium: 1200.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs).unwrap();

    // Phase 14 fields stay None on the SingleComputed path.
    assert!(breakdown.reported_reserve_components.is_none());
    assert!(breakdown.reported_reserve.is_none());
}

// ── PV(expenses) consumption in compute_cash_flow_prospective ──────

fn synthetic_path(num_months: u32) -> Vec<crate::output::MonthlyPeriod> {
    (1..=num_months)
        .map(|m| crate::output::MonthlyPeriod {
            month: m,
            bom_inforce: 1.0,
            premium: 1000.0,
            death_benefit: 100_000.0,
            death_claims: 100.0,
            surrender_benefits: 50.0,
            ..Default::default()
        })
        .collect()
}

/// `spec/reserve-expenses` T-201: the walk reads the expense off the
/// period. It no longer recomputes one from scalars, so what it discounts
/// is exactly what the cycle booked from the bundle's rows.
#[test]
fn cash_flow_prospective_discounts_the_periods_expense() {
    let mut path = synthetic_path(12);
    for p in &mut path {
        p.maintenance_expense = 10.0;
    }
    let r = compute_cash_flow_prospective(&path, 0, &DiscountSource::Flat(0.0), None, None, None);
    // The identity of the test above, plus PV(expense) = 12 × 10.
    assert!((r - (-10_200.0 + 120.0)).abs() < 1e-9);
}

/// DEC-201: a cash-flow reserve takes BOTH halves. §9.E.1.m requires
/// acquisition expense associated with in-force business, and a
/// valuation-anchored path fires no `AtIssue` row anyway — so summing them
/// is the honest statement of what the projection produced.
#[test]
fn cash_flow_prospective_takes_both_halves_of_the_expense() {
    let mut path = synthetic_path(12);
    path[0].acquisition_expense = 250.0;
    for p in &mut path {
        p.maintenance_expense = 10.0;
    }
    let r = compute_cash_flow_prospective(&path, 0, &DiscountSource::Flat(0.0), None, None, None);
    assert!((r - (-10_200.0 + 120.0 + 250.0)).abs() < 1e-9);
}

/// And a path that booked nothing moves nothing — which is what keeps a
/// basis whose bundle states no `[expenses]` section unchanged (REQ-105).
#[test]
fn cash_flow_prospective_is_unmoved_by_an_expense_free_path() {
    let path = synthetic_path(12);
    let r = compute_cash_flow_prospective(&path, 0, &DiscountSource::Flat(0.0), None, None, None);
    // discount = 1 (rate 0), so result = sum(claims+surrender) − sum(premium)
    // = 12 × (100 + 50) − 12 × 1000 = 1800 − 12000 = -10_200.
    assert!((r - (-10_200.0)).abs() < 1e-9);
}

// The four tests that stood here exercised `ProjectedExpensesConfig`'s
// per_policy / per_unit / percent_of_premium / inflation arithmetic. That
// type is deleted (D-4) and its arithmetic now lives in the row
// calculator, which has its own tests in `expenses.rs` over ten bases
// rather than three — including the `PerClaim` and `PerSurrender`
// termination costs the scalars could not express.

/// T-301 (REQ-302): the attribution is a DECOMPOSITION, not a second
/// estimate. The named entries sum to the `pv_expenses` term the walk put
/// into the reserve — which is the property that makes it usable as an
/// audit trail rather than a parallel number that can drift.
#[test]
fn the_expense_attribution_sums_to_the_expense_pv() {
    let mut path = synthetic_path(12);
    for (i, p) in path.iter_mut().enumerate() {
        // Two named units, one of them firing only in the first month —
        // the acquisition/maintenance shape.
        let maint = 10.0 + i as f64;
        p.maintenance_expense = maint;
        p.expenses_by_category.insert("maintenance", maint);
        if i == 0 {
            p.acquisition_expense = 250.0;
            p.expenses_by_category.insert("acquisition", 250.0);
        }
    }

    let mut attribution = std::collections::BTreeMap::new();
    let with = compute_cash_flow_prospective(
        &path,
        0,
        &DiscountSource::Flat(0.06),
        None,
        None,
        Some(&mut attribution),
    );
    let without = compute_cash_flow_prospective(
        &synthetic_path(12),
        0,
        &DiscountSource::Flat(0.06),
        None,
        None,
        None,
    );

    assert_eq!(
        attribution.keys().collect::<Vec<_>>(),
        vec!["acquisition", "maintenance"],
        "every named unit that fired is named"
    );
    let summed: f64 = attribution.values().sum();
    assert!(
        (summed - (with - without)).abs() < 1e-9,
        "attribution {summed} must sum to pv_expenses {}",
        with - without
    );
    // The valuation month is offset 0, so v = 1 and a cost incurred there
    // is carried at face — the acquisition row is the check on that.
    assert!((attribution["acquisition"] - 250.0).abs() < 1e-9);
    // Maintenance runs across all twelve months, so it IS discounted:
    // nominal is Σ(10 + i) for i = 0..11 = 186.
    assert!(
        attribution["maintenance"] < 186.0,
        "later months discount: got {}",
        attribution["maintenance"]
    );
    assert!(attribution["maintenance"] > 175.0);
}

/// Asking for it changes nothing, and a path with no named detail names
/// nothing rather than inventing a bucket.
#[test]
fn attribution_does_not_move_the_reserve_and_stays_empty_without_detail() {
    let mut path = synthetic_path(12);
    for p in &mut path {
        p.maintenance_expense = 10.0; // booked, but not named
    }
    let mut attribution = std::collections::BTreeMap::new();
    let with = compute_cash_flow_prospective(
        &path,
        0,
        &DiscountSource::Flat(0.06),
        None,
        None,
        Some(&mut attribution),
    );
    let without =
        compute_cash_flow_prospective(&path, 0, &DiscountSource::Flat(0.06), None, None, None);
    assert_eq!(
        with.to_bits(),
        without.to_bits(),
        "attribution must not touch the PV"
    );
    assert!(
        attribution.is_empty(),
        "a path with no named detail attributes nothing rather than \
         guessing a bucket — the two totals remain the fact"
    );
}

/// The period's expense is discounted, not added flat: a 12-month path
/// carrying 10/month is worth less than 120 at a positive rate, and the
/// shortfall is the discount alone.
#[test]
fn cash_flow_prospective_discount_compounds_pv_expenses() {
    let mut path = synthetic_path(12);
    for p in &mut path {
        p.maintenance_expense = 10.0;
    }
    let r = compute_cash_flow_prospective(&path, 0, &DiscountSource::Flat(0.06), None, None, None);
    let r_no_exp = compute_cash_flow_prospective(
        &synthetic_path(12),
        0,
        &DiscountSource::Flat(0.06),
        None,
        None,
        None,
    );
    let pv_exp = r - r_no_exp;
    assert!(pv_exp > 0.0 && pv_exp < 120.0);
}

// ── R6 liability-duration accumulation (REQ-520) ───────────────────

/// Build a path with a single net death-claim cash flow at `month`
/// (offset = month from valuation 0), no premiums, no surrenders.
fn single_cf_path(month: u32, amount: f64) -> Vec<crate::output::MonthlyPeriod> {
    (0..=month)
        .map(|m| crate::output::MonthlyPeriod {
            month: m,
            death_claims: if m == month { amount } else { 0.0 },
            ..Default::default()
        })
        .collect()
}

#[test]
fn liability_duration_single_cash_flow_equals_its_year() {
    // One $100 outflow at month 24 (2 years), zero discount ⇒ Macaulay
    // duration = 2.0 years exactly.
    let path = single_cf_path(24, 100.0);
    let mut dur = None;
    let pv = compute_cash_flow_prospective(
        &path,
        0,
        &DiscountSource::Flat(0.0),
        Some(&mut dur),
        None,
        None,
    );
    assert!((pv - 100.0).abs() < 1e-12);
    assert!((dur.unwrap() - 2.0).abs() < 1e-12, "got {dur:?}");
}

#[test]
fn liability_duration_two_flows_is_pv_weighted_average() {
    // $100 at month 12 (1y) and $100 at month 24 (2y), zero discount:
    // tw = 1·100 + 2·100 = 300; pv = 200; duration = 1.5 years.
    let mut path = single_cf_path(24, 100.0);
    path[12].death_claims = 100.0;
    let mut dur = None;
    let pv = compute_cash_flow_prospective(
        &path,
        0,
        &DiscountSource::Flat(0.0),
        Some(&mut dur),
        None,
        None,
    );
    assert!((pv - 200.0).abs() < 1e-12);
    assert!((dur.unwrap() - 1.5).abs() < 1e-12, "got {dur:?}");
}

#[test]
fn liability_duration_discounting_shortens_duration() {
    // With positive discounting the later flow is down-weighted, pulling
    // the Macaulay duration below the undiscounted 1.5 years.
    let mut path = single_cf_path(24, 100.0);
    path[12].death_claims = 100.0;
    let mut dur = None;
    compute_cash_flow_prospective(
        &path,
        0,
        &DiscountSource::Flat(0.05),
        Some(&mut dur),
        None,
        None,
    );
    let d = dur.unwrap();
    assert!(
        d > 1.0 && d < 1.5,
        "discounted duration {d} not in (1.0, 1.5)"
    );
}

#[test]
fn liability_duration_none_when_pv_non_positive() {
    // Premiums-only path ⇒ negative prospective (net asset) ⇒ no
    // well-defined liability duration.
    let path: Vec<_> = (0..=12)
        .map(|m| crate::output::MonthlyPeriod {
            month: m,
            premium: 100.0,
            ..Default::default()
        })
        .collect();
    let mut dur = Some(99.0);
    let pv = compute_cash_flow_prospective(
        &path,
        0,
        &DiscountSource::Flat(0.0),
        Some(&mut dur),
        None,
        None,
    );
    assert!(pv < 0.0);
    assert!(
        dur.is_none(),
        "expected None for non-positive PV, got {dur:?}"
    );
}

#[test]
fn liability_duration_not_computed_without_slot() {
    // No slot ⇒ the PV is byte-identical to the pre-feature call and no
    // duration is produced (gating proof).
    let path = single_cf_path(24, 100.0);
    let with = compute_cash_flow_prospective(
        &path,
        0,
        &DiscountSource::Flat(0.03),
        Some(&mut None),
        None,
        None,
    );
    let without =
        compute_cash_flow_prospective(&path, 0, &DiscountSource::Flat(0.03), None, None, None);
    assert_eq!(with.to_bits(), without.to_bits());
}

#[test]
fn at_issue_solve_is_invariant_to_reserve_horizon_cap() {
    // The statutory at-issue solve (CRVM valuation net premium / Alpha-Beta)
    // projects to MATURITY, decoupled from the reserve's `max_months` perf
    // cap (which bounds only the reprojected/prospective path). So a TwoTier
    // reserve must be identical whether the reserve horizon is 360 or 1200 —
    // the at-issue commutation is the same to-maturity solve either way.
    // (Before the fix this test would FAIL: the at-issue path was truncated
    // to `max_months`, so the net premium drifted with the cap.)
    let mort = flat_mortality(0.005);
    let product = UniversalLifeProduct::new("HORIZON_INV", 35, 100_000.0, 6000.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 6000.0);
    let recipe = ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![
                ProjectionPathSpec {
                    name: "at_issue".into(),
                    anchor: ProjectionAnchor::AtIssue,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Some(crate::reserve_recipe::PathFundingSpec::HybridSeed),
                },
                ProjectionPathSpec {
                    name: "reprojected".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Default::default(),
                },
            ],
        },
        valuation_premium: ValuationPremiumSpec::TwoTierAlphaBeta {
            solve_against: "at_issue".into(),
        },
        expense_allowance: ExpenseAllowanceSpec::UlCrvm1980,
        ..Default::default()
    };
    let reserve_at = |horizon: u32| {
        let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(horizon);
        let mut inputs = dispatcher_inputs(
            &recipe,
            &engine,
            &product,
            &assumptions,
            None,
            &state,
            6000.0,
        );
        inputs.horizon_months = horizon;
        compute_reserve_breakdown(&inputs).unwrap()
    };
    let capped = reserve_at(360);
    let full = reserve_at(1200);
    assert_eq!(capped.crvm_reserve.to_bits(), full.crvm_reserve.to_bits());
    assert_eq!(capped.nsl.to_bits(), full.nsl.to_bits());
    assert_eq!(
        capped.prospective_reserve.to_bits(),
        full.prospective_reserve.to_bits()
    );
}

// ── ul-model-reg-gmf: GMP-funded GMF track + Model Reg r-ratio ────

/// The Model Reg recipe shape: one GMP-funded at-issue path serving
/// the Alpha/Beta solve, the GMF(v) lookup, and (when enabled) the
/// deficiency gate.
fn model_reg_recipe(deficiency: DeficiencySpec) -> ReserveRecipe {
    ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "gmp_track".into(),
                anchor: ProjectionAnchor::AtIssue,
                assumption_set: None,
                scenario_id: None,
                scenario_set: None,
                funding: Some(PathFundingSpec::GmpSolve),
            }],
        },
        valuation_premium: ValuationPremiumSpec::TwoTierAlphaBeta {
            solve_against: "gmp_track".into(),
        },
        expense_allowance: ExpenseAllowanceSpec::UlCrvm1980,
        adequacy_ratio: AdequacyRatioSpec::RRatioGmfTrack {
            gmf_path: "gmp_track".into(),
        },
        deficiency,
        floors: FloorsSpec::default(),
        offsets: OffsetsSpec::default(),
        aggregation: AggregationSpec::Single,
        stochastic_exclusion: Default::default(),
        reported_reserve_rule: Default::default(),
        reserve_formula: Default::default(),
        projection_basis: Default::default(),
        requires_earned_rate: false,
        premium_mode: Default::default(),
        guaranteed_policy_premium: None,
        nge_crediting: None,
        sr_discount: Default::default(),
    }
}

/// T-314 (REQ-311/312/321): at-issue dispatch on the Model Reg
/// recipe — the GMF at v = 0 is the track's opening deposit (the
/// modal GMP), r compares the policy's opening fund against it, the
/// breakdown arithmetic holds, and the at-issue zero-reserve
/// invariant (prospective = Alpha + E) survives the GMP funding.
#[test]
fn gmf_track_at_issue_invariant_and_opening_deposit() {
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("MODELREG_ISSUE", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let recipe = model_reg_recipe(DeficiencySpec::Disabled);
    let inputs = dispatcher_inputs(
        &recipe,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        1200.0,
    );
    let breakdown =
        compute_reserve_breakdown(&inputs).expect("Model Reg at-issue dispatch must succeed");

    // Independent GMP solve — same deterministic path as the dispatcher.
    let gmp = solve_guaranteed_maturity_premium(
        &engine,
        &product,
        &assumptions,
        None,
        product.premium_mode,
    )
    .expect("standalone GMP solve");
    let gmf = breakdown
        .guaranteed_maturity_fund
        .expect("RRatioGmfTrack must capture the GMF");
    assert_eq!(
        gmf.to_bits(),
        gmp.gmp_modal.to_bits(),
        "at-issue GMF must be the track's opening deposit (modal GMP): \
         gmf = {gmf}, gmp_modal = {}",
        gmp.gmp_modal
    );
    let expected_r = (state.account_value / gmf).min(1.0);
    assert!(
        (breakdown.adequacy_ratio - expected_r).abs() < 1e-12,
        "r = {} but fund/GMF(0) = {expected_r}",
        breakdown.adequacy_ratio
    );
    assert!(
        breakdown.invariant_residual() < 1e-9,
        "breakdown arithmetic drift: {}",
        breakdown.invariant_residual()
    );
    // At-issue zero-reserve invariant on the GMP-funded path
    // (REQ-321): prospective = Alpha + E by the solver's construction.
    let alpha = breakdown.alpha.expect("TwoTierAlphaBeta emits alpha");
    let e = breakdown
        .expense_allowance
        .expect("UlCrvm1980 emits the expense allowance");
    assert!(
        (breakdown.prospective_reserve - (alpha + e)).abs() < 1e-6,
        "at-issue prospective {} ≠ Alpha + E = {}",
        breakdown.prospective_reserve,
        alpha + e
    );
}

/// REQ-311: at a non-issue valuation month v, GMF(v) is the track's
/// per-contract EOM account value at month v — read at the valuation
/// month, NOT the terminal value (the retired r_ratio_flex_ul convention).
#[test]
fn gmf_track_non_issue_reads_valuation_month() {
    use crate::engine::AtIssueFunding;

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let product = UniversalLifeProduct::new("MODELREG_V12", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let mut state = PolicyState::from_ul_product(&product, 1200.0);
    state.policy_month = 13; // v = 12
    state.attained_age_months = 35 * 12 + 12;

    let recipe = model_reg_recipe(DeficiencySpec::Disabled);
    let inputs = dispatcher_inputs(
        &recipe,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        1200.0,
    );
    let breakdown =
        compute_reserve_breakdown(&inputs).expect("Model Reg non-issue dispatch must succeed");

    // Rebuild the track independently and read month 12 (path[11]).
    let gmp = solve_guaranteed_maturity_premium(
        &engine,
        &product,
        &assumptions,
        None,
        product.premium_mode,
    )
    .expect("standalone GMP solve");
    let horizon = (product.maturity_age * 12).saturating_sub(product.issue_age * 12);
    let track = engine
        .project_at_issue_path_with_funding(
            &product,
            &assumptions,
            AtIssueFunding::LevelModal {
                modal_premium: gmp.gmp_modal,
                premium_mode: gmp.premium_mode,
            },
            horizon,
            None,
        )
        .expect("track build");
    let p = &track[11];
    let expected_gmf = p.eom_account_value / p.eom_inforce;
    let gmf = breakdown
        .guaranteed_maturity_fund
        .expect("RRatioGmfTrack must capture the GMF");
    assert_eq!(
        gmf.to_bits(),
        expected_gmf.to_bits(),
        "GMF(12) must be the track's per-contract EOM AV at month 12: \
         got {gmf}, track says {expected_gmf}"
    );
    // And it is NOT the terminal read the old construct used.
    let terminal = track.last().unwrap();
    let terminal_per_contract = terminal.eom_account_value / terminal.eom_inforce;
    assert!(
        (gmf - terminal_per_contract).abs() > 1.0,
        "GMF(12) {gmf} should differ from the terminal value \
         {terminal_per_contract} — the read moved to the valuation month"
    );
    let expected_r = (state.account_value / gmf).min(1.0);
    assert!(
        (breakdown.adequacy_ratio - expected_r).abs() < 1e-12,
        "r = {} but fund/GMF(12) = {expected_r}",
        breakdown.adequacy_ratio
    );
}

/// DEC-303: with gate_premium = gmp the deficiency gate is
/// policy-state-independent — the addition is identical whatever the
/// actual gross premium is, and it equals what the GMP-vs-Beta
/// comparison dictates. The actual-gross gate on the same fixture
/// moves with the gross (the pre-feature behavior).
/// A policy valued inside an affinity group — whose product carries
/// the group's first member's face — must reserve exactly as the same
/// policy valued alone. The face override has to reach every nested
/// evaluation; here the alt-min deficiency overlay, whose breakdown the
/// GMP gate attaches as the audit.
#[test]
fn face_override_reaches_the_alt_min_overlay() {
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_mort = flat_mortality(0.010);
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, 0.03).with_max_months(360);
    let engine = FlexibleProductEngine::new();
    let recipe = model_reg_recipe(DeficiencySpec::AltMinBasis {
        assumption_set: "alt_min_test".into(),
        gate_premium: GatePremiumSpec::Gmp,
    });
    let face = 400_000.0;
    let group_product = UniversalLifeProduct::new("FACE_GROUP", 35, 100_000.0, 1200.0);
    let own_product = UniversalLifeProduct::new("FACE_GROUP", 35, face, 1200.0);
    let state = PolicyState::from_ul_product(&own_product, 1200.0);
    let dispatch = |product: &UniversalLifeProduct| {
        compute_reserve_breakdown(&DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe: &recipe,
            engine: &engine,
            product,
            assumptions: &assumptions,
            alt_min_assumptions: Some(&alt_assumptions),
            prescribed_assumptions: None,
            scenario_registry: None,
            state: &state,
            gross_annual_premium: 1200.0,
            actual_premium_mode: own_product.premium_mode,
            horizon_months: 360,
            precomputed_solve: None,
            policy_gmp: None,
            face_amount_override: Some(face),
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        })
        .expect("dispatch")
    };
    let alone = dispatch(&own_product);
    assert!(
        alone.alt_min_gmp_modal.is_some(),
        "the GMP gate records the overlay's GMP_alt"
    );
    assert_eq!(dispatch(&group_product), alone);
}

/// The GMP is solved at the POLICY's premium mode (DEC-302, reaffirmed
/// 2026-09-28). An annual-pay policy inside a group whose product
/// defaults to monthly must reserve exactly as the same policy valued
/// alone with an annual product — the GMP solve, the GMP-funded track
/// and the alt-min GMP all follow the policy's mode.
#[test]
fn gmp_follows_the_policy_premium_mode() {
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_mort = flat_mortality(0.010);
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, 0.03).with_max_months(360);
    let engine = FlexibleProductEngine::new();
    let recipe = model_reg_recipe(DeficiencySpec::AltMinBasis {
        assumption_set: "alt_min_test".into(),
        gate_premium: GatePremiumSpec::Gmp,
    });
    let product_at = |mode: u32| {
        UniversalLifeProduct::new("GMP_MODE", 35, 100_000.0, 1200.0).with_premium_mode(mode)
    };
    let (monthly_product, annual_product) = (product_at(12), product_at(1));
    let state = PolicyState::from_ul_product(&annual_product, 1200.0);
    let dispatch = |product: &UniversalLifeProduct, policy_mode: u32| {
        compute_reserve_breakdown(&DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe: &recipe,
            engine: &engine,
            product,
            assumptions: &assumptions,
            alt_min_assumptions: Some(&alt_assumptions),
            prescribed_assumptions: None,
            scenario_registry: None,
            state: &state,
            gross_annual_premium: 1200.0,
            actual_premium_mode: policy_mode,
            horizon_months: 360,
            precomputed_solve: None,
            policy_gmp: None,
            face_amount_override: Some(100_000.0),
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        })
        .expect("dispatch")
    };

    // Grouped (monthly product default) vs alone (annual product), both
    // for an annual-pay policy.
    let alone = dispatch(&annual_product, 1);
    assert_eq!(dispatch(&monthly_product, 1), alone);

    // The mode is load-bearing: the same policy paying monthly solves a
    // different GMP.
    let monthly = dispatch(&monthly_product, 12);
    assert_ne!(
        alone.alt_min_gmp_annualized.map(f64::to_bits),
        monthly.alt_min_gmp_annualized.map(f64::to_bits),
        "annual and monthly payment must solve different GMPs"
    );
}

#[test]
fn deficiency_gate_premium_gmp_is_state_independent() {
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_mort = flat_mortality(0.010);
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, 0.03).with_max_months(360);
    let product = UniversalLifeProduct::new("MODELREG_GATE", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let dispatch = |gate: GatePremiumSpec, gross: f64| {
        let recipe = model_reg_recipe(DeficiencySpec::AltMinBasis {
            assumption_set: "alt_min_test".into(),
            gate_premium: gate,
        });
        let inputs = DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe: &recipe,
            engine: &engine,
            product: &product,
            assumptions: &assumptions,
            alt_min_assumptions: Some(&alt_assumptions),
            prescribed_assumptions: None,
            scenario_registry: None,
            state: &state,
            gross_annual_premium: gross,
            actual_premium_mode: product.premium_mode,
            horizon_months: 360,
            precomputed_solve: None,
            policy_gmp: None,
            face_amount_override: None,
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        };
        compute_reserve_breakdown(&inputs).expect("gate dispatch")
    };

    // Probe Beta and the GMP once.
    let probe = dispatch(GatePremiumSpec::Gmp, 1200.0);
    let beta_monthly = probe.beta.expect("TwoTierAlphaBeta emits beta");
    let gmp = solve_guaranteed_maturity_premium(
        &engine,
        &product,
        &assumptions,
        None,
        product.premium_mode,
    )
    .expect("standalone GMP solve");

    // The GMP gate must not move with the actual gross.
    let deficient_gross = dispatch(GatePremiumSpec::Gmp, beta_monthly * 12.0 * 0.9);
    let priced_gross = dispatch(GatePremiumSpec::Gmp, beta_monthly * 12.0 * 1.1);
    assert_eq!(
        deficient_gross.deficiency_addition.to_bits(),
        priced_gross.deficiency_addition.to_bits(),
        "GMP gate must be independent of the actual gross premium: \
         {} vs {}",
        deficient_gross.deficiency_addition,
        priced_gross.deficiency_addition
    );
    // And its outcome is exactly the GMP-vs-Beta rule.
    let gmp_gate_open = gmp.gmp_annualized / 12.0 < beta_monthly;
    if gmp_gate_open {
        assert!(
            probe.deficiency_addition >= 0.0,
            "gate open ⇒ addition = max(0, alt − basic) ≥ 0"
        );
    } else {
        assert_eq!(
            probe.deficiency_addition,
            0.0,
            "GMP {}/mo ≥ Beta {}/mo ⇒ gate closed, addition must be 0",
            gmp.gmp_annualized / 12.0,
            beta_monthly
        );
    }
    // The actual-gross gate on the same fixture DOES move with gross
    // (sanity that the two knob settings differ in kind).
    let ag_deficient = dispatch(GatePremiumSpec::ActualGross, beta_monthly * 12.0 * 0.9);
    let ag_priced = dispatch(GatePremiumSpec::ActualGross, beta_monthly * 12.0 * 1.1);
    assert!(
        ag_deficient.deficiency_addition > 0.0,
        "actual-gross gate must fire below Beta"
    );
    assert_eq!(
        ag_priced.deficiency_addition, 0.0,
        "actual-gross gate must stay closed above Beta"
    );
}

/// xxx-axxx (T-411, REQ-420/421): under the Gmp gate the breakdown
/// carries the alt-min chain at full f64 — GMP_alt bit-identical to
/// a standalone solve under the alt basis, and the addition
/// re-derivable as `max(0, alt_min_crvm − crvm)`. Under the
/// ActualGross gate all six fields stay None even when the policy
/// IS deficient, so the pre-feature deficient golden's emitted row
/// set is unchanged.
#[test]
fn alt_min_audit_fields_populate_only_under_gmp_gate() {
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_mort = flat_mortality(0.010);
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, 0.03).with_max_months(360);
    let product = UniversalLifeProduct::new("MODELREG_ALTAUDIT", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    let dispatch = |gate: GatePremiumSpec, gross: f64| {
        let recipe = model_reg_recipe(DeficiencySpec::AltMinBasis {
            assumption_set: "alt_min_test".into(),
            gate_premium: gate,
        });
        let inputs = DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe: &recipe,
            engine: &engine,
            product: &product,
            assumptions: &assumptions,
            alt_min_assumptions: Some(&alt_assumptions),
            prescribed_assumptions: None,
            scenario_registry: None,
            state: &state,
            gross_annual_premium: gross,
            actual_premium_mode: product.premium_mode,
            horizon_months: 360,
            precomputed_solve: None,
            policy_gmp: None,
            face_amount_override: None,
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        };
        compute_reserve_breakdown(&inputs).expect("gate dispatch")
    };

    // Gmp gate: the alt-min chain travels.
    let gmp_bd = dispatch(GatePremiumSpec::Gmp, 1200.0);
    let alt_crvm = gmp_bd
        .alt_min_crvm_reserve
        .expect("Gmp gate must emit alt_min_crvm_reserve");
    assert!(gmp_bd.alt_min_adequacy_ratio.is_some());
    assert!(gmp_bd.alt_min_prospective_reserve.is_some());
    assert!(gmp_bd.alt_min_guaranteed_maturity_fund.is_some());
    // REQ-421: addition re-derivable from the emitted chain.
    assert_eq!(
        gmp_bd.deficiency_addition.to_bits(),
        if gmp_bd.guaranteed_maturity_premium_annualized.unwrap() / 12.0 < gmp_bd.beta.unwrap() {
            (alt_crvm - gmp_bd.crvm_reserve).max(0.0).to_bits()
        } else {
            0.0_f64.to_bits()
        },
        "deficiency_addition must be re-derivable from the emitted fields"
    );
    // REQ-304 linkage: GMP_alt is the standalone alt-basis solve.
    let alt_gmp = solve_guaranteed_maturity_premium(
        &engine,
        &product,
        &alt_assumptions,
        None,
        product.premium_mode,
    )
    .expect("standalone alt-basis GMP solve");
    assert_eq!(
        gmp_bd.alt_min_gmp_modal.unwrap().to_bits(),
        alt_gmp.gmp_modal.to_bits(),
        "alt_min_gmp_modal must be the alt-basis GMP solve"
    );
    assert_eq!(
        gmp_bd.alt_min_gmp_annualized.unwrap().to_bits(),
        alt_gmp.gmp_annualized.to_bits(),
    );

    // ActualGross gate, deficient gross: addition fires but the
    // audit fields stay None (pre-feature row set).
    let beta = gmp_bd.beta.expect("TwoTierAlphaBeta emits beta");
    let ag_bd = dispatch(GatePremiumSpec::ActualGross, beta * 12.0 * 0.9);
    assert!(
        ag_bd.deficiency_addition > 0.0,
        "precondition: the actual-gross gate fires below Beta"
    );
    assert!(ag_bd.alt_min_gmp_modal.is_none());
    assert!(ag_bd.alt_min_gmp_annualized.is_none());
    assert!(ag_bd.alt_min_guaranteed_maturity_fund.is_none());
    assert!(ag_bd.alt_min_adequacy_ratio.is_none());
    assert!(ag_bd.alt_min_prospective_reserve.is_none());
    assert!(ag_bd.alt_min_crvm_reserve.is_none());
}

/// REQ-304: the alt-min recursion re-solves the GMP under the ALT-MIN
/// basis. Proven by routing: an alt-min basis whose guarantees cannot
/// endow (crushing mortality → mortality-derived COI consumes any
/// premium) fails the dispatch with the GMP ceiling error, even
/// though the basic basis solves fine.
#[test]
fn alt_min_recursion_resolves_gmp_under_alt_basis() {
    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    // Option B fixes NAR at the specified amount, so the monthly
    // mortality-derived COI is q_m × SA. With q = 1.0 that is the
    // full SA per month (100k) — strictly above the 10×SA ceiling's
    // modal premium (83,333/mo) — so endowment is unreachable under
    // the alt guarantees at ANY admissible premium. (Under Option A
    // the corridor scales NAR with AV, and a large enough premium
    // always outruns even q = 1 — which is why this test pins
    // Option B.)
    let alt_mort = flat_mortality(1.0);
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, 0.03).with_max_months(360);
    let product = UniversalLifeProduct::new("MODELREG_ALTFAIL", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::IncreasingB);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);

    // Basic basis alone: solves.
    assert!(
        solve_guaranteed_maturity_premium(
            &engine,
            &product,
            &assumptions,
            None,
            product.premium_mode
        )
        .is_ok(),
        "precondition: the basic basis must endow"
    );
    // Alt basis alone: cannot endow.
    assert!(
        solve_guaranteed_maturity_premium(
            &engine,
            &product,
            &alt_assumptions,
            None,
            product.premium_mode
        )
        .is_err(),
        "precondition: the alt-min basis must NOT endow"
    );

    let recipe = model_reg_recipe(DeficiencySpec::AltMinBasis {
        assumption_set: "alt_min_test".into(),
        gate_premium: GatePremiumSpec::Gmp,
    });
    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: Some(&alt_assumptions),
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 1200.0,
        actual_premium_mode: product.premium_mode,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let err = compute_reserve_breakdown(&inputs)
        .expect_err("alt-min recursion must re-solve (and fail) under the alt basis");
    assert!(
        err.to_string().contains("cannot endow"),
        "expected the GMP ceiling error from the ALT basis, got: {err}"
    );
}

/// T-320: on the Model Reg recipe, a cache-hit firing (injected
/// `AtIssueSolve` carrying gmp + gmf_track, path build skipped) is
/// bit-identical to a cold firing at every valuation month —
/// including the GMF(v) lookup, the r-ratio, the GMP-gated
/// deficiency, and the emitted GMP intermediates.
#[test]
fn gmp_cache_hit_is_bit_identical_to_cold_firing() {
    use crate::inner_loop::InnerLoopValuation;

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_mort = flat_mortality(0.010);
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, 0.03).with_max_months(360);
    let product = UniversalLifeProduct::new("MODELREG_CACHE", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();

    let recipe = model_reg_recipe(DeficiencySpec::AltMinBasis {
        assumption_set: "alt_min_test".into(),
        gate_premium: GatePremiumSpec::Gmp,
    });
    // T-320: the Model Reg shape must engage the cache.
    assert_eq!(recipe.cacheable_at_issue_solve(), Some("gmp_track"));

    // Build the cached solve exactly as the ALM orchestrator does.
    let valuation = InnerLoopValuation {
        basis_name: "stat".to_string(),
        assumptions: FlexibleAssumptions::new(&mort, 0.04).with_max_months(360),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe.clone()),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let solve = engine
        .build_at_issue_solve(&product, &valuation, 100.0, 1, product.face_amount, None)
        .expect("GMP-funded recipe must build a cacheable solve");
    assert!(solve.gmp.is_some(), "cached solve must carry the GMP");
    assert!(
        solve.gmf_track.is_some(),
        "cached solve must carry the GMF track"
    );

    for vm in [1u32, 13, 61, 121] {
        let mut state = PolicyState::from_ul_product(&product, 1200.0);
        state.policy_month = vm;
        state.attained_age_months = product.issue_age * 12 + (vm - 1);

        let mk_inputs = |pre| DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe: &recipe,
            engine: &engine,
            product: &product,
            assumptions: &assumptions,
            alt_min_assumptions: Some(&alt_assumptions),
            prescribed_assumptions: None,
            scenario_registry: None,
            state: &state,
            gross_annual_premium: 1200.0,
            actual_premium_mode: product.premium_mode,
            horizon_months: 360,
            precomputed_solve: pre,
            policy_gmp: None,
            face_amount_override: None,
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        };
        let fresh = compute_reserve_breakdown(&mk_inputs(None)).unwrap();
        let cached = compute_reserve_breakdown(&mk_inputs(Some(&solve))).unwrap();

        for (label, a, b) in [
            (
                "guaranteed_maturity_fund",
                fresh.guaranteed_maturity_fund.unwrap(),
                cached.guaranteed_maturity_fund.unwrap(),
            ),
            (
                "gmp_modal",
                fresh.guaranteed_maturity_premium_modal.unwrap(),
                cached.guaranteed_maturity_premium_modal.unwrap(),
            ),
            (
                "adequacy_ratio",
                fresh.adequacy_ratio,
                cached.adequacy_ratio,
            ),
            ("crvm_reserve", fresh.crvm_reserve, cached.crvm_reserve),
            (
                "deficiency_addition",
                fresh.deficiency_addition,
                cached.deficiency_addition,
            ),
            ("nsl", fresh.nsl, cached.nsl),
        ] {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "{label} drift between cold and cache-hit firing at vm={vm}: \
                 {a} vs {b}"
            );
        }
    }
}

/// The alt-min overlay reads its own cached solve (GMP_alt, commutation,
/// Alpha/Beta) and stays bit-identical to a cold firing that re-solves it.
#[test]
fn alt_min_cache_hit_is_bit_identical_to_cold_firing() {
    use crate::inner_loop::InnerLoopValuation;

    let mort = flat_mortality(0.005);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_mort = flat_mortality(0.010);
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, 0.03).with_max_months(360);
    let product = UniversalLifeProduct::new("MODELREG_ALT_CACHE", 35, 100_000.0, 1200.0);
    let engine = FlexibleProductEngine::new();

    let recipe = model_reg_recipe(DeficiencySpec::AltMinBasis {
        assumption_set: "alt_min_test".into(),
        gate_premium: GatePremiumSpec::Gmp,
    });
    let valuation = InnerLoopValuation {
        basis_name: "stat".to_string(),
        assumptions: FlexibleAssumptions::new(&mort, 0.04).with_max_months(360),
        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(recipe.clone()),
        prescribed_assumptions: None,
        alt_min_assumptions: Some(FlexibleAssumptions::new(&alt_mort, 0.03).with_max_months(360)),
        scenario_registry: None,
    };
    let solve = engine
        .build_at_issue_solve(&product, &valuation, 100.0, 1, product.face_amount, None)
        .expect("GMP-funded recipe must build a cacheable solve");
    let alt = solve
        .alt_min
        .as_deref()
        .expect("alt-min solve must be cached");
    // REQ-304: the cached GMP_alt is the alt basis's own, not the primary's.
    let alt_gmp = solve_guaranteed_maturity_premium(
        &engine,
        &product,
        &alt_assumptions,
        Some(product.face_amount),
        product.premium_mode,
    )
    .unwrap();
    assert_eq!(
        alt.gmp.as_ref().unwrap().gmp_modal.to_bits(),
        alt_gmp.gmp_modal.to_bits()
    );
    assert_ne!(
        alt.gmp.as_ref().unwrap().gmp_modal.to_bits(),
        solve.gmp.as_ref().unwrap().gmp_modal.to_bits()
    );

    for vm in [1u32, 13, 61, 121] {
        let mut state = PolicyState::from_ul_product(&product, 1200.0);
        state.policy_month = vm;
        state.attained_age_months = product.issue_age * 12 + (vm - 1);

        let mk_inputs = |pre| DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe: &recipe,
            engine: &engine,
            product: &product,
            assumptions: &assumptions,
            alt_min_assumptions: Some(&alt_assumptions),
            prescribed_assumptions: None,
            scenario_registry: None,
            state: &state,
            gross_annual_premium: 1200.0,
            actual_premium_mode: product.premium_mode,
            horizon_months: 360,
            precomputed_solve: pre,
            policy_gmp: None,
            face_amount_override: None,
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        };
        let fresh = compute_reserve_breakdown(&mk_inputs(None)).unwrap();
        let cached = compute_reserve_breakdown(&mk_inputs(Some(&solve))).unwrap();

        for (label, a, b) in [
            (
                "alt_min_gmp_modal",
                fresh.alt_min_gmp_modal,
                cached.alt_min_gmp_modal,
            ),
            (
                "alt_min_guaranteed_maturity_fund",
                fresh.alt_min_guaranteed_maturity_fund,
                cached.alt_min_guaranteed_maturity_fund,
            ),
            (
                "alt_min_adequacy_ratio",
                fresh.alt_min_adequacy_ratio,
                cached.alt_min_adequacy_ratio,
            ),
            (
                "alt_min_prospective_reserve",
                fresh.alt_min_prospective_reserve,
                cached.alt_min_prospective_reserve,
            ),
            (
                "alt_min_crvm_reserve",
                fresh.alt_min_crvm_reserve,
                cached.alt_min_crvm_reserve,
            ),
            (
                "deficiency_addition",
                Some(fresh.deficiency_addition),
                Some(cached.deficiency_addition),
            ),
            (
                "crvm_reserve",
                Some(fresh.crvm_reserve),
                Some(cached.crvm_reserve),
            ),
        ] {
            assert_eq!(
                a.map(f64::to_bits),
                b.map(f64::to_bits),
                "{label} drift between cold and cache-hit firing at vm={vm}: \
                 {a:?} vs {b:?}"
            );
        }
    }
}

// ── recipe-path-gpvad PR-1 ─────────────────────────────────────────

fn cfm_recipe(scenario_set: Option<&str>, cte: bool) -> crate::reserve_recipe::ReserveRecipe {
    use crate::reserve_recipe::{
        AggregationSpec, ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec, ReserveRecipe,
        ValuationPremiumSpec,
    };
    ReserveRecipe {
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: scenario_set.map(str::to_string),
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: false,
            naer_config: None,
        },
        aggregation: if cte {
            AggregationSpec::Cte { level: 0.7 }
        } else {
            AggregationSpec::Single
        },
        // Current basis so the scenario's credited rate reaches the flows.
        projection_basis: crate::product_config::InnerLoopBasis::Current,
        ..Default::default()
    }
}

/// REQ-101 / REQ-103 at the walk: the emitted vector is the path's
/// signed, inflow-positive net cash flow from the valuation month, the
/// maturity endowment an outflow, and discounted at the walk's own flat
/// rate under `BeginningOfMonth` it reproduces the returned present value
/// — with the historical entries of an `AtIssue` path skipped.
#[test]
fn net_cash_flows_reproduce_the_walk_present_value() {
    use crate::output::MonthlyPeriod;
    use actuarial_math::gpvad::{CashFlowTiming, deterministic_reserve_pv};
    let mk = |dc: f64, sb: f64, prem: f64, mat: f64| MonthlyPeriod {
        death_claims: dc,
        surrender_benefits: sb,
        premium: prem,
        maturity_benefit: mat,
        bom_inforce: 1.0,
        ..Default::default()
    };
    let path = vec![
        mk(9.0, 1.0, 50.0, 0.0),  // historical (skipped)
        mk(9.5, 1.5, 50.0, 0.0),  // historical (skipped)
        mk(10.0, 2.0, 50.0, 0.0), // historical (skipped)
        mk(100.5, 50.25, 200.75, 0.0),
        mk(110.3, 55.10, 210.90, 0.0),
        mk(121.7, 60.40, 198.30, 0.0),
        mk(133.9, 66.80, 187.60, 0.0),
        mk(147.2, 73.40, 0.0, 5_000.0), // maturity month
    ];
    let rate = 0.0425;
    let mut ncf = Vec::new();
    let with = compute_cash_flow_prospective(
        &path,
        3,
        &DiscountSource::Flat(rate),
        None,
        Some(&mut ncf),
        None,
    );
    let without =
        compute_cash_flow_prospective(&path, 3, &DiscountSource::Flat(rate), None, None, None);
    assert_eq!(
        with.to_bits(),
        without.to_bits(),
        "emission must not touch the PV"
    );
    assert_eq!(ncf.len(), 5, "one entry per month from the valuation month");
    for (m, p) in path[3..].iter().enumerate() {
        let expected = p.premium - (p.death_claims + p.surrender_benefits + p.maturity_benefit);
        assert_eq!(ncf[m].to_bits(), expected.to_bits(), "month {m}");
    }
    assert!(ncf[4] < -5_000.0, "the endowment is an outflow: {}", ncf[4]);
    assert!(
        ncf[0] > 0.0,
        "a premium-heavy month is an inflow: {}",
        ncf[0]
    );
    // The identity that pins the timing convention (design D-2).
    let monthly = (1.0 + rate).powf(1.0 / 12.0) - 1.0;
    let dr = deterministic_reserve_pv(&ncf, &[monthly], CashFlowTiming::BeginningOfMonth);
    assert!(
        (dr - with).abs() <= 1e-9 * with.abs().max(1.0),
        "deterministic_reserve_pv {dr} vs walk {with}"
    );
    // End-of-month would NOT reproduce it — the convention is not a free choice.
    let eom = deterministic_reserve_pv(&ncf, &[monthly], CashFlowTiming::EndOfMonth);
    assert!((eom - with).abs() > 1e-6 * with.abs());
}

/// REQ-102 / REQ-103 at the breakdown: off ⇒ `None` and the reserve is
/// byte-identical; on ⇒ the vector, and its flat-NAER present value is
/// the breakdown's `prospective_reserve`.
#[test]
fn cash_flow_method_emits_net_cash_flows_only_when_gated() {
    use actuarial_math::gpvad::{CashFlowTiming, deterministic_reserve_pv};
    let mort = flat_mortality(0.005);
    let product = UniversalLifeProduct::new("GPVAD_CFM_NCF", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);
    let recipe = cfm_recipe(None, false);
    let run = |assumptions: &FlexibleAssumptions| {
        compute_reserve_breakdown(&DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe: &recipe,
            engine: &engine,
            product: &product,
            assumptions,
            alt_min_assumptions: None,
            prescribed_assumptions: None,
            scenario_registry: None,
            state: &state,
            gross_annual_premium: 0.0,
            horizon_months: 360,
            precomputed_solve: None,
            policy_gmp: None,
            face_amount_override: None,
            actual_premium_mode: product.premium_mode,
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        })
        .unwrap()
    };
    let off = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let on = FlexibleAssumptions::new(&mort, 0.04)
        .with_max_months(360)
        .with_net_cash_flows();
    let bd_off = run(&off);
    let bd_on = run(&on);
    assert!(bd_off.net_cash_flows.is_none(), "off ⇒ None");
    assert!(bd_off.scenario_name.is_none());
    assert_eq!(bd_off.nsl.to_bits(), bd_on.nsl.to_bits());
    assert_eq!(
        bd_off.prospective_reserve.to_bits(),
        bd_on.prospective_reserve.to_bits()
    );
    let ncf = bd_on.net_cash_flows.as_ref().expect("on ⇒ Some");
    assert!(!ncf.is_empty() && ncf.len() <= 360);
    let monthly = (1.0 + 0.04f64).powf(1.0 / 12.0) - 1.0;
    let dr = deterministic_reserve_pv(ncf, &[monthly], CashFlowTiming::BeginningOfMonth);
    assert!(
        (dr - bd_on.prospective_reserve).abs() <= 1e-9 * bd_on.prospective_reserve.abs().max(1.0),
        "{dr} vs {}",
        bd_on.prospective_reserve
    );
}

/// REQ-104 / REQ-105 (fan-out): every per-scenario breakdown is tagged
/// with its registry scenario in fan-out order and carries its own
/// vector; the parent carries none.
#[test]
fn fan_out_tags_scenarios_and_carries_per_scenario_vectors() {
    use crate::scenario_registry::ScenarioRegistry;
    use actuarial_math::scenario::generator::{GeneratedMonth, GeneratedScenario};
    let mut registry = ScenarioRegistry::new();
    let scenarios: Vec<GeneratedScenario> = (1..=4)
        .map(|i| GeneratedScenario {
            scenario_index: i - 1,
            months: vec![GeneratedMonth {
                month: 0,
                risk_free_rate: 0.02 + 0.01 * i as f64,
                credit_spread: 0.01,
                yield_curve: vec![(12, 0.04)],
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.0; 3],
                derived: Vec::new(),
            }],
        })
        .collect();
    registry.register_generated_set("set_a", scenarios).unwrap();
    let matching: Vec<String> = registry
        .names()
        .into_iter()
        .filter(|n| n.starts_with("set_a"))
        .map(str::to_string)
        .collect();
    assert_eq!(matching.len(), 4);

    let mort = flat_mortality(0.005);
    // Increasing death benefit (face + AV): the scenario's credited rate
    // reaches the death claims, so the vectors differ by scenario. Under a
    // level benefit with no lapses the flows are rate-independent.
    let product = UniversalLifeProduct::new("GPVAD_FANOUT", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::IncreasingB);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);
    let recipe = cfm_recipe(Some("set_a"), true);
    let run = |assumptions: &FlexibleAssumptions| {
        compute_reserve_breakdown(&DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe: &recipe,
            engine: &engine,
            product: &product,
            assumptions,
            alt_min_assumptions: None,
            prescribed_assumptions: None,
            scenario_registry: Some(&registry),
            state: &state,
            gross_annual_premium: 1200.0,
            horizon_months: 120,
            precomputed_solve: None,
            policy_gmp: None,
            face_amount_override: None,
            actual_premium_mode: product.premium_mode,
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        })
        .unwrap()
    };
    let on = FlexibleAssumptions::new(&mort, 0.04)
        .with_max_months(120)
        .with_net_cash_flows();
    let bd = run(&on);
    assert!(
        bd.net_cash_flows.is_none(),
        "the parent aggregates; no vector"
    );
    assert!(bd.scenario_name.is_none());
    let per = bd.scenario_breakdowns.as_ref().expect("fan-out detail");
    assert_eq!(per.len(), 4);
    for (i, b) in per.iter().enumerate() {
        assert_eq!(
            b.scenario_name.as_deref(),
            Some(matching[i].as_str()),
            "order"
        );
        let v = b.net_cash_flows.as_ref().expect("per-scenario vector");
        assert!(!v.is_empty());
    }
    // Scenarios differ ⇒ at least one vector differs from another.
    let first = per[0].net_cash_flows.as_ref().unwrap();
    assert!(
        per[1..]
            .iter()
            .any(|b| b.net_cash_flows.as_ref().unwrap() != first)
    );
    // Off ⇒ tagged but no vectors.
    let off = FlexibleAssumptions::new(&mort, 0.04).with_max_months(120);
    let bd_off = run(&off);
    for b in bd_off.scenario_breakdowns.as_ref().unwrap() {
        assert!(b.scenario_name.is_some());
        assert!(b.net_cash_flows.is_none());
    }
    assert_eq!(bd.nsl.to_bits(), bd_off.nsl.to_bits());
}

/// REQ-105: `InnerLoopResult.net_cash_flows` is present on both routings
/// — the PV closure (breakdown `None`) and the recipe dispatch (breakdown
/// `Some`) — and absent when the flag is off. On the PV routing the
/// vector's flat present value is the accumulator's own net PV.
#[test]
fn inner_loop_result_carries_net_cash_flows_on_both_routings() {
    use crate::inner_loop::InnerLoopValuation;
    use actuarial_math::gpvad::{CashFlowTiming, deterministic_reserve_pv};
    let mort = flat_mortality(0.005);
    let product = UniversalLifeProduct::new("GPVAD_ROUTING", 35, 100_000.0, 1200.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 1200.0);
    let valuation = |recipe: Option<crate::reserve_recipe::ReserveRecipe>, emit: bool| {
        let mut assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(120);
        assumptions.emit_net_cash_flows = emit;
        InnerLoopValuation {
            basis_name: "b".into(),
            assumptions,
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }
    };
    let run = |v: &InnerLoopValuation| {
        engine
            .project_inner_loop_with_face_amount_recipe_aware(
                &state, &product, v, 100.0, 1, 100_000.0, None,
            )
            .unwrap()
    };
    // PV routing.
    let pv_on = run(&valuation(None, true));
    assert!(pv_on.breakdown.is_none());
    let ncf = pv_on.net_cash_flows.as_ref().expect("PV routing emits");
    assert_eq!(ncf.len() as u32, pv_on.accumulator.months_projected);
    let monthly = (1.0 + 0.04f64).powf(1.0 / 12.0) - 1.0;
    let dr = deterministic_reserve_pv(ncf, &[monthly], CashFlowTiming::BeginningOfMonth);
    let net_pv = pv_on.accumulator.pv_benefits - pv_on.accumulator.pv_premiums;
    assert!(
        (dr - net_pv).abs() <= 1e-9 * net_pv.abs().max(1.0),
        "{dr} vs {net_pv}"
    );
    let pv_off = run(&valuation(None, false));
    assert!(pv_off.net_cash_flows.is_none());
    assert_eq!(pv_off.reserve.to_bits(), pv_on.reserve.to_bits());
    // Recipe routing.
    let rc_on = run(&valuation(Some(cfm_recipe(None, false)), true));
    assert!(rc_on.breakdown.is_some());
    assert!(rc_on.net_cash_flows.is_some(), "recipe routing emits");
    assert_eq!(
        rc_on.net_cash_flows,
        rc_on.breakdown.as_ref().unwrap().net_cash_flows,
        "read from one place"
    );
    let rc_off = run(&valuation(Some(cfm_recipe(None, false)), false));
    assert!(rc_off.net_cash_flows.is_none());
    assert_eq!(rc_off.reserve.to_bits(), rc_on.reserve.to_bits());
}

/// Reserves honour no-lapse guarantees (actuary, 2026-09-29). A VM-20
/// recipe declaring `guaranteed_policy_premium = "gmp"` pays a guaranteed
/// policy's GMP, solved at issue under the basis's OWN assumptions (under
/// VM-20 there is one statutory rule, so the GMP is the VM-20 basis's),
/// at the policy's mode, and settled once per dispatch.
#[test]
fn a_gmp_recipe_pays_the_bases_own_gmp() {
    use crate::product_config::{PolicyInputs, ProductConfigFile};
    use crate::reserve_recipe::GuaranteedPolicyPremium;
    use std::collections::HashMap;

    let lib = crate::test_fixtures::method_library();
    let registry = crate::test_fixtures::rate_table_registry();
    let characteristics = HashMap::from([
        ("Gender".to_string(), "M".to_string()),
        ("Risk_Class".to_string(), "NS".to_string()),
    ]);
    let mut config = ProductConfigFile::from_toml(
        &std::fs::read_to_string(
            crate::test_fixtures::products_dir().join("ulsg_reserve_demo.toml"),
        )
        .unwrap(),
    )
    .unwrap();
    config.hydrate_with_library(&lib).unwrap();
    let product = config
        .build_with_registry(
            PolicyInputs {
                issue_age: 45,
                face_amount: 250_000.0,
                target_premium: 4_800.0,
                db_option: None,
                premium_mode: None,
                characteristics: characteristics.clone(),
            },
            &registry,
        )
        .unwrap();
    assert!(
        product.nlg.as_ref().is_some_and(|n| n.enabled),
        "a guaranteed product"
    );
    let guar_coi = registry
        .resolve_with_characteristics("coi_ulsg_guar", &characteristics)
        .unwrap();
    let mortality = flat_mortality(0.002);
    let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
        .with_max_months(360)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_discount_rate(0.04)
        .with_coi_table(guar_coi);
    let engine = FlexibleProductEngine::new();
    let mut state = PolicyState::from_ul_product(&product, 4_800.0);
    state.policy_month = 25;
    state.attained_age_months = 45 * 12 + 24;
    state.engage_enhanced_nlg(product.nlg.as_ref());

    let mut gmp_recipe = lib.get("vm20_deterministic_reserve").unwrap().as_recipe();
    gmp_recipe.guaranteed_policy_premium = Some(GuaranteedPolicyPremium::Gmp);
    let mut planned_recipe = gmp_recipe.clone();
    planned_recipe.guaranteed_policy_premium = None;
    let mode = product.premium_mode;
    let base = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &gmp_recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        // The DR recipe's NPR floor needs a prescribed basis; the same
        // assumptions serve on both sides of the comparison.
        prescribed_assumptions: Some(&assumptions),
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 4_800.0,
        actual_premium_mode: mode,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };

    // The basis's own GMP, at the policy's mode.
    let own = crate::solve_to_maturity::solve_guaranteed_maturity_premium(
        &engine,
        &product,
        &assumptions,
        None,
        mode,
    )
    .unwrap();
    let settled = settle_policy_gmp(&base).unwrap();
    assert_eq!(settled, Some((own.gmp_modal, mode)));

    // A cached GMP wins; a keep-in-force recipe settles none.
    let cached = AtIssueSolve {
        alpha_beta: None,
        commutation: None,
        segment_solves: None,
        gmp: Some(GmpSolveResult {
            gmp_modal: 123.45,
            ..own.clone()
        }),
        gmf_track: None,
        npr: None,
        alt_min: None,
    };
    assert_eq!(
        settle_policy_gmp(&DispatcherInputs {
            precomputed_solve: Some(&cached),
            ..base
        })
        .unwrap(),
        Some((123.45, own.premium_mode))
    );
    let mut kif = gmp_recipe.clone();
    kif.guaranteed_policy_premium = Some(GuaranteedPolicyPremium::KeepInForce);
    assert_eq!(
        settle_policy_gmp(&DispatcherInputs {
            recipe: &kif,
            ..base
        })
        .unwrap(),
        None
    );

    // The ALM caches it per policy shape: a GMP-only solve, equal to
    // the fresh one, since the recipe has no at-issue solve of its own.
    let valuation = crate::inner_loop::InnerLoopValuation {
        basis_name: "vm20_dr".to_string(),
        assumptions: assumptions.clone(),
        reserve_fn: std::sync::Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
        premium_per_payment: None,
        floor_at_zero: false,
        recipe: Some(gmp_recipe.clone()),
        prescribed_assumptions: None,
        alt_min_assumptions: None,
        scenario_registry: None,
    };
    let cached_gmp = engine
        .build_at_issue_solve(
            &product,
            &valuation,
            400.0,
            12 / mode,
            product.face_amount,
            None,
        )
        .expect("a gmp recipe caches the policy's GMP");
    assert!(cached_gmp.alpha_beta.is_none() && cached_gmp.commutation.is_none());
    assert_eq!(
        cached_gmp
            .gmp
            .as_ref()
            .map(|g| (g.gmp_modal.to_bits(), g.premium_mode)),
        Some((own.gmp_modal.to_bits(), mode))
    );

    // End to end: the gmp DR equals a planned-premium DR whose planned
    // premium IS that GMP at that mode, so the path pays exactly it.
    let with_gmp = compute_reserve_breakdown(&base).unwrap();
    let at_gmp = compute_reserve_breakdown(&DispatcherInputs {
        recipe: &planned_recipe,
        gross_annual_premium: own.gmp_modal * mode as f64,
        ..base
    })
    .unwrap();
    let planned = compute_reserve_breakdown(&DispatcherInputs {
        recipe: &planned_recipe,
        ..base
    })
    .unwrap();
    // The pre-floor prospective reserve: a binding floor would make the
    // final values agree without saying anything about the premium.
    assert_eq!(
        with_gmp.prospective_reserve.to_bits(),
        at_gmp.prospective_reserve.to_bits()
    );
    assert_ne!(
        with_gmp.prospective_reserve, planned.prospective_reserve,
        "the GMP is not the planned 4,800"
    );
}

// ── WS-7 (#300 Stage 1B): MultiTenorRollover, NGE Crediting, Vm20Treasury105, Statutory SERT ──

fn ws7_make_curve_scenario(
    scenario_index: u32,
    months: u32,
    mut curve_for_month: impl FnMut(u32) -> (f64, Vec<(u32, f64)>),
) -> actuarial_math::scenario::GeneratedScenario {
    use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};
    GeneratedScenario {
        scenario_index,
        months: (0..months)
            .map(|m| {
                let (rf, yc) = curve_for_month(m);
                GeneratedMonth {
                    month: m,
                    risk_free_rate: rf,
                    credit_spread: 0.01,
                    yield_curve: yc,
                    equity_return: None,
                    asset_class_returns: None,
                    factor_values: [0.0; 3],
                    derived: Vec::new(),
                }
            })
            .collect(),
    }
}

#[test]
fn ws7_multi_tenor_rollover_dr_moves_on_belly_and_long_shocks_while_short_rollover_is_invariant() {
    use crate::naer::{NaerConfig, ReinvestmentStrategy, TenorWeight};
    use crate::product_config::InnerLoopBasis;
    use crate::reserve_recipe::{
        AggregationSpec, FloorKind, FloorsSpec, ProjectionAnchor, ProjectionPathSpec,
        ProjectionsSpec, ValuationPremiumSpec,
    };
    use crate::scenario_registry::ScenarioRegistry;
    use crate::types::DeathBenefitOption;

    let mort = flat_mortality(0.012);
    let assumptions = FlexibleAssumptions::new(&mort, 0.03)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_max_months(120);
    let product = UniversalLifeProduct::new("WS7_MULTITENOR", 45, 250_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 80_000.0);

    let base_scen = ws7_make_curve_scenario(0, 120, |_| {
        (0.03, vec![(12, 0.03), (84, 0.035), (240, 0.04)])
    });
    // Belly (7Y=84m) and long (20Y=240m) shocked +250 bps; short rate (1Y=12m & rf) unchanged!
    let belly_long_shock = ws7_make_curve_scenario(0, 120, |_| {
        (0.03, vec![(12, 0.03), (84, 0.060), (240, 0.065)])
    });

    let mut reg_base = ScenarioRegistry::new();
    reg_base.register("scenario_12", base_scen).unwrap();
    let mut reg_shock = ScenarioRegistry::new();
    reg_shock.register("scenario_12", belly_long_shock).unwrap();

    let mk_recipe = |strategy: ReinvestmentStrategy| ReserveRecipe {
        projection_basis: InnerLoopBasis::Guaranteed,
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: Some("scenario_12".into()),
                scenario_set: None,
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(NaerConfig {
                gross_yield: 0.04,
                default_charge: 0.001,
                expense_charge: 0.001,
                reinvestment_strategy: strategy,
            }),
        },
        floors: FloorsSpec {
            stack: vec![FloorKind::Zero],
        },
        aggregation: AggregationSpec::Single,
        ..Default::default()
    };

    let short_recipe = mk_recipe(ReinvestmentStrategy::PortfolioRollover {
        spread_over_treasury: 0.01,
    });
    let multi_recipe = mk_recipe(ReinvestmentStrategy::MultiTenorRollover {
        weights: vec![
            TenorWeight {
                tenor_months: 84,
                weight: 0.5,
                spread_bps: 100.0,
            },
            TenorWeight {
                tenor_months: 240,
                weight: 0.5,
                spread_bps: 130.0,
            },
        ],
        horizon_months: 24,
    });

    let eval = |recipe: &ReserveRecipe, reg: &ScenarioRegistry| {
        let mut inp = dispatcher_inputs(recipe, &engine, &product, &assumptions, None, &state, 0.0);
        inp.horizon_months = 120;
        inp.scenario_registry = Some(reg);
        compute_reserve_breakdown(&inp).unwrap().prospective_reserve
    };

    let short_base = eval(&short_recipe, &reg_base);
    let short_shock = eval(&short_recipe, &reg_shock);
    assert!(
        (short_base - short_shock).abs() < 1e-12,
        "PortfolioRollover reads only short rate, so 7Y/20Y shocks must not move it: {short_base} vs {short_shock}"
    );

    let multi_base = eval(&multi_recipe, &reg_base);
    let multi_shock = eval(&multi_recipe, &reg_shock);
    assert!(
        multi_shock < multi_base - 50.0,
        "Higher 7Y/20Y yields must raise MultiTenorRollover NAER and materially reduce PV: base={multi_base}, shock={multi_shock}"
    );
}

#[test]
fn ws7_negative_naer_unfloored_increases_prospective_reserve() {
    use crate::naer::{NaerConfig, ReinvestmentStrategy, TenorWeight};
    use crate::product_config::InnerLoopBasis;
    use crate::reserve_recipe::{
        AggregationSpec, ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec,
        ValuationPremiumSpec,
    };
    use crate::scenario_registry::ScenarioRegistry;
    use crate::types::DeathBenefitOption;

    let mort = flat_mortality(0.01);
    let assumptions = FlexibleAssumptions::new(&mort, 0.02)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_max_months(60);
    let product = UniversalLifeProduct::new("WS7_NEG_NAER", 50, 200_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 5_000.0);

    // Scenario with negative Treasury curve (-1.5% across tenors) -> negative NAER.
    let neg_scen = ws7_make_curve_scenario(0, 60, |_| {
        (-0.015, vec![(12, -0.015), (84, -0.015), (240, -0.015)])
    });
    let zero_scen =
        ws7_make_curve_scenario(0, 60, |_| (0.0, vec![(12, 0.0), (84, 0.0), (240, 0.0)]));
    let mut reg_neg = ScenarioRegistry::new();
    reg_neg.register("scen", neg_scen).unwrap();
    let mut reg_zero = ScenarioRegistry::new();
    reg_zero.register("scen", zero_scen).unwrap();

    let mk_recipe = |gross: f64| ReserveRecipe {
        projection_basis: InnerLoopBasis::Guaranteed,
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: Some("scen".into()),
                scenario_set: None,
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(NaerConfig {
                gross_yield: gross,
                default_charge: 0.002,
                expense_charge: 0.002,
                reinvestment_strategy: ReinvestmentStrategy::MultiTenorRollover {
                    weights: vec![TenorWeight {
                        tenor_months: 84,
                        weight: 1.0,
                        spread_bps: 0.0,
                    }],
                    horizon_months: 12,
                },
            }),
        },
        aggregation: AggregationSpec::Single,
        ..Default::default()
    };

    let r_neg = mk_recipe(-0.01);
    let r_zero = ReserveRecipe {
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(crate::naer::NaerConfig {
                gross_yield: 0.0,
                default_charge: 0.0,
                expense_charge: 0.0,
                reinvestment_strategy: ReinvestmentStrategy::Constant,
            }),
        },
        ..r_neg.clone()
    };

    let mut inp_neg = dispatcher_inputs(&r_neg, &engine, &product, &assumptions, None, &state, 0.0);
    inp_neg.horizon_months = 60;
    inp_neg.scenario_registry = Some(&reg_neg);
    let pv_neg = compute_reserve_breakdown(&inp_neg)
        .unwrap()
        .prospective_reserve;

    let mut inp_zero =
        dispatcher_inputs(&r_zero, &engine, &product, &assumptions, None, &state, 0.0);
    inp_zero.horizon_months = 60;
    inp_zero.scenario_registry = Some(&reg_zero);
    let pv_zero = compute_reserve_breakdown(&inp_zero)
        .unwrap()
        .prospective_reserve;

    assert!(
        pv_neg > pv_zero + 10.0,
        "Unfloored negative NAER must yield discount factors > 1 and increase PV: pv_neg={pv_neg}, pv_zero={pv_zero}"
    );
}

#[test]
fn ws7_nge_crediting_full_horizon_with_lag_and_guaranteed_floor() {
    use crate::naer::{NaerConfig, ReinvestmentStrategy, TenorWeight};
    use crate::product_config::InnerLoopBasis;
    use crate::reserve_recipe::{
        AggregationSpec, NgeCreditingConfig, ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec,
        ValuationPremiumSpec,
    };
    use crate::scenario_registry::ScenarioRegistry;
    use crate::types::DeathBenefitOption;

    let mort = flat_mortality(0.008);
    let assumptions = FlexibleAssumptions::new(&mort, 0.02).with_max_months(60);
    // Option B UL (`DB = Face + AV`) with 3% annual guaranteed minimum rate so
    // dynamic NGE crediting grows AV faster as Scenario 12 grades up, directly
    // increasing Option B death benefits and DR relative to flat month-0 crediting!
    let product = UniversalLifeProduct::new("WS7_NGE", 40, 250_000.0, 2_400.0)
        .with_db_option(DeathBenefitOption::IncreasingB)
        .with_guaranteed_rate(0.03);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 50_000.0);

    // Scenario 12 starts at 1.5% (below g_min=3% after 1.5% spread!) and grades
    // sharply up to 8.5% over 36 months.
    let graded_s12 = ws7_make_curve_scenario(0, 60, |m| {
        let frac = (m as f64 / 36.0).min(1.0);
        let y = 0.015 + frac * 0.070;
        (y, vec![(12, y), (84, y), (240, y)])
    });
    let mut reg = ScenarioRegistry::new();
    reg.register("scenario_12", graded_s12.clone()).unwrap();

    let recipe_nge = ReserveRecipe {
        projection_basis: InnerLoopBasis::Current,
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: Some("scenario_12".into()),
                scenario_set: None,
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(NaerConfig {
                gross_yield: 0.02,
                default_charge: 0.001,
                expense_charge: 0.001,
                reinvestment_strategy: ReinvestmentStrategy::MultiTenorRollover {
                    weights: vec![TenorWeight {
                        tenor_months: 84,
                        weight: 1.0,
                        spread_bps: 50.0,
                    }],
                    horizon_months: 12,
                },
            }),
        },
        nge_crediting: Some(NgeCreditingConfig {
            target_spread: 0.015,
            lag_months: 3,
        }),
        aggregation: AggregationSpec::Single,
        ..Default::default()
    };

    // Direct verification of `bind_scenario_to_assumptions`:
    let bound = bind_scenario_to_assumptions(
        &assumptions,
        &graded_s12,
        Some(&recipe_nge),
        &product,
        1,
        60,
    )
    .unwrap();
    let series = bound
        .credited_rate_series
        .as_ref()
        .expect("nge_crediting must populate credited_rate_series");
    // Early months: NAER (~1.8%) - 1.5% spread = 0.3% < 3.0% g_min -> floored at g_min!
    assert!(
        (series[1] - product.guaranteed_rate_monthly).abs() < 1e-12,
        "Month 1 must floor at product.guaranteed_rate_monthly"
    );
    // Lag check: t=0,1,2,3 all read lagged_m = 0 -> identical before g_min floor lifts,
    // and at t=40 (well past grade), NAER (~8.8%) - 1.5% = ~7.3% > 3.0% g_min!
    let late_monthly = series[41];
    assert!(
        late_monthly > (1.0_f64 + 0.065).powf(1.0 / 12.0) - 1.0,
        "Late month credited rate must reflect graded-up NAER minus spread: {late_monthly}"
    );
    // Verify 3-month lag shifts the rising glidepath: at t=24, lagged_m=21 < unlagged m=24.
    let mut recipe_no_lag = recipe_nge.clone();
    recipe_no_lag.nge_crediting = Some(NgeCreditingConfig {
        target_spread: 0.015,
        lag_months: 0,
    });
    let bound_no_lag = bind_scenario_to_assumptions(
        &assumptions,
        &graded_s12,
        Some(&recipe_no_lag),
        &product,
        1,
        60,
    )
    .unwrap();
    assert!(
        series[25] < bound_no_lag.credited_rate_series.as_ref().unwrap()[25],
        "3-month lag on rising curve must credit strictly less at t=24 than 0-month lag"
    );

    // End-to-end DR comparison: dynamic NGE crediting vs flat month-0 proxy (`nge_crediting = None`).
    let mut recipe_flat = recipe_nge.clone();
    recipe_flat.nge_crediting = None;

    let mut inp_nge = dispatcher_inputs(
        &recipe_nge,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        2_400.0,
    );
    inp_nge.horizon_months = 60;
    inp_nge.scenario_registry = Some(&reg);
    let dr_nge = compute_reserve_breakdown(&inp_nge)
        .unwrap()
        .prospective_reserve;

    let mut inp_flat = dispatcher_inputs(
        &recipe_flat,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        2_400.0,
    );
    inp_flat.horizon_months = 60;
    inp_flat.scenario_registry = Some(&reg);
    let dr_flat = compute_reserve_breakdown(&inp_flat)
        .unwrap()
        .prospective_reserve;

    assert!(
        dr_nge > dr_flat + 25.0,
        "Higher dynamic NGE crediting on Option B UL grows AV faster, increasing DB (Face + AV) and DR vs flat month-0 proxy: dr_nge={dr_nge}, dr_flat={dr_flat}"
    );
}

#[test]
fn ws7_sr_discount_vm20_treasury_105_applies_only_to_sr_not_dr_or_sert_adr() {
    use crate::naer::{NaerConfig, ReinvestmentStrategy, TenorWeight};
    use crate::product_config::InnerLoopBasis;
    use crate::reserve_recipe::{
        AggregationSpec, ExclusionTest, FloorKind, FloorsSpec, ProjectionAnchor,
        ProjectionPathSpec, ProjectionsSpec, ReportedReserveRule, ReserveComponent, SrDiscountRule,
        StochasticExclusionSpec, ValuationPremiumSpec,
    };
    use crate::scenario_registry::ScenarioRegistry;
    use crate::types::DeathBenefitOption;

    let mort = flat_mortality(0.012);
    let assumptions = FlexibleAssumptions::new(&mort, 0.03)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_max_months(48);
    let product = UniversalLifeProduct::new("WS7_UST105", 50, 200_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 5_000.0);

    // Scenarios have 1Y UST = 3.0% (so 1.05 * 1Y UST = 3.15%), whereas 20Y UST + 250 bps
    // gives NAER ~ 7.5%! So SR discounted at 1.05 * 1Y UST must be MUCH higher than SR
    // discounted at NAER, while DR and SERT ADR must stay identical!
    let mut reg = ScenarioRegistry::new();
    reg.register(
        "scenario_12",
        ws7_make_curve_scenario(0, 48, |_| (0.03, vec![(12, 0.03), (240, 0.052)])),
    )
    .unwrap();
    let scens: Vec<_> = (0..4)
        .map(|i| {
            let shift = if i == 3 { 0.04 } else { 0.0 };
            ws7_make_curve_scenario(i, 48, move |_| {
                (0.03 - shift, vec![(12, 0.03 - shift), (240, 0.052 - shift)])
            })
        })
        .collect();
    reg.register_generated_set("sr_set", scens).unwrap();

    let mk_recipe = |sr_discount: SrDiscountRule| ReserveRecipe {
        projection_basis: InnerLoopBasis::Guaranteed,
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: Some("sr_set".into()),
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(NaerConfig {
                gross_yield: 0.075,
                default_charge: 0.001,
                expense_charge: 0.001,
                reinvestment_strategy: ReinvestmentStrategy::MultiTenorRollover {
                    weights: vec![TenorWeight {
                        tenor_months: 240,
                        weight: 1.0,
                        spread_bps: 250.0,
                    }],
                    horizon_months: 12,
                },
            }),
        },
        floors: FloorsSpec {
            stack: vec![FloorKind::Zero],
        },
        aggregation: AggregationSpec::Cte { level: 0.5 },
        // Force SERT Fail (threshold = 0.0001) so both SERT ADR AND SR + DR in MaxOf run!
        stochastic_exclusion: StochasticExclusionSpec::Test {
            test: ExclusionTest::Ratio {
                threshold: 0.0001,
                baseline_set: "sr_set".into(),
                deterministic_scenario: "scenario_12".into(),
                baseline_scenario: Some("sr_set_001".into()),
                sert_assumption_set: None,
                on_missing_published_set: Default::default(),
            },
        },
        reported_reserve_rule: ReportedReserveRule::MaxOf {
            components: vec![ReserveComponent::Dr, ReserveComponent::Sr],
        },
        sr_discount,
        ..Default::default()
    };

    let r_naer = mk_recipe(SrDiscountRule::RecipeValuationPremium);
    let r_ust105 = mk_recipe(SrDiscountRule::Vm20Treasury105);

    let eval = |r: &ReserveRecipe| {
        let mut inp = dispatcher_inputs(r, &engine, &product, &assumptions, None, &state, 0.0);
        inp.horizon_months = 48;
        inp.scenario_registry = Some(&reg);
        compute_reserve_breakdown(&inp).unwrap()
    };

    let bd_naer = eval(&r_naer);
    let bd_ust = eval(&r_ust105);

    let comps_naer = bd_naer.reported_reserve_components.as_ref().unwrap();
    let comps_ust = bd_ust.reported_reserve_components.as_ref().unwrap();

    // 1. DR must NOT change when sr_discount = Vm20Treasury105!
    assert!(
        (comps_naer[&ReserveComponent::Dr] - comps_ust[&ReserveComponent::Dr]).abs() < 1e-10,
        "DR must always discount at NAER, never 1.05 * 1Y Treasury"
    );
    // 2. SERT ADR (`a`, `b`, `c`) must NOT change when sr_discount = Vm20Treasury105!
    let m_naer = bd_naer.sert_metadata.as_ref().unwrap();
    let m_ust = bd_ust.sert_metadata.as_ref().unwrap();
    assert!((m_naer.baseline_adr - m_ust.baseline_adr).abs() < 1e-10);
    assert!((m_naer.worst_other_adr - m_ust.worst_other_adr).abs() < 1e-10);
    assert!((m_naer.pv_benefits_denom - m_ust.pv_benefits_denom).abs() < 1e-10);

    // 3. SR under 1.05 * 1Y Treasury (~3.15%) must be strictly higher than SR under NAER (~7.5%)!
    assert!(
        comps_ust[&ReserveComponent::Sr] > comps_naer[&ReserveComponent::Sr] + 100.0,
        "Vm20Treasury105 (~3.15%) must produce a higher SR than NAER (~7.5%): ust={}, naer={}",
        comps_ust[&ReserveComponent::Sr],
        comps_naer[&ReserveComponent::Sr]
    );
}

#[test]
fn ws7_statutory_sert_scenario9_formula_benefits_only_denom_and_audit_metadata() {
    use crate::assumption_bundle::{Frequency, InflationConfig, InflationMode};
    use crate::assumptions::resolved::ResolvedExpenses;
    use crate::breakdown::SrStatus;
    use crate::expense_category::{DurationRow, ExpenseCategory};
    use crate::naer::{NaerConfig, ReinvestmentStrategy};
    use crate::product_config::InnerLoopBasis;
    use crate::reserve_recipe::{
        AggregationSpec, ExclusionTest, FloorKind, FloorsSpec, ProjectionAnchor,
        ProjectionPathSpec, ProjectionsSpec, StochasticExclusionSpec, ValuationPremiumSpec,
    };
    use crate::scenario_registry::ScenarioRegistry;
    use crate::types::DeathBenefitOption;
    use actuarial_math::scenario::prescribed_vm20::SertSetSource;

    let mort = flat_mortality(0.01);
    // Attach non-zero maintenance expenses ($50/mo per policy) so
    // `prospective_reserve` includes `pv_expenses`, allowing us to prove `c`
    // equals `pv_benefits` ONLY (excluding `pv_expenses`) AND `a`/`b` are
    // UNFLOORED signed `prospective_reserve` even when negative!
    let expenses = ResolvedExpenses::new(
        "ws7_maint".into(),
        InflationConfig {
            mode: InflationMode::Flat,
            base_date: None,
            rate: Some(0.0),
            vector: None,
            vector_frequency: Frequency::default(),
            scenario_index: None,
            real_rate: None,
            margin: None,
            rationale: String::new(),
        },
        vec![ExpenseCategory {
            name: "maintenance".into(),
            deferrable: false,
            durations: vec![DurationRow {
                from: 1,
                per_policy: 600.0,
                ..Default::default()
            }],
            ..Default::default()
        }],
    );
    let mut assumptions = FlexibleAssumptions::new(&mort, 0.03)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_max_months(36);
    assumptions.expenses = Some(&expenses);

    let product = UniversalLifeProduct::new("WS7_SERT9", 40, 100_000.0, 6_000.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 5_000.0);

    let mut reg = ScenarioRegistry::new();
    reg.register(
        "scenario_12",
        ws7_make_curve_scenario(0, 36, |_| (0.035, vec![(12, 0.035), (84, 0.035)])),
    )
    .unwrap();

    // 16 scenarios `vm20_set_16_001..016`: Scenario 9 (`idx = 8`) is baseline (4.0%),
    // Scenario 3 (`idx = 2`) has lower rate (3.6% -> slightly higher ADR), others 4.2%.
    // High gross premium ($6,000/yr) makes unfloored `prospective_reserve < 0` while
    // `FloorKind::Zero` makes `floored_reserve == 0`, proving `a` and `b` use signed
    // unfloored `prospective_reserve` rather than floored `nsl`!
    let set16: Vec<_> = (0..16)
        .map(|i| {
            let r = if i == 8 {
                0.040
            } else if i == 2 {
                0.038
            } else {
                0.042
            };
            ws7_make_curve_scenario(i, 36, move |_| (r, vec![(12, r), (84, r)]))
        })
        .collect();
    reg.register_generated_set("vm20_set_16", set16).unwrap();
    reg.register_sert_source(
        "vm20_set_16",
        SertSetSource::Published {
            as_of_date: "2026-01-01".into(),
        },
    );

    let recipe = ReserveRecipe {
        projection_basis: InnerLoopBasis::Guaranteed,
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: Some("vm20_set_16".into()),
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(NaerConfig {
                gross_yield: 0.04,
                default_charge: 0.001,
                expense_charge: 0.001,
                reinvestment_strategy: ReinvestmentStrategy::PortfolioRollover {
                    spread_over_treasury: 0.005,
                },
            }),
        },
        floors: FloorsSpec {
            stack: vec![FloorKind::Zero],
        },
        aggregation: AggregationSpec::Cte { level: 0.7 },
        stochastic_exclusion: StochasticExclusionSpec::Test {
            test: ExclusionTest::Ratio {
                threshold: 0.06,
                baseline_set: "vm20_set_16".into(),
                deterministic_scenario: "scenario_12".into(),
                baseline_scenario: Some("vm20_set_16_009".into()),
                sert_assumption_set: None,
                on_missing_published_set: Default::default(),
            },
        },
        ..Default::default()
    };

    let mut inp = dispatcher_inputs(
        &recipe,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        6_000.0,
    );
    inp.horizon_months = 36;
    inp.scenario_registry = Some(&reg);
    inp.valuation_date = Some("2026-03-31");

    let bd = compute_reserve_breakdown(&inp).unwrap();
    assert_matches!(bd.sr_status, Some(SrStatus::SkippedTestPassed { .. }));
    let meta = bd
        .sert_metadata
        .as_ref()
        .expect("sert_metadata must be stamped");

    // Signed unfloored ADRs must be negative (due to $6,000/yr premium > claims+expenses),
    // proving `a` and `b` did NOT read the Zero-floored `nsl == 0.0`!
    assert!(
        meta.baseline_adr < -1_000.0 && meta.worst_other_adr < -1_000.0,
        "SERT a and b must be signed unfloored prospective_reserve: a={}, b={}",
        meta.baseline_adr,
        meta.worst_other_adr
    );
    assert!(
        meta.worst_other_adr > meta.baseline_adr,
        "Scenario 3 (lower discount rate) has a less-negative ADR than Scenario 9: a={}, b={}",
        meta.baseline_adr,
        meta.worst_other_adr
    );

    // Evaluate Scenario 9 standalone WITH and WITHOUT expenses to prove:
    // 1. Expenses enter `prospective_reserve` (`a` and `b`) by > $1,500 ($50/mo * 36m),
    // 2. Denominator `c` equals Scenario 9 `pv_benefits` ONLY (excluding `pv_expenses`!).
    let mut s9_recipe = recipe.clone();
    s9_recipe.aggregation = AggregationSpec::Single;
    s9_recipe.stochastic_exclusion = StochasticExclusionSpec::Never;
    bind_dr_to_single_scenario(&mut s9_recipe.projections, "vm20_set_16_009");
    let mut s9_inp = inp;
    s9_inp.recipe = &s9_recipe;
    let s9_bd = compute_reserve_breakdown(&s9_inp).unwrap();

    let assumptions_no_exp = FlexibleAssumptions::new(&mort, 0.03)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_max_months(36);
    let mut s9_no_exp_inp = s9_inp;
    s9_no_exp_inp.assumptions = &assumptions_no_exp;
    let s9_no_exp_bd = compute_reserve_breakdown(&s9_no_exp_inp).unwrap();

    let s9_pv_exp = s9_bd.prospective_reserve - s9_no_exp_bd.prospective_reserve;
    assert!(
        s9_pv_exp > 1_500.0,
        "test fixture must book positive PV expenses in ADR: {s9_pv_exp}"
    );
    assert!(
        (s9_bd.pv_benefits.unwrap() - s9_no_exp_bd.pv_benefits.unwrap()).abs() < 1e-12,
        "pv_benefits must be invariant to maintenance expenses"
    );
    assert!(
        (meta.pv_benefits_denom - s9_bd.pv_benefits.unwrap()).abs() < 1e-10,
        "Denominator c must equal Scenario 9 pv_benefits (excluding expenses)"
    );
    let expected_ratio = (meta.worst_other_adr - meta.baseline_adr) / meta.pv_benefits_denom;
    assert!((meta.ratio - expected_ratio).abs() < 1e-12);
    assert_eq!(meta.test_valuation_date.as_deref(), Some("2026-03-31"));
    assert_eq!(meta.sert_as_of_date.as_deref(), Some("2026-01-01"));
    assert_eq!(
        meta.sert_source,
        Some(SertSetSource::Published {
            as_of_date: "2026-01-01".into()
        })
    );
}

#[test]
fn ws7_sert_assumption_set_override_and_missing_published_set_policy() {
    use crate::naer::{NaerConfig, ReinvestmentStrategy};
    use crate::product_config::InnerLoopBasis;
    use crate::reserve_recipe::{
        AggregationSpec, ExclusionTest, MissingSertPolicy, ProjectionAnchor, ProjectionPathSpec,
        ProjectionsSpec, StochasticExclusionSpec, ValuationPremiumSpec,
    };
    use crate::scenario_registry::ScenarioRegistry;
    use crate::types::DeathBenefitOption;
    use actuarial_math::scenario::prescribed_vm20::SertSetSource;
    use std::collections::HashMap;

    let mort_prudent = flat_mortality(0.015);
    let mort_anticipated = flat_mortality(0.006);
    let prudent = FlexibleAssumptions::new(&mort_prudent, 0.03)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_max_months(36);
    let anticipated = FlexibleAssumptions::new(&mort_anticipated, 0.03)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_max_months(36);

    let mut named = HashMap::new();
    named.insert("anticipated_no_pad".to_string(), anticipated);

    let product = UniversalLifeProduct::new("WS7_SERT_SET", 45, 200_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 50_000.0);

    let mut reg = ScenarioRegistry::new();
    reg.register(
        "scenario_12",
        ws7_make_curve_scenario(0, 36, |_| (0.04, vec![(12, 0.04)])),
    )
    .unwrap();
    let scens: Vec<_> = (0..4)
        .map(|i| {
            let r = if i == 0 { 0.04 } else { 0.039 };
            ws7_make_curve_scenario(i, 36, move |_| (r, vec![(12, r)]))
        })
        .collect();
    reg.register_generated_set("sert_4", scens).unwrap();
    reg.register_sert_source("sert_4", SertSetSource::Generated);

    let mk_recipe = |sert_set: Option<&str>, missing_policy: MissingSertPolicy| ReserveRecipe {
        projection_basis: InnerLoopBasis::Guaranteed,
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: Some("sert_4".into()),
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(NaerConfig {
                gross_yield: 0.04,
                default_charge: 0.001,
                expense_charge: 0.001,
                reinvestment_strategy: ReinvestmentStrategy::PortfolioRollover {
                    spread_over_treasury: 0.0,
                },
            }),
        },
        aggregation: AggregationSpec::Cte { level: 0.5 },
        stochastic_exclusion: StochasticExclusionSpec::Test {
            test: ExclusionTest::Ratio {
                threshold: 0.06,
                baseline_set: "sert_4".into(),
                deterministic_scenario: "scenario_12".into(),
                baseline_scenario: Some("sert_4_001".into()),
                sert_assumption_set: sert_set.map(str::to_owned),
                on_missing_published_set: missing_policy,
            },
        },
        ..Default::default()
    };

    let r_prudent_sert = mk_recipe(None, MissingSertPolicy::Generate);
    let r_antic_sert = mk_recipe(Some("anticipated_no_pad"), MissingSertPolicy::Generate);

    let mut inp_p = dispatcher_inputs(
        &r_prudent_sert,
        &engine,
        &product,
        &prudent,
        None,
        &state,
        0.0,
    );
    inp_p.horizon_months = 36;
    inp_p.scenario_registry = Some(&reg);
    inp_p.named_assumptions = Some(&named);
    let bd_p = compute_reserve_breakdown(&inp_p).unwrap();

    let mut inp_a = inp_p;
    inp_a.recipe = &r_antic_sert;
    let bd_a = compute_reserve_breakdown(&inp_a).unwrap();

    // SERT denominator `c` under `anticipated_no_pad` (~0.6% q) must be much smaller
    // than under `prudent` (~1.5% q), while the reported DR (`nsl` on `scenario_12`)
    // still uses `prudent` on BOTH!
    assert!(
        bd_a.sert_metadata.as_ref().unwrap().pv_benefits_denom
            < bd_p.sert_metadata.as_ref().unwrap().pv_benefits_denom * 0.6,
        "sert_assumption_set must drive SERT projection without altering prudent DR"
    );
    assert!((bd_a.nsl - bd_p.nsl).abs() < 1e-10);

    // `on_missing_published_set = Error` must reject `SertSetSource::Generated`.
    let r_strict = mk_recipe(None, MissingSertPolicy::Error);
    let mut inp_err = inp_p;
    inp_err.recipe = &r_strict;
    let err = compute_reserve_breakdown(&inp_err).unwrap_err().to_string();
    assert!(err.contains("on_missing_published_set"), "{err}");
}

#[test]
fn ws7_standalone_sert_fail_reuses_scenario_breakdowns_and_anchored_registry_lookup() {
    use crate::breakdown::SrStatus;
    use crate::naer::{NaerConfig, ReinvestmentStrategy};
    use crate::product_config::InnerLoopBasis;
    use crate::reserve_recipe::{
        AggregationSpec, ExclusionTest, ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec,
        StochasticExclusionSpec, ValuationPremiumSpec,
    };
    use crate::scenario_registry::ScenarioRegistry;
    use crate::types::DeathBenefitOption;

    let mort = flat_mortality(0.01);
    let assumptions = FlexibleAssumptions::new(&mort, 0.03)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_max_months(36);
    let product = UniversalLifeProduct::new("WS7_REUSE_ANCHOR", 45, 200_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let state = PolicyState::from_ul_product(&product, 50_000.0);

    let mut reg = ScenarioRegistry::new();
    reg.register(
        "scenario_12",
        ws7_make_curve_scenario(0, 36, |_| (0.04, vec![(12, 0.04)])),
    )
    .unwrap();
    // Also register `scenario_120` and `cir_1000` with poisoned 90% discount rates
    // so any unanchored `starts_with("cir_100")` bug would corrupt the result!
    reg.register(
        "scenario_120",
        ws7_make_curve_scenario(99, 36, |_| (0.90, vec![(12, 0.90)])),
    )
    .unwrap();
    reg.register_generated_set(
        "cir_100",
        (0..3)
            .map(|i| {
                let r = if i == 2 { 0.005 } else { 0.05 };
                ws7_make_curve_scenario(i, 36, move |_| (r, vec![(12, r)]))
            })
            .collect(),
    )
    .unwrap();
    reg.register_generated_set(
        "cir_1000",
        (0..4)
            .map(|i| ws7_make_curve_scenario(i, 36, |_| (0.90, vec![(12, 0.90)])))
            .collect(),
    )
    .unwrap();

    let recipe_sert_fail = ReserveRecipe {
        projection_basis: InnerLoopBasis::Guaranteed,
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: Some("cir_100".into()),
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(NaerConfig {
                gross_yield: 0.05,
                default_charge: 0.001,
                expense_charge: 0.001,
                reinvestment_strategy: ReinvestmentStrategy::PortfolioRollover {
                    spread_over_treasury: 0.0,
                },
            }),
        },
        aggregation: AggregationSpec::Cte { level: 0.5 },
        stochastic_exclusion: StochasticExclusionSpec::Test {
            test: ExclusionTest::Ratio {
                threshold: 0.001,
                baseline_set: "cir_100".into(),
                deterministic_scenario: "scenario_12".into(),
                baseline_scenario: Some("cir_100_001".into()),
                sert_assumption_set: None,
                on_missing_published_set: Default::default(),
            },
        },
        ..Default::default()
    };

    let mut recipe_never = recipe_sert_fail.clone();
    recipe_never.stochastic_exclusion = StochasticExclusionSpec::Never;

    let mut inp_fail = dispatcher_inputs(
        &recipe_sert_fail,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        0.0,
    );
    inp_fail.horizon_months = 36;
    inp_fail.scenario_registry = Some(&reg);
    let bd_fail = compute_reserve_breakdown(&inp_fail).unwrap();

    let mut inp_never = inp_fail;
    inp_never.recipe = &recipe_never;
    let bd_never = compute_reserve_breakdown(&inp_never).unwrap();

    assert_eq!(bd_fail.sr_status, Some(SrStatus::Computed));
    assert!(bd_fail.sert_metadata.is_some());
    assert_eq!(
        bd_fail.scenario_breakdowns.as_ref().unwrap().len(),
        3,
        "cir_100 must match ONLY cir_100_001..003, never cir_1000_*"
    );
    assert!(
        (bd_fail.nsl - bd_never.nsl).abs() < 1e-12,
        "Reused scenario breakdowns on standalone SERT Fail must match Never SR exactly"
    );
}

#[test]
fn ws7_evaluate_group_sert_aggregates_across_policies_with_inforce_weights() {
    use crate::naer::{NaerConfig, ReinvestmentStrategy};
    use crate::product_config::InnerLoopBasis;
    use crate::reserve_recipe::{
        AggregationSpec, ExclusionTest, ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec,
        StochasticExclusionSpec, ValuationPremiumSpec,
    };
    use crate::scenario_registry::ScenarioRegistry;
    use crate::types::DeathBenefitOption;

    let mort = flat_mortality(0.01);
    let assumptions = FlexibleAssumptions::new(&mort, 0.03)
        .with_projection_basis(crate::ProjectionBasis::Guaranteed)
        .with_max_months(36);
    let product = UniversalLifeProduct::new("WS7_GRP", 45, 100_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();

    let mut s1 = PolicyState::from_ul_product(&product, 5_000.0);
    s1.inforce = 2.0;
    let mut s2 = PolicyState::from_ul_product(&product, 5_000.0);
    s2.inforce = 3.0;

    let mut reg = ScenarioRegistry::new();
    reg.register(
        "scenario_12",
        ws7_make_curve_scenario(0, 36, |_| (0.04, vec![(12, 0.04)])),
    )
    .unwrap();
    reg.register_generated_set(
        "grp_set",
        vec![
            ws7_make_curve_scenario(0, 36, |_| (0.04, vec![(12, 0.04)])),
            ws7_make_curve_scenario(1, 36, |_| (0.038, vec![(12, 0.038)])),
        ],
    )
    .unwrap();

    let recipe = ReserveRecipe {
        projection_basis: InnerLoopBasis::Guaranteed,
        projections: ProjectionsSpec::Named {
            paths: vec![ProjectionPathSpec {
                name: "reprojected".into(),
                anchor: ProjectionAnchor::AtValuation,
                assumption_set: None,
                scenario_id: None,
                scenario_set: Some("grp_set".into()),
                funding: Default::default(),
            }],
        },
        valuation_premium: ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(NaerConfig {
                gross_yield: 0.04,
                default_charge: 0.001,
                expense_charge: 0.001,
                reinvestment_strategy: ReinvestmentStrategy::PortfolioRollover {
                    spread_over_treasury: 0.0,
                },
            }),
        },
        aggregation: AggregationSpec::Cte { level: 0.5 },
        stochastic_exclusion: StochasticExclusionSpec::Test {
            test: ExclusionTest::Ratio {
                threshold: 0.06,
                baseline_set: "grp_set".into(),
                deterministic_scenario: "scenario_12".into(),
                baseline_scenario: Some("grp_set_001".into()),
                sert_assumption_set: None,
                on_missing_published_set: Default::default(),
            },
        },
        ..Default::default()
    };

    let single_pol = [GroupSertPolicy {
        product: &product,
        face_amount_override: None,
        assumptions: &assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: None,
        named_assumptions: None,
        state: &PolicyState::from_ul_product(&product, 5_000.0),
        gross_annual_premium: 0.0,
        actual_premium_mode: 1,
        horizon_months: 36,
        policy_gmp: None,
    }];
    let grp_pols = [
        GroupSertPolicy {
            state: &s1,
            ..single_pol[0]
        },
        GroupSertPolicy {
            state: &s2,
            ..single_pol[0]
        },
    ];

    let d_single =
        evaluate_group_sert(&recipe, &engine, &reg, &single_pol, Some("2026-01-01")).unwrap();
    let d_group =
        evaluate_group_sert(&recipe, &engine, &reg, &grp_pols, Some("2026-01-01")).unwrap();

    // Total inforce = 2.0 + 3.0 = 5.0 identical contracts -> group `a, b, c` are 5x single,
    // and the dimensionless SERT ratio `(b - a) / c` is identical!
    assert!(
        (d_group.metadata().baseline_adr - 5.0 * d_single.metadata().baseline_adr).abs() < 1e-9
    );
    assert!(
        (d_group.metadata().pv_benefits_denom - 5.0 * d_single.metadata().pv_benefits_denom).abs()
            < 1e-9
    );
    assert!((d_group.metadata().ratio - d_single.metadata().ratio).abs() < 1e-12);
}

#[test]
fn npr_only_solve_strips_base_assumption_solves_and_preserves_npr() {
    use crate::commutation::{CommutationPath, UnitCommutation};
    use crate::dispatch::{AtIssueSolve, npr_only_solve};
    use crate::npr::NprSolve;
    use crate::solve_to_maturity::GmpSolveResult;
    use crate::valuation_premium::AlphaBeta;
    use std::sync::Arc;

    assert!(npr_only_solve(None).is_none());

    let unit = Arc::new(UnitCommutation {
        l: vec![1.0],
        q_m: vec![0.0],
        discount: vec![1.0],
        cx: vec![0.0],
        ax: vec![0.0],
        annuity_wl: vec![1.0],
        annuity_19pay: vec![1.0],
    });
    let empty_comm = Arc::new(CommutationPath {
        issue_age: 40,
        n: 0,
        unit,
        guaranteed_db_at_issue: Vec::new(),
        maturity_value: 0.0,
        pv_db_suffix: vec![0.0],
    });
    let dummy_ab = AlphaBeta {
        alpha: 100.0,
        beta: 200.0,
        expense_allowance: 0.0,
    };
    let npr = NprSolve {
        alpha_beta: dummy_ab,
        commutation: Arc::clone(&empty_comm),
    };
    let full = AtIssueSolve {
        alpha_beta: Some(dummy_ab),
        commutation: Some(Arc::clone(&empty_comm)),
        segment_solves: None,
        gmp: Some(GmpSolveResult {
            gmp_modal: 100.0,
            gmp_annualized: 1_200.0,
            premium_mode: 12,
            iterations: 1,
            lower_bound: 99.0,
            final_residual: 0.0,
        }),
        gmf_track: Some(Arc::new(vec![1.0, 2.0])),
        npr: Some(npr.clone()),
        alt_min: None,
    };

    let sliced = npr_only_solve(Some(&full)).expect("npr should be preserved");
    assert!(sliced.npr.is_some());
    assert!(sliced.alpha_beta.is_none());
    assert!(sliced.commutation.is_none());
    assert!(sliced.gmp.is_none());
    assert!(sliced.gmf_track.is_none());
    assert!(sliced.alt_min.is_none());

    let without_npr = AtIssueSolve { npr: None, ..full };
    assert!(npr_only_solve(Some(&without_npr)).is_none());
}

/// Issue #480 Item 2: at non-issue valuation months (`v > 0`),
/// `UnitarySegmentedSelector` and `FloorKind::Unitary` must compute real
/// unitary and segmented reserves (not silently stub `0.0` / `Tied`), and
/// preserve `invariant_residual() < 1e-9`.
#[test]
fn phase8_non_issue_unitary_selector_and_floor_compute_real_reserves() {
    use crate::valuation_method::ValuationMethodLibrary;

    let lib =
        ValuationMethodLibrary::from_directory(std::path::Path::new("../data/valuation-methods"))
            .expect("workspace library must load");
    let recipe = lib
        .get("ag38_section_7_segmented")
        .expect("ag38_section_7_segmented must exist")
        .as_recipe();

    // Increasing mortality by policy year so whole-policy unitary reserve at v=24
    // is strictly positive and distinct from segment-2 reserve.
    let mort = {
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        let mut rates = Vec::new();
        for issue_age in 20..=85 {
            for policy_year in 1..=90 {
                let q = (0.001 + 0.0015 * (policy_year as f64)).min(0.5);
                let _ = issue_age;
                rates.push(q);
            }
        }
        let table = MortalityTable::new(rates, 20, 85, 90, 0);
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &table,
            &[],
        ))
    };
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(360);
    let alt_min_mort = flat_mortality(0.015);
    let alt_min_assumptions = FlexibleAssumptions::new(&alt_min_mort, 0.035).with_max_months(360);

    let product = UniversalLifeProduct::new("PHASE8_NON_ISSUE_S7", 35, 100_000.0, 2_000.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let engine = FlexibleProductEngine::new();
    let mut state = PolicyState::from_ul_product(&product, 2_000.0);
    state.policy_month = 25; // v = 24
    state.attained_age_months = 35 * 12 + 24;
    state.account_value = 3_000.0;

    let inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &assumptions,
        alt_min_assumptions: Some(&alt_min_assumptions),
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 2_000.0,
        horizon_months: 360,
        precomputed_solve: None,
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };
    let breakdown = compute_reserve_breakdown(&inputs)
        .expect("ag38_section_7_segmented must dispatch cleanly at v = 24");

    assert_eq!(breakdown.floor_values.len(), 4);
    let unitary_floor = breakdown.floor_values[3];
    assert!(
        unitary_floor > 100.0,
        "FloorKind::Unitary at v = 24 must be the real positive unitary reserve, not stub 0.0; got {unitary_floor}"
    );
    assert!(
        breakdown.crvm_reserve >= unitary_floor - 1e-9,
        "UnitarySegmentedSelector CRVM ({}) must be >= unitary ({unitary_floor})",
        breakdown.crvm_reserve
    );
    assert_ne!(
        breakdown.selector_choice,
        Some(crate::segmentation::SelectorChoice::Tied),
        "non-issue multi-segment selector must not fall back to at-issue 0/0 Tied"
    );
    assert!(
        breakdown.invariant_residual() < 1e-9,
        "invariant residual drifted: {}",
        breakdown.invariant_residual()
    );
}

/// Issue #480 Item 2: `FloorKind::ShadowAccountFunded` must read the per-contract
/// EOM account value at `valuation_month_index` (not pool-level `proj.path.first()`).
#[test]
fn phase8_non_issue_shadow_account_funded_reads_per_contract_at_valuation_month() {
    use crate::valuation_method::ValuationMethodLibrary;

    let lib =
        ValuationMethodLibrary::from_directory(std::path::Path::new("../data/valuation-methods"))
            .expect("workspace library must load");
    let recipe = lib
        .get("ag38_section_8d_model_reg")
        .expect("ag38_section_8d_model_reg must exist")
        .as_recipe();

    // Non-trivial mortality (0.05/yr) so `eom_inforce` is visibly < 1.0 by v = 24.
    let mort = flat_mortality(0.05);
    let coi = actuarial_math::common::rate_table::RateTableBuilder::new("SHADOW_COI")
        .add_dimension("Issue_Age", 35, 35)
        .add_dimension("Policy_Year", 1, 90)
        .build(vec![0.10; 90])
        .unwrap();
    let assumptions = FlexibleAssumptions::new(&mort, 0.04)
        .with_max_months(360)
        .with_coi_table(&coi);
    let alt_mort = flat_mortality(0.06);
    let alt_assumptions = FlexibleAssumptions::new(&alt_mort, 0.03)
        .with_max_months(360)
        .with_coi_table(&coi);

    let product = UniversalLifeProduct::new("PHASE8_SHADOW_FIX", 35, 100_000.0, 2_400.0);
    let engine = FlexibleProductEngine::new();

    let eval_at = |policy_month: u32| {
        let mut state = PolicyState::from_ul_product(&product, 2_400.0);
        state.policy_month = policy_month;
        state.attained_age_months = 35 * 12 + policy_month - 1;
        state.account_value = 5_000.0;
        let inputs = DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe: &recipe,
            engine: &engine,
            product: &product,
            assumptions: &assumptions,
            alt_min_assumptions: Some(&alt_assumptions),
            prescribed_assumptions: None,
            scenario_registry: None,
            state: &state,
            gross_annual_premium: 2_400.0,
            horizon_months: 360,
            precomputed_solve: None,
            policy_gmp: None,
            face_amount_override: None,
            actual_premium_mode: product.premium_mode,
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        };
        compute_reserve_breakdown(&inputs).expect("dispatch must succeed")
    };

    let b_m1 = eval_at(1); // v = 0 (month 1)
    let b_m24 = eval_at(25); // v = 24 (month 24)

    let f3_m1 = b_m1.floor_values[3];
    let f3_m24 = b_m24.floor_values[3];
    assert!(
        f3_m24 > f3_m1 + 100.0,
        "shadow floor at v = 24 ({f3_m24}) must advance past month-1 value ({f3_m1}) instead of reading path.first()"
    );

    // Independently check exact per-contract EOM AV at month 24 from `project_at_event_path`.
    let shadow_path = engine
        .project_at_event_path(&product, &assumptions, 2_400.0, 1, 360, None)
        .unwrap();
    let p24 = &shadow_path[23];
    assert!(
        p24.eom_inforce < 0.95,
        "fixture must have visible survivorship decrement by month 24 (got {})",
        p24.eom_inforce
    );
    let expected_per_contract = (p24.eom_account_value / p24.eom_inforce).max(0.0);
    assert!(
        (f3_m24 - expected_per_contract).abs() < 1e-9,
        "shadow floor must equal per-contract EOM AV at month 24: got {f3_m24}, expected {expected_per_contract} (pool was {})",
        p24.eom_account_value
    );
}

#[test]
fn emit_carry_path_propagates_reprojection_error() {
    use actuarial_math::common::rate_table::RateTableBuilder;

    // A model-regulation recipe has only an at-issue GMF projection (no
    // AtValuation path), so `emit_carry_path: true` triggers
    // `project_reprojected_path` for 12 months from the valuation state.
    let lib = crate::valuation_method::ValuationMethodLibrary::from_directory(
        std::path::Path::new("../data/valuation-methods"),
    )
    .expect("workspace library must load");
    let mut recipe = lib
        .get("ul_crvm_model_reg")
        .expect("ul_crvm_model_reg must exist")
        .as_recipe();
    recipe.deficiency = DeficiencySpec::Disabled;

    // Mortality covers full horizon, but COI table stops at policy year 1.
    // Firing at month 12 (end of year 1) needs a 12-month reprojection into
    // year 2, which must propagate the missing-COI error rather than swallowing
    // it with `.ok()`.
    let mort = flat_mortality(0.004);
    let short_coi = RateTableBuilder::new("SHORT_COI")
        .add_dimension("Issue_Age", 35, 35)
        .add_dimension("Policy_Year", 1, 1)
        .build(vec![2.0])
        .unwrap();
    let product = UniversalLifeProduct::new("CARRY_ERR_TEST", 35, 100_000.0, 2_400.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let mut state = PolicyState::from_ul_product(&product, 5_000.0);
    state.policy_month = 12;
    state.attained_age_months = 35 * 12 + 11;

    let engine = FlexibleProductEngine::new();
    let full_assumptions = FlexibleAssumptions::new(&mort, 0.04)
        .with_discount_rate(0.04)
        .with_max_months(360);
    let at_issue_horizon = (product.maturity_age - product.issue_age) * 12;
    let gmf_path = engine
        .project_at_issue_path(&product, &full_assumptions, 2_400.0, at_issue_horizon, None)
        .unwrap();
    let mut pre = derive_at_issue_solve(
        &gmf_path,
        &full_assumptions,
        product.issue_age,
        None,
        &recipe.valuation_premium,
        &recipe.expense_allowance,
    )
    .expect("derive_at_issue_solve succeeds");
    pre.gmf_track = Some(std::sync::Arc::new(
        gmf_path
            .iter()
            .map(|p| {
                if p.eom_inforce > 0.0 {
                    p.eom_account_value / p.eom_inforce
                } else {
                    0.0
                }
            })
            .collect(),
    ));

    let short_assumptions = FlexibleAssumptions::new(&mort, 0.04)
        .with_discount_rate(0.04)
        .with_max_months(360)
        .with_coi_table(&short_coi);

    let inputs = DispatcherInputs {
        emit_carry_path: true,
        carry_fund: None,
        recipe: &recipe,
        engine: &engine,
        product: &product,
        assumptions: &short_assumptions,
        alt_min_assumptions: None,
        prescribed_assumptions: None,
        scenario_registry: None,
        state: &state,
        gross_annual_premium: 2_400.0,
        horizon_months: 360,
        precomputed_solve: Some(&pre),
        policy_gmp: None,
        face_amount_override: None,
        actual_premium_mode: product.premium_mode,
        named_assumptions: None,
        bound_scenario: None,
        group_exclusion: None,
        valuation_date: None,
    };

    let err = compute_reserve_breakdown(&inputs)
        .expect_err("carry-path reprojection failure must propagate instead of being swallowed");
    assert_matches!(err, actuarial_math::ActuarialError::MissingData(_));
}

#[test]
fn precompute_carry_cash_flow_prospective_matches_per_month_walk_for_all_discount_sources() {
    use actuarial_math::interest::{DiscountSource, SpotCurve};

    let mut path = Vec::with_capacity(60);
    for m in 1..=60u32 {
        let mut p = MonthlyPeriod::new(m, 10_000.0 + m as f64 * 100.0, 1.0 - m as f64 * 0.002);
        p.premium = if m % 3 == 1 { 400.0 } else { 0.0 };
        p.death_claims = 120.0 + m as f64 * 3.5;
        p.surrender_benefits = 50.0 + m as f64 * 1.25;
        p.maturity_benefit = if m == 60 { 25_000.0 } else { 0.0 };
        p.maintenance_expense = 15.0 + m as f64 * 0.1;
        p.acquisition_expense = if m == 1 { 500.0 } else { 0.0 };
        path.push(p);
    }

    let curve = SpotCurve::new(vec![(12, 0.03), (60, 0.045), (120, 0.055)]);
    let forward = DiscountSource::from_forward_annual_rates(&vec![0.038; 60]);
    let sources = [
        ("Flat", DiscountSource::Flat(0.0425)),
        ("Curve", DiscountSource::Curve(curve)),
        ("ForwardSeries", forward),
    ];

    for (label, ds) in &sources {
        for before in [0usize, 12, 55] {
            let pre = precompute_carry_cash_flow_prospective(&path, before, ds);
            for (idx, got_opt) in pre.iter().enumerate() {
                let k = idx + 1;
                if before + k >= path.len() {
                    assert!(got_opt.is_none(), "{label} before={before} k={k}");
                } else {
                    let expected =
                        compute_cash_flow_prospective(&path, before + k, ds, None, None, None);
                    let got = got_opt.expect("in-range carry slot populated");
                    assert!(
                        (got - expected).abs() < 1e-9 * expected.abs().max(1.0),
                        "{label} before={before} k={k}: got {got}, expected {expected}"
                    );
                }
            }
        }
    }
}

#[test]
fn reported_reserve_max_of_rejects_non_finite_component() {
    use crate::reserve_recipe::{ReportedReserveRule, ReserveComponent};

    let mort = flat_mortality(0.01);
    let assumptions = FlexibleAssumptions::new(&mort, 0.04).with_max_months(60);
    let product = UniversalLifeProduct::new("MAXOF_NAN", 35, 100_000.0, 2_000.0);
    let state = PolicyState::from_ul_product(&product, 2_000.0);
    let engine = FlexibleProductEngine::new();

    let mut recipe = ReserveRecipe::default();
    recipe.floors.stack = vec![crate::reserve_recipe::FloorKind::NetPremiumReserve {
        config: crate::npr::NprConfig {
            prescribed_basis: "test".into(),
        },
    }];
    recipe.reported_reserve_rule = ReportedReserveRule::MaxOf {
        components: vec![ReserveComponent::Npr, ReserveComponent::Sr],
    };

    let inputs = dispatcher_inputs(&recipe, &engine, &product, &assumptions, None, &state, 0.0);

    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        // Non-finite SR component (`primary.nsl`) must fail rather than be dropped by f64::max.
        let mut primary = ReserveBreakdown::identity(100.0, 100.0);
        primary.floor_values = vec![100.0];
        primary.nsl = bad;
        assert!(
            apply_reported_reserve_rule(&inputs, primary).is_err(),
            "MaxOf must reject non-finite SR component {bad}"
        );

        // Non-finite NPR component (`primary.floor_values[0]`) must fail too.
        let mut primary2 = ReserveBreakdown::identity(100.0, 100.0);
        primary2.floor_values = vec![bad];
        primary2.nsl = 100.0;
        assert!(
            apply_reported_reserve_rule(&inputs, primary2).is_err(),
            "MaxOf must reject non-finite NPR component {bad}"
        );
    }
}

#[test]
fn val02_recipe_dispatch_records_binding_floor_name_and_preserves_negative_unfloored() {
    use crate::reserve_recipe::{ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec};

    let mort = flat_mortality(0.001);
    let assumptions = FlexibleAssumptions::new(&mort, 0.05).with_max_months(24);
    let product = UniversalLifeProduct::new("VAL02_FLOOR", 35, 10_000.0, 1_200.0);
    let state = PolicyState::from_ul_product(&product, 0.0);
    let engine = FlexibleProductEngine::new();

    let projections = ProjectionsSpec::Named {
        paths: vec![ProjectionPathSpec {
            name: "reprojected".into(),
            anchor: ProjectionAnchor::AtValuation,
            assumption_set: None,
            scenario_id: None,
            scenario_set: None,
            funding: Default::default(),
        }],
    };
    let cash_flow_vp = ValuationPremiumSpec::CashFlowMethod {
        discount_at_naer: false,
        naer_config: None,
    };

    // Unfloored recipe: generous premium ($1,200/yr) against tiny 0.1% mortality on $10k DB
    // produces a negative prospective cash-flow reserve that remains negative when unfloored.
    let unfloored_recipe = ReserveRecipe {
        projections: projections.clone(),
        valuation_premium: cash_flow_vp.clone(),
        floors: FloorsSpec { stack: vec![] },
        ..Default::default()
    };
    let unfloored_bd = compute_reserve_breakdown(&dispatcher_inputs(
        &unfloored_recipe,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        1_200.0,
    ))
    .unwrap();
    assert!(
        unfloored_bd.prospective_reserve < 0.0 && unfloored_bd.floored_reserve < 0.0,
        "negative raw reserve must remain negative when unfloored: {unfloored_bd:?}"
    );
    assert_eq!(unfloored_bd.binding_floor_index, None);
    assert_eq!(unfloored_bd.binding_floor_name, None);

    // FixedAmount floor = 100.0 binds over the raw reserve and records "fixed_amount".
    let floored_recipe = ReserveRecipe {
        projections,
        valuation_premium: cash_flow_vp,
        floors: FloorsSpec {
            stack: vec![FloorKind::Zero, FloorKind::FixedAmount { amount: 100.0 }],
        },
        ..Default::default()
    };
    let floored_bd = compute_reserve_breakdown(&dispatcher_inputs(
        &floored_recipe,
        &engine,
        &product,
        &assumptions,
        None,
        &state,
        1_200.0,
    ))
    .unwrap();
    assert_eq!(floored_bd.floored_reserve, 100.0);
    assert_eq!(floored_bd.nsl, 100.0);
    assert_eq!(floored_bd.binding_floor_index, Some(1));
    assert_eq!(
        floored_bd.binding_floor_name.as_deref(),
        Some("fixed_amount")
    );
}
