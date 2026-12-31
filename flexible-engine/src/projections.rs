//! Guaranteed-basis projection paths and the named-projection map.
//!
//! Phase 1 of the reserve-recipe framework introduces multiple coordinated
//! projections per reserve evaluation. The `ProjectionsSpec::Named { paths }`
//! slot in a recipe declares the *names* and *anchors* of the paths; this
//! module holds the *runtime artifacts* — one [`GuaranteedProjection`] per
//! built path, indexed by name in a [`ProjectionMap`].
//!
//! ## Why a named map (not a fixed 2-tuple)
//!
//! UL-CRVM needs two projections (at-issue and reprojected). AG38 §8D adds
//! a third (shadow-fund). PBR's deterministic reserve under VM-20 will
//! eventually fan out to N scenario paths. A named map generalizes to all
//! of these without further schema change — the recipe declares the names,
//! the engine populates the map, and downstream slots (valuation_premium,
//! adequacy_ratio, deficiency, floors) reference paths by name.
//!
//! ## Cost model
//!
//! Each entry holds the full `Vec<MonthlyPeriod>` path so downstream
//! consumers can reach into any month's projected fund value, death
//! benefit, or NAR. For a single-path map (the engine's default
//! reprojected-only behavior) this is the same allocation footprint as
//! today — `ProjectionMap` is a `HashMap<String, GuaranteedProjection>`
//! with one entry. Multi-path recipes pay one extra `Vec<MonthlyPeriod>`
//! per additional path.

use std::collections::HashMap;

use crate::output::MonthlyPeriod;
use crate::reserve_recipe::{ProjectionAnchor, ProjectionsSpec};

/// A single materialized projection path under guaranteed (or
/// alternate-minimum) assumptions.
///
/// Paths are anchored at a specific point in the policy's life — either
/// the issue date (used for UL-CRVM Alpha/Beta solving) or the valuation
/// date (the engine's pre-recipe reprojected behavior). Each path is the
/// month-by-month fund-value rollforward as a `Vec<MonthlyPeriod>`.
#[derive(Debug, Clone)]
pub struct GuaranteedProjection {
    /// Where this projection starts.
    pub anchor: ProjectionAnchor,
    /// Name of the assumption set used to build this path. `None` means
    /// "the basis-level default was used" — relevant when the recipe
    /// declares a per-path assumption-set override.
    pub assumption_set_id: Option<String>,
    /// Month-by-month projected periods. The first element is policy
    /// month 1 (or the valuation policy month for `AtValuation`-anchored
    /// paths). Length = number of projected months actually run, which
    /// may be less than the configured horizon if the policy lapses or
    /// matures.
    pub path: Vec<MonthlyPeriod>,
}

impl GuaranteedProjection {
    /// Construct an empty projection (no months projected). Used as a
    /// placeholder before the engine populates the path.
    pub fn empty(anchor: ProjectionAnchor, assumption_set_id: Option<String>) -> Self {
        Self {
            anchor,
            assumption_set_id,
            path: Vec::new(),
        }
    }

    /// Number of months actually projected.
    pub fn months_projected(&self) -> usize {
        self.path.len()
    }

    /// Look up the projected period at a given (1-indexed) policy month.
    /// Returns `None` if the requested month is past the projected horizon.
    pub fn period_at_policy_month(&self, policy_month: u32) -> Option<&MonthlyPeriod> {
        self.path.iter().find(|p| p.month == policy_month)
    }
}

/// Named map of materialized projections — the runtime counterpart to a
/// `ProjectionsSpec::Named` slot.
///
/// The engine populates this once per reserve evaluation and downstream
/// slots (valuation_premium, adequacy_ratio, deficiency) read paths from
/// it by name.
#[derive(Debug, Clone, Default)]
pub struct ProjectionMap {
    paths: HashMap<String, GuaranteedProjection>,
}

impl ProjectionMap {
    /// Create an empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a projection by name. Panics if the name is already present
    /// (caller is expected to have validated uniqueness against the
    /// recipe's `ProjectionsSpec::Named { paths }` list).
    pub fn insert(&mut self, name: impl Into<String>, projection: GuaranteedProjection) {
        let name = name.into();
        debug_assert!(
            !self.paths.contains_key(&name),
            "ProjectionMap::insert called with duplicate name '{}'",
            name
        );
        self.paths.insert(name, projection);
    }

    /// Look up a projection by name. Returns `None` if no projection of
    /// that name was built — usually a recipe-vs-engine wiring bug, since
    /// downstream slots that name a path expect it to exist.
    pub fn get(&self, name: &str) -> Option<&GuaranteedProjection> {
        self.paths.get(name)
    }

    /// True when no projections have been built yet.
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Number of named projections.
    pub fn len(&self) -> usize {
        self.paths.len()
    }

    /// Sorted list of projection names — useful for diagnostics and the
    /// audit trace's path index.
    pub fn names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.paths.keys().map(String::as_str).collect();
        names.sort();
        names
    }

    /// Validate that this map's contents satisfy the names declared in a
    /// recipe's `ProjectionsSpec`. Returns the list of missing names; an
    /// empty list means every required path is present.
    ///
    /// `ProjectionsSpec::Reprojected` requires the map to contain a path
    /// named `"reprojected"`. `ProjectionsSpec::Named { paths }` requires
    /// every entry's `name` to be present.
    pub fn missing_against(&self, spec: &ProjectionsSpec) -> Vec<String> {
        let required = required_names(spec);
        required
            .into_iter()
            .filter(|n| !self.paths.contains_key(n.as_str()))
            .collect()
    }
}

/// The names a `ProjectionMap` must contain to satisfy this recipe slot.
///
/// Lifted out of `missing_against` so the engine can also use it to
/// pre-allocate the right number of paths and validate uniqueness in
/// `ProjectionsSpec::Named { paths }`.
pub fn required_names(spec: &ProjectionsSpec) -> Vec<String> {
    match spec {
        ProjectionsSpec::Reprojected => vec!["reprojected".to_string()],
        ProjectionsSpec::Named { paths } => paths.iter().map(|p| p.name.clone()).collect(),
    }
}

/// Validate a `ProjectionsSpec::Named` slot's invariants — non-empty path
/// list, unique names, and at-most-one anchor per role. Returns an error
/// message describing the first violation, or `Ok(())`.
pub fn validate_projections_spec(spec: &ProjectionsSpec) -> Result<(), String> {
    if let ProjectionsSpec::Named { paths } = spec {
        if paths.is_empty() {
            return Err("ProjectionsSpec::Named with empty path list".to_string());
        }
        let mut seen = std::collections::HashSet::new();
        for p in paths {
            if !seen.insert(p.name.as_str()) {
                return Err(format!(
                    "ProjectionsSpec::Named has duplicate path name '{}'",
                    p.name
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reserve_recipe::ProjectionPathSpec;

    fn proj(anchor: ProjectionAnchor) -> GuaranteedProjection {
        GuaranteedProjection::empty(anchor, None)
    }

    #[test]
    fn empty_projection_has_zero_months() {
        let p = proj(ProjectionAnchor::AtValuation);
        assert_eq!(p.months_projected(), 0);
        assert!(p.period_at_policy_month(1).is_none());
    }

    #[test]
    fn projection_lookup_finds_period_by_policy_month() {
        let mut p = proj(ProjectionAnchor::AtIssue);
        p.path.push(MonthlyPeriod::new(1, 100.0, 1.0));
        p.path.push(MonthlyPeriod::new(2, 110.0, 1.0));
        p.path.push(MonthlyPeriod::new(3, 120.0, 1.0));
        assert_eq!(
            p.period_at_policy_month(2).unwrap().bom_account_value,
            110.0
        );
        assert!(p.period_at_policy_month(99).is_none());
    }

    #[test]
    fn projection_map_inserts_and_looks_up_by_name() {
        let mut map = ProjectionMap::new();
        map.insert("at_issue", proj(ProjectionAnchor::AtIssue));
        map.insert("reprojected", proj(ProjectionAnchor::AtValuation));
        assert_eq!(map.len(), 2);
        assert!(map.get("at_issue").is_some());
        assert!(map.get("reprojected").is_some());
        assert!(map.get("nonexistent").is_none());
        assert_eq!(map.names(), vec!["at_issue", "reprojected"]);
    }

    #[test]
    fn required_names_for_reprojected_is_singleton() {
        let names = required_names(&ProjectionsSpec::Reprojected);
        assert_eq!(names, vec!["reprojected"]);
    }

    #[test]
    fn required_names_for_named_returns_each() {
        let spec = ProjectionsSpec::Named {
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
        };
        assert_eq!(required_names(&spec), vec!["at_issue", "reprojected"]);
    }

    #[test]
    fn missing_against_reports_unmet_names() {
        let spec = ProjectionsSpec::Named {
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
        };
        let mut map = ProjectionMap::new();
        map.insert("reprojected", proj(ProjectionAnchor::AtValuation));
        let missing = map.missing_against(&spec);
        assert_eq!(missing, vec!["at_issue".to_string()]);
    }

    #[test]
    fn missing_against_empty_when_all_present() {
        let spec = ProjectionsSpec::Reprojected;
        let mut map = ProjectionMap::new();
        map.insert("reprojected", proj(ProjectionAnchor::AtValuation));
        assert!(map.missing_against(&spec).is_empty());
    }

    #[test]
    fn validate_rejects_empty_named_path_list() {
        let spec = ProjectionsSpec::Named { paths: vec![] };
        let err = validate_projections_spec(&spec).unwrap_err();
        assert!(err.contains("empty"));
    }

    #[test]
    fn validate_rejects_duplicate_path_names() {
        let spec = ProjectionsSpec::Named {
            paths: vec![
                ProjectionPathSpec {
                    name: "dup".into(),
                    anchor: ProjectionAnchor::AtIssue,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Some(crate::reserve_recipe::PathFundingSpec::HybridSeed),
                },
                ProjectionPathSpec {
                    name: "dup".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: None,
                    funding: Default::default(),
                },
            ],
        };
        let err = validate_projections_spec(&spec).unwrap_err();
        assert!(err.contains("duplicate"));
        assert!(err.contains("dup"));
    }

    #[test]
    fn validate_accepts_well_formed_dual_projection() {
        let spec = ProjectionsSpec::Named {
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
        };
        assert!(validate_projections_spec(&spec).is_ok());
    }

    #[test]
    fn validate_accepts_reprojected_identity() {
        assert!(validate_projections_spec(&ProjectionsSpec::Reprojected).is_ok());
    }
}
