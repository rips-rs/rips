//! **Phase 10** — Scenario registry for VM-20 SR / AG43 / DIRSA recipes.
//!
//! When a recipe declares `scenario_id` on a `ProjectionPathSpec`, the
//! dispatcher looks up the named scenario from this registry and binds
//! it to the projection. The registry is the per-recipe namespace of
//! economic scenarios — whether sourced from CIR (GOES-style), AIRG
//! (Academy Interest Rate Generator), DIRSA (deterministic stress
//! scenarios), or company-internal generators.
//!
//! ## Design (per the user's Phase 10 decision)
//!
//! Scenarios are **separate from the assumption registry**. Different
//! lifecycles (scenarios are economic-environment data, refreshed when
//! a regulatory standard changes; assumptions are actuarial-judgment
//! data, refreshed company-internally) and different ownership
//! (scenarios usually come from outside the carrier; assumptions are
//! authored inside).
//!
//! ## Phase 10 scope
//!
//! Ships:
//! - `ScenarioRegistry` indexed by string name; lookup by name returns
//!   `Option<&GeneratedScenario>`.
//! - `register_generated()` for in-memory test setup.
//! - `from_generated_set()` for bulk-registering a `Vec<GeneratedScenario>`
//!   under names like `{set_name}_{scenario_index}`. Used by AIRG bundles
//!   (16 scenarios per set) and CIR runs (typically 1000+).
//!
//! Loaders from disk (`from_directory`, `from_airg_file`) land in a
//! Phase 10b follow-up that wires the existing AirgReader into the
//! registry — the registry shape ships in Phase 10 so the dispatcher
//! and recipes have something to depend on.

use crate::engine_assumptions::VulReturnAssumption;
use crate::types::AssetClass;
use actuarial_math::error::{ActuarialError, ActuarialResult};
use actuarial_math::scenario::prescribed_vm20::SertSetSource;
use actuarial_math::scenario::{GeneratedScenario, vul_return_assumption_from_scenario_strict};
use std::collections::{BTreeMap, HashMap};

/// A named bag of economic scenarios. Per-recipe — the dispatcher
/// receives a `&ScenarioRegistry` for the duration of a reserve
/// evaluation and hands path-bound scenarios out by name.
#[derive(Debug, Clone, Default)]
pub struct ScenarioRegistry {
    scenarios: BTreeMap<String, GeneratedScenario>,
    set_sources: BTreeMap<String, SertSetSource>,
}

impl ScenarioRegistry {
    /// Empty registry. Useful for non-scenario-bound recipes (the
    /// dispatcher accepts `Option<&ScenarioRegistry>` and treats `None`
    /// the same as an empty registry).
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a single scenario under a name. Returns an error if the
    /// name is already taken — recipe authors and registry consumers
    /// rely on names being unique per registry.
    pub fn register(
        &mut self,
        name: impl Into<String>,
        scenario: GeneratedScenario,
    ) -> ActuarialResult<()> {
        let name = name.into();
        if self.scenarios.contains_key(&name) {
            return Err(ActuarialError::FlexibleProduct(format!(
                "ScenarioRegistry already contains a scenario named '{}'",
                name
            )));
        }
        self.scenarios.insert(name, scenario);
        Ok(())
    }

    /// Bulk-register a generated scenario set under names of the form
    /// `{set_name}_{NNN}` where NNN is the zero-padded scenario index.
    /// `set_name = "airg_2017_baseline"` and a 16-scenario set produces
    /// `airg_2017_baseline_001` through `airg_2017_baseline_016`. The
    /// width of the index defaults to 3 digits so the lexicographic
    /// sort matches the numeric order; for sets larger than 999
    /// scenarios the width grows to fit.
    pub fn register_generated_set(
        &mut self,
        set_name: &str,
        scenarios: Vec<GeneratedScenario>,
    ) -> ActuarialResult<()> {
        let n = scenarios.len();
        let width = n.to_string().len().max(3);
        for (i, scenario) in scenarios.into_iter().enumerate() {
            let name = format!("{}_{:0width$}", set_name, i + 1, width = width);
            self.register(name, scenario)?;
        }
        Ok(())
    }

    /// Look up a scenario by name. Returns `None` when not registered.
    pub fn get(&self, name: &str) -> Option<&GeneratedScenario> {
        self.scenarios.get(name)
    }

    /// Number of registered scenarios.
    pub fn len(&self) -> usize {
        self.scenarios.len()
    }

    /// True when no scenarios are registered.
    pub fn is_empty(&self) -> bool {
        self.scenarios.is_empty()
    }

    /// Sorted list of scenario names — useful for diagnostics, audit
    /// trails, and recipe-vs-registry validation (the dispatcher checks
    /// every recipe-named scenario_id resolves). Backed by `BTreeMap`,
    /// so iteration is already sorted with zero per-call sort overhead.
    pub fn names(&self) -> Vec<&str> {
        self.scenarios.keys().map(String::as_str).collect()
    }

    /// Return all registered scenario names belonging to `set_name` in
    /// deterministic sorted order (`REQ-012`), matching either exact
    /// `name == set_name` or the anchored prefix `{set_name}_`
    /// (`name.starts_with(set_name) && name.as_bytes().get(set_name.len()) == Some(&b'_')`).
    /// Prevents `"cir_100"` from accidentally matching `"cir_1000_001"`.
    pub fn matching_set_names<'a>(&'a self, set_name: &str) -> Vec<&'a str> {
        let mut out = Vec::new();
        for (name, _) in self.scenarios.range::<str, _>((
            std::ops::Bound::Included(set_name),
            std::ops::Bound::Unbounded,
        )) {
            if !name.starts_with(set_name) {
                break;
            }
            if name.len() == set_name.len() || name.as_bytes().get(set_name.len()) == Some(&b'_') {
                out.push(name.as_str());
            }
        }
        out
    }

    /// Record provenance (`Published { as_of_date }` vs `Generated`) for a
    /// registered SERT scenario set (`REQ-013` / `REQ-024`).
    pub fn register_sert_source(&mut self, set_name: impl Into<String>, source: SertSetSource) {
        self.set_sources.insert(set_name.into(), source);
    }

    /// Look up the recorded SERT provenance for `set_name`, if any.
    pub fn sert_source(&self, set_name: &str) -> Option<&SertSetSource> {
        self.set_sources.get(set_name)
    }

    /// Bind a [`VulReturnAssumption::Scenario`] for a registered scenario
    /// using the supplied per-policy class allocations. Validates strictly:
    /// returns an error when the scenario is not registered, when the
    /// scenario's months lack `asset_class_returns` (i.e., it was
    /// generated without a `MultiAssetClassConfig`), or when any
    /// allocation class is absent from the scenario's per-class returns.
    ///
    /// Use this from VUL projection setup once per policy — call sites
    /// pass the policy's own allocations.
    pub fn vul_returns_for(
        &self,
        scenario_name: &str,
        allocations: HashMap<AssetClass, f64>,
    ) -> ActuarialResult<VulReturnAssumption> {
        let scenario = self.get(scenario_name).ok_or_else(|| {
            ActuarialError::FlexibleProduct(format!(
                "ScenarioRegistry has no scenario named '{scenario_name}'"
            ))
        })?;
        vul_return_assumption_from_scenario_strict(scenario, allocations)
            .map_err(|e| ActuarialError::FlexibleProduct(e.to_string()))
    }

    /// Resolve the names a recipe's `ProjectionsSpec::Named` slot needs.
    /// Returns the list of names the recipe references that AREN'T in the
    /// registry. Empty list = every scenario_id resolves cleanly.
    pub fn missing_for_recipe(&self, spec: &crate::reserve_recipe::ProjectionsSpec) -> Vec<String> {
        use crate::reserve_recipe::ProjectionsSpec;
        let mut missing = Vec::new();
        if let ProjectionsSpec::Named { paths } = spec {
            for path in paths {
                if let Some(name) = &path.scenario_id
                    && !self.scenarios.contains_key(name)
                {
                    missing.push(name.clone());
                }
            }
        }
        missing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};

    fn dummy_scenario(index: u32) -> GeneratedScenario {
        GeneratedScenario {
            scenario_index: index,
            months: vec![GeneratedMonth {
                month: 0,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: vec![(12, 0.04)],
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.0, 0.0, 0.0],
                derived: Vec::new(),
            }],
        }
    }

    fn multi_class_scenario(months: usize, classes: &[AssetClass]) -> GeneratedScenario {
        let per_class = classes.iter().map(|c| (*c, 0.005_f64)).collect::<Vec<_>>();
        let months = (0..months as u32)
            .map(|m| GeneratedMonth {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: vec![(12, 0.04)],
                equity_return: None,
                asset_class_returns: Some(per_class.clone()),
                factor_values: [0.0; 3],
                derived: Vec::new(),
            })
            .collect();
        GeneratedScenario {
            scenario_index: 0,
            months,
        }
    }

    #[test]
    fn empty_registry_lookup_returns_none() {
        let r = ScenarioRegistry::new();
        assert!(r.is_empty());
        assert_eq!(r.len(), 0);
        assert!(r.get("anything").is_none());
    }

    #[test]
    fn register_and_lookup_roundtrips() {
        let mut r = ScenarioRegistry::new();
        r.register("test_scenario", dummy_scenario(0)).unwrap();
        assert_eq!(r.len(), 1);
        let s = r.get("test_scenario").expect("should resolve");
        assert_eq!(s.scenario_index, 0);
    }

    #[test]
    fn duplicate_name_errors() {
        let mut r = ScenarioRegistry::new();
        r.register("dup", dummy_scenario(0)).unwrap();
        let err = r.register("dup", dummy_scenario(1)).unwrap_err();
        assert!(err.to_string().contains("already contains"));
    }

    #[test]
    fn register_generated_set_creates_zero_padded_names() {
        let mut r = ScenarioRegistry::new();
        let scenarios: Vec<_> = (0..16).map(dummy_scenario).collect();
        r.register_generated_set("airg_2017_baseline", scenarios)
            .unwrap();
        assert_eq!(r.len(), 16);
        // First and last names check zero-padding to width 3 (since 16 < 999).
        assert!(r.get("airg_2017_baseline_001").is_some());
        assert!(r.get("airg_2017_baseline_016").is_some());
        assert!(r.get("airg_2017_baseline_017").is_none());
    }

    #[test]
    fn register_generated_set_wider_padding_for_large_sets() {
        let mut r = ScenarioRegistry::new();
        let scenarios: Vec<_> = (0..1500).map(dummy_scenario).collect();
        r.register_generated_set("cir_2026q1", scenarios).unwrap();
        // 1500 → width = 4 digits.
        assert!(r.get("cir_2026q1_0001").is_some());
        assert!(r.get("cir_2026q1_1500").is_some());
    }

    #[test]
    fn names_returns_sorted_list() {
        let mut r = ScenarioRegistry::new();
        r.register("z_scenario", dummy_scenario(0)).unwrap();
        r.register("a_scenario", dummy_scenario(1)).unwrap();
        r.register("m_scenario", dummy_scenario(2)).unwrap();
        assert_eq!(r.names(), vec!["a_scenario", "m_scenario", "z_scenario"]);
    }

    #[test]
    fn missing_for_recipe_reports_unresolved_scenario_ids() {
        use crate::reserve_recipe::{ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec};

        let mut r = ScenarioRegistry::new();
        r.register("registered", dummy_scenario(0)).unwrap();

        let spec = ProjectionsSpec::Named {
            paths: vec![
                ProjectionPathSpec {
                    name: "p1".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: Some("registered".into()),
                    scenario_set: None,
                    funding: Default::default(),
                },
                ProjectionPathSpec {
                    name: "p2".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: Some("missing".into()),
                    scenario_set: None,
                    funding: Default::default(),
                },
                ProjectionPathSpec {
                    name: "p3".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None, // unbound, doesn't need lookup
                    scenario_set: None,
                    funding: Default::default(),
                },
            ],
        };
        let missing = r.missing_for_recipe(&spec);
        assert_eq!(missing, vec!["missing".to_string()]);
    }

    #[test]
    fn missing_for_recipe_empty_when_no_scenario_bindings() {
        use crate::reserve_recipe::ProjectionsSpec;
        let r = ScenarioRegistry::new();
        let missing = r.missing_for_recipe(&ProjectionsSpec::Reprojected);
        assert!(missing.is_empty());
    }

    // ─────────────────────────────────────────────────────────────────
    //  vul_returns_for binding (Slice 3)
    // ─────────────────────────────────────────────────────────────────

    #[test]
    fn vul_returns_for_unknown_name_errors() {
        let r = ScenarioRegistry::new();
        let mut alloc = HashMap::new();
        alloc.insert(AssetClass::Equity, 1.0);
        let err = r.vul_returns_for("nope", alloc).unwrap_err();
        assert!(err.to_string().contains("nope"));
    }

    #[test]
    fn vul_returns_for_missing_class_errors() {
        let mut r = ScenarioRegistry::new();
        r.register("s1", multi_class_scenario(3, &[AssetClass::Equity]))
            .unwrap();
        let mut alloc = HashMap::new();
        alloc.insert(AssetClass::FixedIncome, 1.0);
        let err = r.vul_returns_for("s1", alloc).unwrap_err();
        assert!(err.to_string().contains("FixedIncome"));
    }

    #[test]
    fn vul_returns_for_scenario_without_classes_errors() {
        let mut r = ScenarioRegistry::new();
        r.register("legacy", dummy_scenario(0)).unwrap();
        let mut alloc = HashMap::new();
        alloc.insert(AssetClass::Equity, 1.0);
        let err = r.vul_returns_for("legacy", alloc).unwrap_err();
        assert!(
            err.to_string()
                .to_lowercase()
                .contains("asset_class_returns")
        );
    }

    #[test]
    fn vul_returns_for_happy_path_returns_scenario_assumption() {
        let mut r = ScenarioRegistry::new();
        r.register(
            "s1",
            multi_class_scenario(6, &[AssetClass::Equity, AssetClass::FixedIncome]),
        )
        .unwrap();
        let mut alloc = HashMap::new();
        alloc.insert(AssetClass::Equity, 0.6);
        alloc.insert(AssetClass::FixedIncome, 0.4);
        let assumption = r.vul_returns_for("s1", alloc).unwrap();
        match assumption {
            VulReturnAssumption::Scenario {
                allocations,
                return_series,
            } => {
                assert_eq!(allocations.len(), 2);
                assert_eq!(return_series[&AssetClass::Equity].len(), 6);
                assert_eq!(return_series[&AssetClass::FixedIncome].len(), 6);
            }
            _ => panic!("expected Scenario variant"),
        }
    }

    #[test]
    fn matching_set_names_anchors_prefix_and_exact_name() {
        let mut r = ScenarioRegistry::new();
        r.register("scenario_12", dummy_scenario(12)).unwrap();
        r.register("scenario_120", dummy_scenario(120)).unwrap();
        r.register_generated_set("cir_100", vec![dummy_scenario(1), dummy_scenario(2)])
            .unwrap();
        r.register_generated_set("cir_1000", vec![dummy_scenario(1), dummy_scenario(2)])
            .unwrap();

        // Anchored set lookup: cir_100 matches cir_100_001..002, NEVER cir_1000_001..002!
        assert_eq!(
            r.matching_set_names("cir_100"),
            vec!["cir_100_001", "cir_100_002"]
        );
        assert_eq!(
            r.matching_set_names("cir_1000"),
            vec!["cir_1000_001", "cir_1000_002"]
        );
        // Exact single-scenario lookup: scenario_12 matches scenario_12, NOT scenario_120!
        assert_eq!(r.matching_set_names("scenario_12"), vec!["scenario_12"]);
        assert!(r.matching_set_names("nonexistent").is_empty());
    }
}
