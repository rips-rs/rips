//! Valuation Method Library
//!
//! A named, reusable catalog of reserve-calculation *methods* — the function
//! side of the valuation split. Each method entry bundles the inner-loop
//! reserve formula, premium treatment, projection basis (current vs
//! guaranteed), and floor rule. Methods are stable across products and issue
//! cohorts — the product TOML references one by name, and the assumption TOML
//! supplies the data inputs (discount rate, mortality table, lapse, etc.).
//!
//! # Three-file audit map
//!
//! 1. **Product TOML** — per basis: which method + which assumption set.
//! 2. **Method Library** (this file) — the function.
//! 3. **Assumption TOML** — the data inputs.
//!
//! # TOML shape
//!
//! ```toml
//! [[methods]]
//! name = "stat_pv_paid_up_guaranteed_floored"
//! reserve_formula = "pv_benefits_minus_pv_premiums"
//! premium_treatment = "paid_up"
//! projection_basis = "guaranteed"
//! floor_at_zero = true
//! ```
//!
//! # Loading
//!
//! ```rust,ignore
//! let lib = ValuationMethodLibrary::from_directory("data/valuation-methods")?;
//! let method = lib.get("stat_pv_paid_up_guaranteed_floored").unwrap();
//! ```
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[cfg(test)]
use crate::product_config::{InnerLoopBasis, ReserveFormula};
use crate::reserve_recipe::ReserveRecipe;
use actuarial_math::common::UNVERSIONED_EDITION;
use actuarial_math::error::{ActuarialError, ActuarialResult};

/// A single named method in the library.
///
/// A method entry has two equivalent shapes for Phase 0:
///
/// 1. **Legacy inline shape** — the original four fields (`reserve_formula`,
///    `premium_treatment`, `projection_basis`, `floor_at_zero`). Continues
///    to work unchanged.
/// 2. **Recipe shape** — a `recipe = { ... }` block plus the
///    `reserve_formula` and `projection_basis` fields (which aren't yet in
///    the recipe). The recipe carries the slot-shaped representation;
///    `premium_treatment` and `floor_at_zero` are derived from it.
///
/// Validation: exactly one of `premium_treatment`/`floor_at_zero` (legacy)
/// or `recipe` (slot-shaped) must be present. `reserve_formula` and
/// `projection_basis` are required regardless. After parsing, both shapes
/// are normalized into both views — `legacy_methodology()` and
/// `recipe()` are total over the entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValuationMethodEntry {
    /// Logical method name referenced by `[[valuation_bases]].method` or
    /// `[[valuation_rules]].method` in product TOMLs.
    pub name: String,
    /// Optional regulatory/methodology edition identifier (`spec/valuation-versioning`,
    /// `#628` Track 3A, `#639` `VAL-01`, e.g., `"2025"`, `"2027"`). Omitted on legacy
    /// entries (`effective_edition() == "unversioned"`).
    #[serde(default)]
    pub edition: Option<String>,
    /// **Phase 9.10** — Slot-shaped recipe. Required (every shipping
    /// library entry is recipe-only). Carries `reserve_formula`,
    /// `projection_basis`, and the eight slot definitions.
    pub recipe: ReserveRecipe,
    /// True once the entry has been normalized. Set by `from_toml` /
    /// `from_file` immediately after parse so downstream callers always
    /// see a self-consistent entry.
    #[serde(skip)]
    pub normalized: bool,
}

impl ValuationMethodEntry {
    /// Return the recipe view of this entry.
    pub fn as_recipe(&self) -> ReserveRecipe {
        self.recipe.clone()
    }

    /// Effective edition tag (`"unversioned"` when `self.edition` is `None`).
    pub fn effective_edition(&self) -> &str {
        self.edition.as_deref().unwrap_or(UNVERSIONED_EDITION)
    }

    /// Normalize the entry. Phase 9.10 — no legacy ↔ recipe sync to
    /// perform; the recipe IS the entry's methodology. Kept as a
    /// no-op for API stability and to mark the entry normalized so
    /// downstream `normalized` checks behave consistently.
    fn normalize(&mut self) -> ActuarialResult<()> {
        if self.normalized {
            return Ok(());
        }
        if self.name.trim().is_empty() {
            return Err(ActuarialError::FlexibleProduct(
                "Valuation method `name` must be non-empty".into(),
            ));
        }
        if let Some(ref ed) = self.edition
            && ed.trim().is_empty()
        {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Valuation method '{}': `edition` must be non-empty when specified",
                self.name
            )));
        }
        // Flexible-premium UL (r-ratio) must not carry a DPA offset.
        self.recipe.validate_flex_ul_offsets().map_err(|e| {
            ActuarialError::FlexibleProduct(format!("Valuation method '{}': {}", self.name, e))
        })?;
        // ul-model-reg-gmf (REQ-342): gmp_solve funding, the GMF-track
        // adequacy slot, and the GMP deficiency gate must be coherently
        // bound.
        self.recipe.validate_gmf_track_bindings().map_err(|e| {
            ActuarialError::FlexibleProduct(format!("Valuation method '{}': {}", self.name, e))
        })?;
        // Reserves honour no-lapse guarantees: a valuation-date cash-flow
        // recipe states the premium it projects for a guaranteed policy.
        self.recipe
            .validate_guaranteed_policy_premium()
            .map_err(|e| {
                ActuarialError::FlexibleProduct(format!("Valuation method '{}': {}", self.name, e))
            })?;
        // xxx-axxx (REQ-442): the per-segment deficiency arm requires a
        // Segmented valuation premium.
        self.recipe.validate_deficiency_bindings().map_err(|e| {
            ActuarialError::FlexibleProduct(format!("Valuation method '{}': {}", self.name, e))
        })?;
        // #300 / WS-7 (REQ-040): validate NAER rollover and NGE crediting configs.
        self.recipe.validate_vm20_configs().map_err(|e| {
            ActuarialError::FlexibleProduct(format!("Valuation method '{}': {}", self.name, e))
        })?;
        self.normalized = true;
        Ok(())
    }
}

/// TOML root for a method library file (`[[methods]]` array).
#[derive(Debug, Clone, Deserialize)]
struct MethodLibraryFile {
    #[serde(default)]
    methods: Vec<ValuationMethodEntry>,
}

/// Named catalog of valuation methods, loaded from one or more TOML files.
#[derive(Debug, Clone, Default)]
pub struct ValuationMethodLibrary {
    /// Keyed by `(name, effective_edition)` in deterministic `BTreeMap` order.
    methods: BTreeMap<(String, String), ValuationMethodEntry>,
    /// Source paths, preserved for audit / provenance reporting.
    sources: Vec<PathBuf>,
}

impl ValuationMethodLibrary {
    /// Empty library — used by callers that don't need named methods
    /// (all bases specify methodology inline).
    pub fn empty() -> Self {
        Self::default()
    }

    /// Parse a single TOML string into a library.
    pub fn from_toml(toml_str: &str) -> ActuarialResult<Self> {
        let file: MethodLibraryFile = toml::from_str(toml_str).map_err(|e| {
            ActuarialError::FlexibleProduct(format!("Failed to parse valuation-method TOML: {}", e))
        })?;
        let mut lib = Self::default();
        for mut entry in file.methods {
            entry.normalize()?;
            lib.insert(entry)?;
        }
        Ok(lib)
    }

    /// Load from a single file.
    pub fn from_file(path: impl AsRef<Path>) -> ActuarialResult<Self> {
        let path = path.as_ref();
        let contents = std::fs::read_to_string(path).map_err(|e| {
            ActuarialError::FlexibleProduct(format!(
                "Failed to read valuation-method file '{}': {}",
                path.display(),
                e
            ))
        })?;
        let mut lib = Self::from_toml(&contents)?;
        lib.sources.push(path.to_path_buf());
        Ok(lib)
    }

    /// Load all `*.toml` files in a directory and merge into one library.
    /// Duplicate method names across files are an error.
    pub fn from_directory(dir: impl AsRef<Path>) -> ActuarialResult<Self> {
        let (lib, _) = Self::from_directory_with_bytes(dir)?;
        Ok(lib)
    }

    /// Load all `*.toml` files in `dir` and return the exact bytes read at open
    /// time in deterministic filename order.
    pub fn from_directory_with_bytes(
        dir: impl AsRef<Path>,
    ) -> ActuarialResult<(Self, LoadedMethodBytes)> {
        let dir = dir.as_ref();
        if !dir.is_dir() {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Valuation-method directory '{}' not found",
                dir.display()
            )));
        }
        let mut paths: Vec<PathBuf> = Vec::new();
        for entry in std::fs::read_dir(dir).map_err(|e| {
            ActuarialError::FlexibleProduct(format!(
                "Failed to read valuation-method directory '{}': {}",
                dir.display(),
                e
            ))
        })? {
            let entry = entry.map_err(|e| {
                ActuarialError::FlexibleProduct(format!(
                    "Error iterating '{}': {}",
                    dir.display(),
                    e
                ))
            })?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("toml") {
                paths.push(path);
            }
        }
        // Sort for deterministic load order (and deterministic error messages).
        paths.sort();

        let mut merged = Self::default();
        let mut recorded = Vec::with_capacity(paths.len());
        for path in paths {
            let bytes = std::fs::read(&path).map_err(|e| {
                ActuarialError::FlexibleProduct(format!(
                    "Failed to read valuation-method file '{}': {}",
                    path.display(),
                    e
                ))
            })?;
            let contents = std::str::from_utf8(&bytes).map_err(|e| {
                ActuarialError::FlexibleProduct(format!(
                    "Failed to read valuation-method file '{}': {}",
                    path.display(),
                    e
                ))
            })?;
            let file = Self::from_toml(contents)?;
            let mut method_names = Vec::with_capacity(file.methods.len());
            for mut entry in file.methods.into_values() {
                // `from_toml` already normalized, but call again so a future
                // direct caller of this loop can't sneak an un-normalized entry
                // past the merge.
                entry.normalize()?;
                method_names.push(entry.name.clone());
                merged.insert(entry)?;
            }
            method_names.sort();
            method_names.dedup();
            merged.sources.push(path.clone());
            recorded.push(ReadMethodFile {
                path,
                bytes,
                method_names,
            });
        }
        Ok((merged, recorded))
    }

    fn insert(&mut self, entry: ValuationMethodEntry) -> ActuarialResult<()> {
        let key = (entry.name.clone(), entry.effective_edition().to_string());
        if self.methods.contains_key(&key) {
            return match entry.edition {
                None => Err(ActuarialError::FlexibleProduct(format!(
                    "Duplicate valuation method name in library: '{}'",
                    entry.name
                ))),
                Some(ed) => Err(ActuarialError::FlexibleProduct(format!(
                    "Duplicate valuation method '{}' (edition '{}') in library",
                    entry.name, ed
                ))),
            };
        }
        self.methods.insert(key, entry);
        Ok(())
    }

    /// Resolve a method by logical `name` and optional `edition` (`REQ-101`):
    /// - `Some(ed)` resolves exact `(name, ed)` or fails naming available editions.
    /// - `None` resolves a single unversioned (`edition: None`) entry for `name`,
    ///   and fails with an explicit ambiguity error if `name` has only versioned
    ///   editions or multiple editions.
    pub fn resolve(
        &self,
        name: &str,
        edition: Option<&str>,
    ) -> ActuarialResult<&ValuationMethodEntry> {
        if let Some(ed) = edition {
            if let Some(entry) = self.methods.get(&(name.to_string(), ed.to_string())) {
                return Ok(entry);
            }
            let available: Vec<&str> = self
                .methods
                .iter()
                .filter(|((n, _), _)| n == name)
                .map(|((_, e), _)| e.as_str())
                .collect();
            return if available.is_empty() {
                Err(ActuarialError::FlexibleProduct(format!(
                    "Valuation method '{}' (edition '{}') is not in the method library. Known methods: {:?}",
                    name,
                    ed,
                    self.names()
                )))
            } else {
                Err(ActuarialError::FlexibleProduct(format!(
                    "Valuation method '{}' has no edition '{}' in the method library (available editions for '{}': {:?})",
                    name, ed, name, available
                )))
            };
        }

        let matches: Vec<&ValuationMethodEntry> = self
            .methods
            .iter()
            .filter(|((n, _), _)| n == name)
            .map(|(_, entry)| entry)
            .collect();
        match matches.as_slice() {
            [] => Err(ActuarialError::FlexibleProduct(format!(
                "Valuation method '{}' is not in the method library. Known methods: {:?}",
                name,
                self.names()
            ))),
            [single] if single.edition.is_none() => Ok(*single),
            _ => {
                let editions: Vec<&str> = matches.iter().map(|e| e.effective_edition()).collect();
                Err(ActuarialError::FlexibleProduct(format!(
                    "Valuation method '{}' requires an explicit edition (available editions: {:?}); \
                     specify `edition` on `[[valuation_rules]]` or `[[valuation_bases]]`",
                    name, editions
                )))
            }
        }
    }

    /// Look up an unversioned method by name (`edition == None`).
    pub fn get(&self, name: &str) -> Option<&ValuationMethodEntry> {
        self.resolve(name, None).ok()
    }

    /// Look up a method by exact `(name, edition)`.
    pub fn get_edition(&self, name: &str, edition: &str) -> Option<&ValuationMethodEntry> {
        self.methods.get(&(name.to_string(), edition.to_string()))
    }

    /// Number of `(name, edition)` entries in the library.
    pub fn len(&self) -> usize {
        self.methods.len()
    }

    /// True if the library has no methods.
    pub fn is_empty(&self) -> bool {
        self.methods.is_empty()
    }

    /// Distinct logical method names in deterministic order.
    pub fn names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.methods.keys().map(|(n, _)| n.as_str()).collect();
        names.sort();
        names.dedup();
        names
    }

    /// Source paths of the files used to build this library.
    pub fn sources(&self) -> &[PathBuf] {
        &self.sources
    }
}

/// Locate the default valuation-method library directory.
///
/// Resolution order:
///   1. `RIPS_METHODS_DIR` environment variable (absolute or CWD-relative).
///   2. `data/valuation-methods/` under the current working directory.
///
/// Returns `None` when no candidate directory exists. Callers treat that as
/// "use an empty library" so products with only inline methodology still
/// load. Engine binaries that already know their data-dir should call
/// [`method_library_dir_for`] instead so the library is resolved from the
/// same root as products and assumptions.
pub fn default_method_library_dir() -> Option<PathBuf> {
    if let Ok(env_dir) = std::env::var("RIPS_METHODS_DIR") {
        let p = PathBuf::from(env_dir);
        if p.is_dir() {
            return Some(p);
        }
    }
    let cwd_candidate = PathBuf::from("data/valuation-methods");
    if cwd_candidate.is_dir() {
        return Some(cwd_candidate);
    }
    None
}

/// Locate the valuation-method library for a given data-dir.
///
/// Resolution order:
///   1. `RIPS_METHODS_DIR` env var (absolute path or CWD-relative override).
///   2. `<data_dir>/valuation-methods/` — sibling of `<data_dir>/products/`.
///   3. `data/valuation-methods/` under the current working directory.
///
/// Returns `None` when nothing matches. Engine subcommands (which receive
/// `--data-dir` explicitly) should use this resolver so a worker invoked
/// from a different CWD still finds the right library.
pub fn method_library_dir_for(data_dir: &Path) -> Option<PathBuf> {
    if let Ok(env_dir) = std::env::var("RIPS_METHODS_DIR") {
        let p = PathBuf::from(env_dir);
        if p.is_dir() {
            return Some(p);
        }
    }
    let data_candidate = data_dir.join("valuation-methods");
    if data_candidate.is_dir() {
        return Some(data_candidate);
    }
    let cwd_candidate = PathBuf::from("data/valuation-methods");
    if cwd_candidate.is_dir() {
        return Some(cwd_candidate);
    }
    None
}

/// Load the default valuation-method library, falling back to an empty
/// library when the directory is absent. Logs via `tracing` when present
/// so run manifests can capture which library was loaded.
pub fn load_default_method_library() -> ActuarialResult<ValuationMethodLibrary> {
    match default_method_library_dir() {
        Some(dir) => {
            let lib = ValuationMethodLibrary::from_directory(&dir)?;
            tracing::info!(
                method_library_dir = %dir.display(),
                method_count = lib.len(),
                "loaded valuation method library",
            );
            Ok(lib)
        }
        None => Ok(ValuationMethodLibrary::empty()),
    }
}

/// Load the method library for a specific data-dir. Mirrors
/// [`load_default_method_library`] but resolves the library next to the
/// given data-dir first, so engine subcommands invoked from any CWD pick
/// up the right library.
pub fn load_method_library_for(data_dir: &Path) -> ActuarialResult<ValuationMethodLibrary> {
    let (lib, _, _) = load_method_library_for_with_bytes(data_dir)?;
    Ok(lib)
}

/// Open-time metadata and bytes read for one valuation-method TOML file (`#856`).
#[derive(Debug, Clone)]
pub struct ReadMethodFile {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    pub method_names: Vec<String>,
}

/// Raw valuation-method files read when loading method library TOML files.
pub type LoadedMethodBytes = Vec<ReadMethodFile>;

/// Loaded valuation-method library with optional resolved directory and open-time bytes.
pub type LoadedMethodLibrary = (ValuationMethodLibrary, Option<PathBuf>, LoadedMethodBytes);

/// Load the method library strictly from `<data_dir>/valuation-methods/` without
/// consulting `RIPS_METHODS_DIR` or falling back to the CWD (`#856`).
pub fn load_method_library_strict_in_dir_with_bytes(
    data_dir: &Path,
) -> ActuarialResult<LoadedMethodLibrary> {
    let dir = data_dir.join("valuation-methods");
    if dir.is_dir() {
        let (lib, recorded) = ValuationMethodLibrary::from_directory_with_bytes(&dir)?;
        tracing::info!(
            method_library_dir = %dir.display(),
            method_count = lib.len(),
            "loaded isolated valuation method library",
        );
        Ok((lib, Some(dir), recorded))
    } else {
        Ok((ValuationMethodLibrary::empty(), None, Vec::new()))
    }
}

/// Load the method library for `data_dir`, returning the resolved directory and
/// the exact bytes read for every TOML file at open time.
pub fn load_method_library_for_with_bytes(data_dir: &Path) -> ActuarialResult<LoadedMethodLibrary> {
    match method_library_dir_for(data_dir) {
        Some(dir) => {
            let (lib, recorded) = ValuationMethodLibrary::from_directory_with_bytes(&dir)?;
            tracing::info!(
                method_library_dir = %dir.display(),
                method_count = lib.len(),
                "loaded valuation method library",
            );
            Ok((lib, Some(dir), recorded))
        }
        None => Ok((ValuationMethodLibrary::empty(), None, Vec::new())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // **Phase 9.10** — Library entries are recipe-only. The pre-9.10
    // tests covered the legacy-fields shape and the dual-shape
    // (legacy + recipe) reconciliation logic; both have been removed.
    // The tests below cover the recipe-only contract.

    const SAMPLE: &str = r#"
[[methods]]
name = "stat_pv_paid_up_guaranteed_floored"
[methods.recipe]
reserve_formula = "pv_benefits_minus_pv_premiums"
projection_basis = "guaranteed"
[methods.recipe.valuation_premium]
kind = "paid_up"
[methods.recipe.floors]
stack = [{ kind = "zero" }]

[[methods]]
name = "best_estimate_pv_continue_current"
[methods.recipe]
reserve_formula = "pv_benefits_minus_pv_premiums"
projection_basis = "current"
[methods.recipe.valuation_premium]
kind = "continue"
"#;

    #[test]
    fn parse_sample_library() {
        let lib = ValuationMethodLibrary::from_toml(SAMPLE).unwrap();
        assert_eq!(lib.len(), 2);
        let m = lib.get("stat_pv_paid_up_guaranteed_floored").unwrap();
        let r = m.as_recipe();
        assert_eq!(r.reserve_formula, ReserveFormula::PvBenefitsMinusPvPremiums);
        assert_eq!(
            r.valuation_premium,
            crate::reserve_recipe::ValuationPremiumSpec::PaidUp
        );
        assert_eq!(r.projection_basis, InnerLoopBasis::Guaranteed);
        assert!(
            r.floors
                .stack
                .iter()
                .any(|f| matches!(f, crate::reserve_recipe::FloorKind::Zero))
        );
    }

    #[test]
    fn duplicate_names_error() {
        let dup = r#"
[[methods]]
name = "dup"
[methods.recipe]

[[methods]]
name = "dup"
[methods.recipe]
"#;
        let err = ValuationMethodLibrary::from_toml(dup).unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("Duplicate"));
        assert!(msg.contains("dup"));
    }

    #[test]
    fn missing_entry_returns_none() {
        let lib = ValuationMethodLibrary::from_toml(SAMPLE).unwrap();
        assert!(lib.get("does_not_exist").is_none());
    }

    #[test]
    fn defaults_apply_when_recipe_fields_omitted() {
        let toml = r#"
[[methods]]
name = "minimal"
[methods.recipe]
"#;
        let lib = ValuationMethodLibrary::from_toml(toml).unwrap();
        let m = lib.get("minimal").unwrap();
        let r = m.as_recipe();
        assert_eq!(
            r.valuation_premium,
            crate::reserve_recipe::ValuationPremiumSpec::Continue
        );
        assert_eq!(r.projection_basis, InnerLoopBasis::Guaranteed);
        assert!(r.floors.stack.is_empty());
        assert_eq!(r.reserve_formula, ReserveFormula::PvBenefitsMinusPvPremiums);
    }

    #[test]
    fn recipe_only_entry_with_two_tier_alpha_beta_parses() {
        let toml = r#"
[[methods]]
name = "ul_crvm_test"
[methods.recipe]
reserve_formula = "pv_benefits_minus_pv_premiums"
projection_basis = "guaranteed"

[methods.recipe.projections]
kind = "named"
paths = [
    { name = "at_issue", anchor = { kind = "at_issue" }, funding = { kind = "hybrid_seed" } },
    { name = "reprojected", anchor = { kind = "at_valuation" } },
]

[methods.recipe.valuation_premium]
kind = "two_tier_alpha_beta"
solve_against = "at_issue"

[methods.recipe.expense_allowance]
kind = "ul_crvm_1980"
"#;
        let lib = ValuationMethodLibrary::from_toml(toml).unwrap();
        let m = lib.get("ul_crvm_test").unwrap();
        let r = m.as_recipe();
        assert!(r.requires_at_issue_projection());
        assert!(r.requires_alpha_beta_solve());
        assert!(!r.is_identity_inner());
    }

    #[test]
    fn recipe_only_entry_round_trips_recipe() {
        let toml = r#"
[[methods]]
name = "via_recipe_only"
[methods.recipe]
projection_basis = "guaranteed"

[methods.recipe.projections]
kind = "named"
paths = [
    { name = "gmp_track", anchor = { kind = "at_issue" }, funding = { kind = "gmp_solve" } },
]

[methods.recipe.valuation_premium]
kind = "two_tier_alpha_beta"
solve_against = "gmp_track"

[methods.recipe.adequacy_ratio]
kind = "r_ratio_gmf_track"
gmf_path = "gmp_track"
"#;
        let lib = ValuationMethodLibrary::from_toml(toml).unwrap();
        let m = lib.get("via_recipe_only").unwrap();
        let r = m.as_recipe();
        match &r.adequacy_ratio {
            crate::reserve_recipe::AdequacyRatioSpec::RRatioGmfTrack { gmf_path } => {
                assert_eq!(gmf_path, "gmp_track");
            }
            _ => panic!("expected RRatioGmfTrack"),
        }
    }

    #[test]
    fn missing_recipe_block_is_a_parse_error() {
        // Phase 9.10 — `recipe` is a required field on
        // ValuationMethodEntry. An entry that omits it fails to parse.
        let toml = r#"
[[methods]]
name = "no_recipe"
"#;
        let err = ValuationMethodLibrary::from_toml(toml).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("recipe"),
            "expected missing-recipe parse error; got: {msg}"
        );
    }

    #[test]
    fn legacy_field_at_entry_level_is_unknown_field_error() {
        // Phase 9.10 — entry-level legacy fields (reserve_formula,
        // premium_treatment, projection_basis, floor_at_zero) were
        // stripped. Authoring them in TOML produces a clear unknown-field
        // error from serde's deny_unknown_fields.
        let toml = r#"
[[methods]]
name = "legacy_shape"
reserve_formula = "pv_benefits_minus_pv_premiums"
[methods.recipe]
"#;
        let err = ValuationMethodLibrary::from_toml(toml).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("reserve_formula") || msg.contains("unknown field"),
            "expected unknown-field error for entry-level reserve_formula; got: {msg}"
        );
    }

    #[test]
    fn load_rejects_flex_ul_method_with_dpa_offset() {
        // The r-ratio-vs-DPA guard must fire through normalize() at load,
        // not just when validate_flex_ul_offsets() is called in isolation.
        let toml = r#"
[[methods]]
name = "bad_flex_ul"
[methods.recipe]
[methods.recipe.adequacy_ratio]
kind = "r_ratio_gmf_track"
gmf_path = "gmp_track"
[methods.recipe.offsets]
stack = [{ kind = "deferred_premium_asset", modal_factor = { kind = "level_modal" } }]
"#;
        let err = ValuationMethodLibrary::from_toml(toml).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("bad_flex_ul") && msg.contains("RRatioGmfTrack"),
            "expected the flex-UL DPA guard to reject at load; got: {msg}"
        );
    }

    #[test]
    fn multi_edition_methods_coexist_reject_duplicates_and_guard_unversioned_ambiguity() {
        let versioned = r#"
[[methods]]
name = "vm20_ul_stat"
edition = "2025"
recipe = { projection_basis = "guaranteed", floors = { stack = [{ kind = "zero" }] } }
[[methods]]
name = "vm20_ul_stat"
edition = "2027"
recipe = { projection_basis = "current", floors = { stack = [{ kind = "fixed_amount", amount = 100.0 }] } }
"#;
        let lib = ValuationMethodLibrary::from_toml(versioned).unwrap();
        assert_eq!(lib.len(), 2);
        assert_eq!(lib.names(), vec!["vm20_ul_stat"]);
        assert_eq!(
            lib.resolve("vm20_ul_stat", Some("2025"))
                .unwrap()
                .recipe
                .projection_basis,
            InnerLoopBasis::Guaranteed
        );
        assert_eq!(
            lib.resolve("vm20_ul_stat", Some("2027"))
                .unwrap()
                .recipe
                .projection_basis,
            InnerLoopBasis::Current
        );
        assert!(lib.get("vm20_ul_stat").is_none());
        let ambig = lib.resolve("vm20_ul_stat", None).unwrap_err().to_string();
        assert!(
            ambig.contains("requires an explicit edition")
                && ambig.contains("2025")
                && ambig.contains("2027"),
            "got: {ambig}"
        );
        assert!(
            lib.resolve("vm20_ul_stat", Some("2026"))
                .unwrap_err()
                .to_string()
                .contains("no edition '2026'")
        );
        let dup_ed = format!(
            "{versioned}\n[[methods]]\nname = \"vm20_ul_stat\"\nedition = \"2027\"\n[methods.recipe]\n"
        );
        assert!(
            ValuationMethodLibrary::from_toml(&dup_ed)
                .unwrap_err()
                .to_string()
                .contains("Duplicate")
        );
    }
}
