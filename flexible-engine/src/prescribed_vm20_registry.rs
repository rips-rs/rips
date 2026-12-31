//! Auto-registration of the prescribed VM-20 scenarios into a `ScenarioRegistry`
//! (esg-vm20-prescribed S3, PR-3c).
//!
//! Bridges a reserve recipe to the prescribed-scenario generators
//! ([`actuarial_math::scenario::prescribed_vm20`]): given a recipe and a
//! [`PrescribedVm20Config`], register the prescribed **Scenario 12** and/or the
//! **16-SET** set into a [`ScenarioRegistry`] — but *only* when the recipe
//! actually references them by the canonical names. A recipe that references
//! neither registers nothing (REQ-022), so this is safe to call for every run.
//!
//! The `PrescribedVm20Config` is sourced from a data file (see
//! `data/scenarios/prescribed_vm20.toml`); the config types are serde-loadable.
//! This is the registration *logic* — the engine call-site that threads the
//! resulting registry into the inner-loop reserve dispatch is a separate phase
//! (the engine does not yet build a `ScenarioRegistry` for production runs).

use std::collections::HashSet;

use actuarial_math::error::ActuarialResult;
use actuarial_math::scenario::prescribed_vm20::{
    GoesSertConfig, PrescribedVm20Config, PrescribedVm20Generator,
};

use super::reserve_recipe::{
    ExclusionTest, ProjectionsSpec, ReserveRecipe, StochasticExclusionSpec,
};
use super::scenario_registry::ScenarioRegistry;

/// Canonical registry name for the prescribed Scenario 12 (single scenario).
pub const SCENARIO_12_NAME: &str = "scenario_12";
/// Canonical registry set-name prefix for the prescribed 16-SET set.
pub const VM20_SET_16_NAME: &str = "vm20_set_16";

/// Register the prescribed Scenario 12 and/or the 16-scenario GOES SERT set
/// into `registry` **iff** `recipe` references them (by the canonical names),
/// building them from `cfg`. Recipes referencing neither register nothing.
/// Idempotent — names already present are left as-is. Returns `true` if
/// anything was registered.
pub fn register_prescribed_vm20_sets(
    registry: &mut ScenarioRegistry,
    recipe: &ReserveRecipe,
    cfg: &PrescribedVm20Config,
) -> ActuarialResult<bool> {
    let (singles, sets) = referenced_scenario_names(recipe);
    let mut registered = false;

    if singles.contains(SCENARIO_12_NAME) && registry.get(SCENARIO_12_NAME).is_none() {
        registry.register(SCENARIO_12_NAME, PrescribedVm20Generator::scenario_12(cfg)?)?;
        registered = true;
    }
    // `register_generated_set` would error on a name collision; guard by checking
    // for the first member name (`vm20_set_16_001`).
    if sets.contains(VM20_SET_16_NAME) && registry.get(&format!("{VM20_SET_16_NAME}_001")).is_none()
    {
        let goes_cfg = GoesSertConfig {
            observable_curve: cfg.observable_curve.clone(),
            tenors: cfg.tenors.clone(),
            projection_months: cfg.projection_months,
            credit_spread: cfg.credit_spread,
        };
        let (set, sert_source) = PrescribedVm20Generator::goes_sert_16(&goes_cfg)?;
        registry.register_generated_set(VM20_SET_16_NAME, set)?;
        registry.register_sert_source(VM20_SET_16_NAME, sert_source);
        registered = true;
    }
    Ok(registered)
}

/// True when `recipe` references either prescribed VM-20 scenario (by the
/// canonical names `scenario_12` / `vm20_set_16`) — used by the engine to decide
/// whether a prescribed-VM-20 source must be configured.
pub fn recipe_references_prescribed_vm20(recipe: &ReserveRecipe) -> bool {
    let (singles, sets) = referenced_scenario_names(recipe);
    singles.contains(SCENARIO_12_NAME) || sets.contains(VM20_SET_16_NAME)
}

/// Collect the scenario names a recipe references, split into single-scenario
/// names (`scenario_id`, the SET's `deterministic_scenario`) and set-name
/// prefixes (`scenario_set`, the SET's `baseline_set`).
fn referenced_scenario_names(recipe: &ReserveRecipe) -> (HashSet<String>, HashSet<String>) {
    let mut singles = HashSet::new();
    let mut sets = HashSet::new();

    if let ProjectionsSpec::Named { paths } = &recipe.projections {
        for p in paths {
            if let Some(id) = &p.scenario_id {
                singles.insert(id.clone());
            }
            if let Some(s) = &p.scenario_set {
                sets.insert(s.clone());
            }
        }
    }
    if let StochasticExclusionSpec::Test {
        test:
            ExclusionTest::Ratio {
                baseline_set,
                deterministic_scenario,
                baseline_scenario,
                ..
            },
    } = &recipe.stochastic_exclusion
    {
        sets.insert(baseline_set.clone());
        singles.insert(deterministic_scenario.clone());
        if let Some(bs) = baseline_scenario {
            singles.insert(bs.clone());
        }
    }
    (singles, sets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use actuarial_math::scenario::prescribed_vm20::UltimateCurve;

    fn cfg() -> PrescribedVm20Config {
        PrescribedVm20Config {
            observable_curve: vec![(12, 0.03), (120, 0.035), (360, 0.04)],
            ultimate: UltimateCurve::Explicit(vec![(12, 0.04), (120, 0.045), (360, 0.048)]),
            transition_months: 120,
            equity_return_annual: 0.04,
            credit_spread: 0.0,
            tenors: vec![12, 120, 360],
            projection_months: 360,
        }
    }

    /// Panics, never skips, when the library or the recipe is missing: a
    /// retired recipe must fail these tests, not pass them vacuously.
    fn load(name: &str) -> ReserveRecipe {
        use crate::valuation_method::ValuationMethodLibrary;
        let lib = ValuationMethodLibrary::from_directory("../data/valuation-methods")
            .expect("workspace library loads");
        lib.get(name)
            .unwrap_or_else(|| panic!("recipe `{name}` in the library"))
            .as_recipe()
            .clone()
    }

    #[test]
    fn registers_both_when_recipe_references_them() {
        use actuarial_math::scenario::prescribed_vm20::SertSetSource;

        let recipe = load("vm20_prescribed_scenario12_set16");
        let mut reg = ScenarioRegistry::new();
        let did = register_prescribed_vm20_sets(&mut reg, &recipe, &cfg()).unwrap();
        assert!(did);
        assert!(reg.get(SCENARIO_12_NAME).is_some());
        assert_eq!(
            reg.sert_source(VM20_SET_16_NAME),
            Some(&SertSetSource::Generated)
        );
        for i in 1..=16 {
            assert!(
                reg.get(&format!("vm20_set_16_{i:03}")).is_some(),
                "member {i}"
            );
        }
        // `vm20_set_16_009` is the Scenario 9 zero-shock baseline (invariant curve),
        // while `vm20_set_16_001` is Pop-up (rates rise above Scenario 9).
        let s9 = reg.get("vm20_set_16_009").unwrap();
        let s1 = reg.get("vm20_set_16_001").unwrap();
        assert!(
            (s9.months[60].risk_free_rate - s9.months[0].risk_free_rate).abs() < 1e-12,
            "Scenario 9 baseline must hold initial curve at zero Treasury shock"
        );
        assert!(
            s1.months[60].risk_free_rate > s9.months[60].risk_free_rate + 1e-3,
            "Scenario 1 pop-up must exceed Scenario 9 baseline"
        );
    }

    #[test]
    fn registers_nothing_for_unrelated_recipe() {
        // best_estimate_pv_continue_current references no scenario sets.
        let recipe = load("best_estimate_pv_continue_current");
        let mut reg = ScenarioRegistry::new();
        let did = register_prescribed_vm20_sets(&mut reg, &recipe, &cfg()).unwrap();
        assert!(!did);
        assert!(reg.get(SCENARIO_12_NAME).is_none());
        assert!(reg.get("vm20_set_16_001").is_none());
    }

    #[test]
    fn registration_is_idempotent() {
        let recipe = load("vm20_prescribed_scenario12_set16");
        let mut reg = ScenarioRegistry::new();
        assert!(register_prescribed_vm20_sets(&mut reg, &recipe, &cfg()).unwrap());
        // Second call: already present → registers nothing, no error.
        assert!(!register_prescribed_vm20_sets(&mut reg, &recipe, &cfg()).unwrap());
    }
}
