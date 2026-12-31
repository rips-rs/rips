//! Formula catalog for the tracestore feature.
//!
//! Every `(field, basis, phase)` tuple the engine emits has a formula
//! template and structural input refs that are properties of the
//! *calculation step*, not of the row. The catalog stores exactly one
//! entry per tuple per engine version so the narrow
//! `policy_calculation_trace` ClickHouse table can drop the formula
//! columns entirely — readers join catalog + value table on
//! `(engine_version, field, basis, phase)` to reconstruct a full
//! `CalculationRecord`.
//!
//! **No database dependencies.** This module is purely data + serde +
//! filesystem, preserving the `actuarial-math` invariant.
//!
//! ## File layout
//!
//! ```text
//! data/calculation_formulas/{engine_version}/catalog.toml
//! ```
//!
//! Each entry in the TOML file corresponds to one unique
//! `(field, basis, phase)` key observed during a run at that engine
//! version. Entries are sorted alphabetically by `(field, basis, phase)`
//! so diffs are readable and deterministic.
//!
//! ## Atomicity
//!
//! Writes use the POSIX atomic-rename pattern:
//! 1. Serialize to a unique `.catalog.toml.<pid>.<seq>.tmp` file in the same directory.
//! 2. fsync the temp file.
//! 3. `rename(2)` to `catalog.toml`.
//!
//! Two concurrent runs of the same `engine_version` are safe: both
//! produce the same key set (same engine code), so the second rename
//! overwrites with byte-identical content. If key sets diverge (unusual),
//! a subsequent run will re-merge via [`Catalog::merge_with_existing`].

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::common::ProjectionBasis;
use crate::trace::record::{CyclePhase, InputSource};
use crate::{ActuarialError, ActuarialResult};

// ============================================================================
// StructuralInputRef
// ============================================================================

/// An [`crate::trace::record::InputRef`] with the per-row `value` field
/// elided. Captures only the structural / source-identification part so
/// the catalog can reconstruct which *kind* of input fed a formula
/// without carrying the per-row numeric value.
///
/// `source_kind` mirrors the `tag` of [`InputSource`]:
/// `"calc"`, `"assumption"`, `"inforce"`, `"scenario"`, `"state"`,
/// `"literal"`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StructuralInputRef {
    /// Placeholder name in the formula template (e.g. `"nar"`).
    pub name: String,
    /// Tag matching the [`InputSource`] discriminator.
    pub source_kind: String,
    /// For `source_kind = "calc"`: the field name of the referenced record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_field: Option<String>,
    /// For `source_kind = "assumption"`: the logical assumption group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_group: Option<String>,
    /// For `source_kind = "assumption"`: template for the key within the
    /// group. May contain `{attained_age}`, `{policy_year}`, etc.
    /// Populated from the resolved key at first emission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_key_template: Option<String>,
    /// For `source_kind = "scenario"`: the scenario identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenario_id: Option<String>,
    /// For `source_kind = "state"`, `"inforce"`, or `"scenario"`:
    /// the field name on the state/inforce/scenario record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_value_field: Option<String>,
    /// For `source_kind = "literal"`: the constant numeric value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_value: Option<f64>,
}

impl StructuralInputRef {
    /// Convert an [`crate::trace::record::InputRef`] into a
    /// `StructuralInputRef`, dropping the per-row `value` field.
    pub fn from_input_ref(ir: &crate::trace::record::InputRef) -> Self {
        match &ir.source {
            InputSource::Calc {
                policy_id: _,
                month: _,
                field,
            } => Self {
                name: ir.name.clone(),
                source_kind: "calc".to_string(),
                source_field: Some(field.clone()),
                source_group: None,
                source_key_template: None,
                scenario_id: None,
                source_value_field: None,
                source_value: None,
            },
            InputSource::Assumption { group, key } => Self {
                name: ir.name.clone(),
                source_kind: "assumption".to_string(),
                source_field: None,
                source_group: Some(group.clone()),
                // The key as emitted at first emission serves as the template —
                // per-row coordinates (age, year) are baked in at emit time.
                source_key_template: Some(key.clone()),
                scenario_id: None,
                source_value_field: None,
                source_value: None,
            },
            InputSource::Inforce { field } => Self {
                name: ir.name.clone(),
                source_kind: "inforce".to_string(),
                source_field: None,
                source_group: None,
                source_key_template: None,
                scenario_id: None,
                source_value_field: Some(field.clone()),
                source_value: None,
            },
            InputSource::Scenario { scenario_id, field } => Self {
                name: ir.name.clone(),
                source_kind: "scenario".to_string(),
                source_field: None,
                source_group: None,
                source_key_template: None,
                scenario_id: Some(scenario_id.clone()),
                source_value_field: Some(field.clone()),
                source_value: None,
            },
            InputSource::State { field } => Self {
                name: ir.name.clone(),
                source_kind: "state".to_string(),
                source_field: None,
                source_group: None,
                source_key_template: None,
                scenario_id: None,
                source_value_field: Some(field.clone()),
                source_value: None,
            },
            InputSource::Literal => Self {
                name: ir.name.clone(),
                source_kind: "literal".to_string(),
                source_field: None,
                source_group: None,
                source_key_template: None,
                scenario_id: None,
                source_value_field: None,
                source_value: Some(ir.value),
            },
        }
    }
}

// ============================================================================
// FormulaCatalogEntry
// ============================================================================

/// One row in the formula catalog: the formula template and structural
/// inputs for a `(field, basis, phase)` triple at a specific engine version.
///
/// Serialized as a TOML `[[entry]]` block in the catalog file. Sorted
/// alphabetically by `(field, basis, phase)` in the file for diffability.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormulaCatalogEntry {
    /// The `CalculationRecord.field` name (e.g. `"coi_charge"`).
    pub field: String,
    /// The projection basis that produced this field.
    pub basis: ProjectionBasis,
    /// The cycle phase that produced this field.
    pub phase: CyclePhase,
    /// Formula template with `{name}` placeholders. Empty string for
    /// leaf records (values drawn from state/assumptions/scenarios with
    /// no computation step).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub formula_template: String,
    /// Structural inputs — one per placeholder in `formula_template`.
    /// Empty for pure leaves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub structural_inputs: Vec<StructuralInputRef>,
    /// Optional free-form note (e.g. "NLG active — lapse rate overridden
    /// to 0"). Empty string when no note was emitted.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note_template: String,
}

// ============================================================================
// Catalog
// ============================================================================

/// An in-memory formula catalog for one engine version, loadable from
/// and persistable to TOML.
///
/// The TOML file uses `[[entry]]` array-of-tables syntax so entries are
/// human-readable and diffable.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Catalog {
    /// All entries for this engine version, sorted by `(field, basis,
    /// phase)` before persistence so diffs are stable.
    #[serde(rename = "entry", default)]
    pub entries: Vec<FormulaCatalogEntry>,
}

impl Catalog {
    /// Find the entry for a given `(field, basis, phase)` triple.
    /// Returns `None` when the triple has no catalog entry (normal for
    /// engine versions that predate the tracestore feature).
    pub fn find(
        &self,
        field: &str,
        basis: ProjectionBasis,
        phase: CyclePhase,
    ) -> Option<&FormulaCatalogEntry> {
        self.entries
            .iter()
            .find(|e| e.field == field && e.basis == basis && e.phase == phase)
    }

    /// Load the catalog for the given engine version from the standard
    /// path: `data/calculation_formulas/{engine_version}/catalog.toml`.
    ///
    /// Returns an error when the file is absent or unparseable.
    pub fn load_for_version(engine_version: &str) -> ActuarialResult<Self> {
        let path = catalog_path(engine_version);
        Self::load_from_path(&path)
    }

    /// Load the catalog from an explicit file path.
    pub fn load_from_path(path: &Path) -> ActuarialResult<Self> {
        let toml_str = std::fs::read_to_string(path)?;
        toml::from_str(&toml_str).map_err(|e| ActuarialError::Validation(e.to_string()))
    }

    /// Merge `self` with the existing on-disk catalog for `engine_version`
    /// (if present), then write the result atomically.
    ///
    /// Merge rules:
    /// - Existing keys (on disk) win on collision (first-write-wins across
    ///   concurrent runs of the same engine version).
    /// - New keys in `self` not present on disk are appended.
    /// - After merging, entries are sorted by `(field, basis, phase)`.
    ///
    /// If the on-disk catalog doesn't exist yet, `self` is written as-is.
    pub fn merge_and_write_for_version(&self, engine_version: &str) -> ActuarialResult<()> {
        let path = catalog_path(engine_version);
        let parent = path.parent().expect("catalog path always has parent dir");
        std::fs::create_dir_all(parent)?;
        self.merge_and_write_to_path(&path)
    }

    /// Merge `self` with an existing catalog at `path` (if present) and
    /// write atomically. Exposed for tests that supply a temp directory.
    ///
    /// Only defaults to an empty catalog when `path` does not exist
    /// (`ErrorKind::NotFound`). Corrupted TOML or unreadable files fail loudly
    /// rather than silently wiping the on-disk catalog.
    pub fn merge_and_write_to_path(&self, path: &Path) -> ActuarialResult<()> {
        let existing = match Self::load_from_path(path) {
            Ok(cat) => cat,
            Err(ActuarialError::Io(ref io_err))
                if io_err.kind() == std::io::ErrorKind::NotFound =>
            {
                Catalog::default()
            }
            Err(e) => return Err(e),
        };

        let merged = merge_catalogs(existing, self);
        merged.write_to_path(path)
    }

    /// Write this catalog atomically to `path` using the POSIX
    /// write-tmp → fsync → rename pattern.
    ///
    /// Uses a unique per-write temp filename in the same directory as `path`
    /// so concurrent runs never clobber each other's temp file and the rename
    /// remains same-filesystem (POSIX atomic).
    pub fn write_to_path(&self, path: &Path) -> ActuarialResult<()> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};

        static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

        let toml_str =
            toml::to_string_pretty(self).map_err(|e| ActuarialError::Validation(e.to_string()))?;

        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("catalog.toml");
        let pid = std::process::id();
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{file_name}.{pid}.{seq}.tmp"));

        let write_result = (|| -> std::io::Result<()> {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            f.write_all(toml_str.as_bytes())?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }

        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    /// Sort entries in-place by `(field, basis, phase)` using static variant
    /// names so the TOML file has a deterministic, diff-friendly order without
    /// heap allocations inside the comparator.
    pub fn sort_entries(&mut self) {
        self.entries.sort_by(|a, b| {
            a.field
                .cmp(&b.field)
                .then_with(|| a.basis.as_str().cmp(b.basis.as_str()))
                .then_with(|| a.phase.as_str().cmp(b.phase.as_str()))
        });
    }
}

// ============================================================================
// Merge helper
// ============================================================================

/// Merge `incoming` into `base`, returning a new sorted `Catalog`.
///
/// Existing keys in `base` win on collision (first-write-wins across
/// concurrent runs of the same engine version). New keys in `incoming`
/// not present in `base` are appended.
pub fn merge_catalogs(mut base: Catalog, incoming: &Catalog) -> Catalog {
    use std::collections::HashSet;

    let mut seen: HashSet<(String, ProjectionBasis, CyclePhase)> = base
        .entries
        .iter()
        .map(|e| (e.field.clone(), e.basis, e.phase))
        .collect();
    for entry in &incoming.entries {
        if seen.insert((entry.field.clone(), entry.basis, entry.phase)) {
            base.entries.push(entry.clone());
        }
    }
    base.sort_entries();
    base
}

// ============================================================================
// Path helper
// ============================================================================

/// Standard path for the formula catalog of a given engine version.
///
/// `data/calculation_formulas/{engine_version}/catalog.toml`
pub fn catalog_path(engine_version: &str) -> PathBuf {
    PathBuf::from("data")
        .join("calculation_formulas")
        .join(engine_version)
        .join("catalog.toml")
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::ProjectionBasis;
    use crate::trace::record::{CalculationRecord, CyclePhase, InputRef};

    fn sample_entry(field: &str, basis: ProjectionBasis, phase: CyclePhase) -> FormulaCatalogEntry {
        FormulaCatalogEntry {
            field: field.to_string(),
            basis,
            phase,
            formula_template: if field == "coi_charge" {
                "coi_charge = {nar} * {coi_rate} / {scale}".to_string()
            } else {
                String::new()
            },
            structural_inputs: if field == "coi_charge" {
                vec![
                    StructuralInputRef {
                        name: "nar".to_string(),
                        source_kind: "calc".to_string(),
                        source_field: Some("net_amount_at_risk".to_string()),
                        source_group: None,
                        source_key_template: None,
                        scenario_id: None,
                        source_value_field: None,
                        source_value: None,
                    },
                    StructuralInputRef {
                        name: "coi_rate".to_string(),
                        source_kind: "assumption".to_string(),
                        source_field: None,
                        source_group: Some("coi".to_string()),
                        source_key_template: Some("age_45_year_12".to_string()),
                        scenario_id: None,
                        source_value_field: None,
                        source_value: None,
                    },
                    StructuralInputRef {
                        name: "scale".to_string(),
                        source_kind: "literal".to_string(),
                        source_field: None,
                        source_group: None,
                        source_key_template: None,
                        scenario_id: None,
                        source_value_field: None,
                        source_value: Some(1000.0),
                    },
                ]
            } else {
                vec![]
            },
            note_template: String::new(),
        }
    }

    fn sample_catalog() -> Catalog {
        Catalog {
            entries: vec![
                sample_entry(
                    "coi_charge",
                    ProjectionBasis::Current,
                    CyclePhase::DeductCoi,
                ),
                sample_entry(
                    "premium",
                    ProjectionBasis::Current,
                    CyclePhase::ApplyPremium,
                ),
            ],
        }
    }

    // ── T-4.4: TOML serde round-trip ─────────────────────────────────────
    #[test]
    fn catalog_serde_round_trip_via_toml() {
        let cat = sample_catalog();
        let s = toml::to_string_pretty(&cat).expect("serialize");
        let back: Catalog = toml::from_str(&s).expect("deserialize");
        assert_eq!(cat, back);
    }

    #[test]
    fn catalog_find_by_key() {
        let cat = sample_catalog();
        let found = cat.find(
            "coi_charge",
            ProjectionBasis::Current,
            CyclePhase::DeductCoi,
        );
        assert!(found.is_some());
        assert_eq!(found.unwrap().field, "coi_charge");

        let not_found = cat.find(
            "coi_charge",
            ProjectionBasis::Guaranteed,
            CyclePhase::DeductCoi,
        );
        assert!(not_found.is_none());
    }

    #[test]
    fn structural_input_ref_strips_value_from_calc_input_ref() {
        let ir = InputRef::calc("nar", 12345.67, "p1", 87, "naar");
        let sr = StructuralInputRef::from_input_ref(&ir);
        assert_eq!(sr.name, "nar");
        assert_eq!(sr.source_kind, "calc");
        assert_eq!(sr.source_field.as_deref(), Some("naar"));
        // value is gone — StructuralInputRef has no value field
    }

    #[test]
    fn structural_input_ref_from_assumption() {
        let ir = InputRef::assumption("coi_rate", 0.00123, "coi", "age_45_year_12");
        let sr = StructuralInputRef::from_input_ref(&ir);
        assert_eq!(sr.source_kind, "assumption");
        assert_eq!(sr.source_group.as_deref(), Some("coi"));
        assert_eq!(sr.source_key_template.as_deref(), Some("age_45_year_12"));
    }

    #[test]
    fn structural_input_ref_from_literal() {
        let ir = InputRef::literal("scale", 1000.0);
        let sr = StructuralInputRef::from_input_ref(&ir);
        assert_eq!(sr.source_kind, "literal");
        assert_eq!(sr.source_value, Some(1000.0));
    }

    #[test]
    fn structural_input_ref_from_state() {
        let ir = InputRef::state("av", 50000.0, "account_value");
        let sr = StructuralInputRef::from_input_ref(&ir);
        assert_eq!(sr.source_kind, "state");
        assert_eq!(sr.source_value_field.as_deref(), Some("account_value"));
    }

    #[test]
    fn structural_input_ref_from_inforce() {
        let ir = InputRef::inforce("face", 500_000.0, "face_amount");
        let sr = StructuralInputRef::from_input_ref(&ir);
        assert_eq!(sr.source_kind, "inforce");
        assert_eq!(sr.source_value_field.as_deref(), Some("face_amount"));
    }

    // ── T-4.4: write/load round-trip ─────────────────────────────────────
    #[test]
    fn catalog_write_then_load_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("catalog.toml");
        let cat = sample_catalog();
        cat.write_to_path(&path).expect("write");
        let loaded = Catalog::load_from_path(&path).expect("load");
        assert_eq!(cat, loaded);
    }

    // ── T-4.5: atomic-rename test (Unix only — relies on inode semantics) ──
    #[test]
    #[cfg(unix)]
    fn catalog_write_uses_atomic_rename() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("catalog.toml");
        let tmp = dir.path().join("catalog.toml.tmp");

        // Pre-populate target so we can verify rename happened (inode changes).
        std::fs::write(&target, "stale content").expect("write stale");
        let stale_inode = std::fs::metadata(&target).expect("stat").ino();

        let cat = sample_catalog();
        cat.write_to_path(&target).expect("atomic write");

        // tmp file should not exist after successful rename
        assert!(!tmp.exists(), "tmp file should be gone after rename");
        // target inode should differ from stale (rename replaces the inode)
        let new_inode = std::fs::metadata(&target).expect("stat new").ino();
        assert_ne!(
            new_inode, stale_inode,
            "inode should change after atomic rename"
        );
    }

    // ── T-4.9: catalog merge preserves existing keys ──────────────────────
    #[test]
    fn catalog_merge_preserves_existing_keys() {
        let mut cat1 = Catalog::default();
        cat1.entries.push(sample_entry(
            "coi_charge",
            ProjectionBasis::Current,
            CyclePhase::DeductCoi,
        ));

        let mut cat2 = Catalog::default();
        cat2.entries.push(sample_entry(
            "premium",
            ProjectionBasis::Current,
            CyclePhase::ApplyPremium,
        ));

        let merged = merge_catalogs(cat1, &cat2);
        assert_eq!(merged.entries.len(), 2, "both keys should be present");
        assert!(
            merged
                .find(
                    "coi_charge",
                    ProjectionBasis::Current,
                    CyclePhase::DeductCoi
                )
                .is_some()
        );
        assert!(
            merged
                .find(
                    "premium",
                    ProjectionBasis::Current,
                    CyclePhase::ApplyPremium
                )
                .is_some()
        );
    }

    #[test]
    fn catalog_merge_on_disk_wins_collision() {
        // On-disk (base) version of coi_charge has formula "OLD"
        let mut base = Catalog::default();
        base.entries.push(FormulaCatalogEntry {
            field: "coi_charge".to_string(),
            basis: ProjectionBasis::Current,
            phase: CyclePhase::DeductCoi,
            formula_template: "OLD".to_string(),
            structural_inputs: vec![],
            note_template: String::new(),
        });

        // Incoming version has formula "NEW"
        let mut incoming = Catalog::default();
        incoming.entries.push(FormulaCatalogEntry {
            field: "coi_charge".to_string(),
            basis: ProjectionBasis::Current,
            phase: CyclePhase::DeductCoi,
            formula_template: "NEW".to_string(),
            structural_inputs: vec![],
            note_template: String::new(),
        });

        let merged = merge_catalogs(base, &incoming);
        assert_eq!(merged.entries.len(), 1);
        // On-disk wins
        assert_eq!(merged.entries[0].formula_template, "OLD");
    }

    #[test]
    fn merge_and_write_to_path_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("catalog.toml");

        let mut cat1 = Catalog::default();
        cat1.entries.push(sample_entry(
            "coi_charge",
            ProjectionBasis::Current,
            CyclePhase::DeductCoi,
        ));
        cat1.merge_and_write_to_path(&path).expect("write cat1");

        let mut cat2 = Catalog::default();
        cat2.entries.push(sample_entry(
            "premium",
            ProjectionBasis::Current,
            CyclePhase::ApplyPremium,
        ));
        cat2.merge_and_write_to_path(&path)
            .expect("write cat2 merge");

        let final_cat = Catalog::load_from_path(&path).expect("load final");
        assert_eq!(final_cat.entries.len(), 2, "both keys should survive merge");
    }

    // ── Verify structural inputs built from CalculationRecord.inputs ──────
    #[test]
    fn structural_inputs_built_from_calc_record_inputs() {
        let record = CalculationRecord::derived(
            "1001",
            87,
            "coi_charge",
            248.08,
            CyclePhase::DeductCoi,
            ProjectionBasis::Current,
            "coi_charge = {nar} * {coi_rate} / {scale}",
            vec![
                InputRef::calc("nar", 201_687.56, "1001", 87, "net_amount_at_risk"),
                InputRef::assumption("coi_rate", 0.00123, "coi", "age_45_year_12"),
                InputRef::literal("scale", 1000.0),
            ],
        );

        let srefs: Vec<_> = record
            .inputs
            .iter()
            .map(StructuralInputRef::from_input_ref)
            .collect();
        assert_eq!(srefs.len(), 3);
        assert_eq!(srefs[0].source_kind, "calc");
        assert_eq!(srefs[1].source_kind, "assumption");
        assert_eq!(srefs[2].source_kind, "literal");
        assert_eq!(srefs[2].source_value, Some(1000.0));
    }

    #[test]
    fn merge_and_write_fails_loud_on_corrupted_catalog_instead_of_clobbering() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("catalog.toml");
        let corrupt = "[[entry]\nnot valid toml ====\n";
        std::fs::write(&path, corrupt).expect("write corrupt file");

        let mut cat = Catalog::default();
        cat.entries.push(sample_entry(
            "coi_charge",
            ProjectionBasis::Current,
            CyclePhase::DeductCoi,
        ));
        let err = cat
            .merge_and_write_to_path(&path)
            .expect_err("corrupted catalog must fail instead of silently wiping");
        assert!(matches!(err, ActuarialError::Validation(_)), "{err:?}");
        // Original corrupted file must remain untouched (not overwritten).
        assert_eq!(std::fs::read_to_string(&path).unwrap(), corrupt);
    }

    #[test]
    fn write_to_path_concurrent_writes_leave_no_tmp_files_and_valid_toml() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = std::sync::Arc::new(dir.path().join("catalog.toml"));

        std::thread::scope(|s| {
            for i in 0..8 {
                let p = std::sync::Arc::clone(&path);
                s.spawn(move || {
                    let mut cat = Catalog::default();
                    cat.entries.push(sample_entry(
                        &format!("field_{i}"),
                        ProjectionBasis::Current,
                        CyclePhase::DeductCoi,
                    ));
                    cat.write_to_path(&p).expect("concurrent write ok");
                });
            }
        });

        let loaded = Catalog::load_from_path(&path).expect("valid final catalog");
        assert_eq!(loaded.entries.len(), 1);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "expected no leftover tmp files, found {leftovers:?}"
        );
    }
}
