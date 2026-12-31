//! Building `RunManifest` inputs from Universal Life product and assumption
//! TOML.
//!
//! Split out of `common::manifest` by `spec/separate-flexible-crate` Task 4,
//! along the line between *what the audit record is* and *what reads UL files to
//! populate it*.
//!
//! The record types stay in `common`: `RunManifest`, `ResolvedBundleRef`,
//! `ManifestInputs` and their serde. They are format-agnostic — hashes,
//! identifiers and dates — and `common` cannot depend on the UL engine. What
//! lives here are the readers that walk `data/products/*.toml` and
//! `data/assumptions/*.toml`, which necessarily name UL types.
//!
//! `resolved_bundle_ref_from_registry` is a free function rather than the
//! inherent `ResolvedBundleRef::from_registry` it replaces: an inherent impl has
//! to live in the crate that defines the type, and that type stays in
//! `actuarial-math`.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use chrono::NaiveDate;

use crate::assumption_bundle::AssumptionBundle;
use crate::product_config::ProductConfigFile;
use crate::valuation_assumptions::{
    AdjustmentTypeConfig, AssumptionSource, MortalityAdjustmentConfig,
};
use actuarial_math::common::lineage::{ComponentReference, TableLineage, TableLineageBuilder};
use actuarial_math::common::manifest::{
    BundleSourceTag, ManifestInputs, ResolvedBundleRef, hash_directory, sha256_hex,
};
use actuarial_math::{ActuarialError, ActuarialResult};

/// One resolved (product basis → assumption bundle) record.
///
/// Produced by [`resolve_product_bundles`]: scanning `data/products/*.toml`
/// and matching each non-binding `[[valuation_bases]]` entry's
/// `assumption_set` to a bundle file under `data/assumptions/use-cases/`.
/// Shared by the `inspect` portal bridge and the run-manifest builder so
/// both derive group / lineage / hash data from a single scan.
pub struct ResolvedProductBundle {
    /// Product id — the portal group key and the manifest lineage key prefix.
    pub product_id: String,
    /// Product TOML file name (e.g. `"ul_standard.toml"`).
    pub product_file_name: String,
    /// Basis name from the `[[valuation_bases]]` entry (e.g. `"statutory"`).
    pub basis_name: String,
    /// Resolved bundle id (the basis entry's `assumption_set`).
    pub bundle_id: String,
    /// Hash-map key for the bundle file, e.g.
    /// `"assumptions/use-cases/ul_standard_statutory_2025Q1.toml"`.
    pub bundle_rel_path: String,
    /// SHA-256 of the bundle file (empty when the file was not hashed).
    pub bundle_file_hash: String,
    /// The parsed bundle.
    pub bundle: AssumptionBundle,
}

/// Parse all `data_dir/products/*.toml` files once in deterministic filename order.
fn load_product_configs(data_dir: &Path) -> ActuarialResult<Vec<(String, ProductConfigFile)>> {
    let mut products = Vec::new();
    let products_dir = data_dir.join("products");
    if products_dir.is_dir() {
        let mut sorted = Vec::new();
        for entry in std::fs::read_dir(&products_dir)? {
            let entry = entry?;
            if entry.path().extension().is_some_and(|ext| ext == "toml") {
                sorted.push(entry);
            }
        }
        sorted.sort_by_key(|e| e.file_name());
        for entry in sorted {
            let path = entry.path();
            let config = ProductConfigFile::from_file(&path).map_err(|e| {
                ActuarialError::Validation(format!(
                    "Failed to load product config '{}': {e}",
                    path.display()
                ))
            })?;
            let product_file_name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            products.push((product_file_name, config));
        }
    }
    Ok(products)
}

/// Scan `data/products/*.toml` and resolve every non-binding valuation
/// basis to its assumption bundle under `data/assumptions/use-cases/`.
///
/// Binding-only bases (aux deficiency bindings — see
/// `ValuationBasisConfig::is_binding_only`) and bases without an
/// `assumption_set` are skipped. Malformed product or assumption-bundle TOML
/// files fail loudly with [`ActuarialError::Validation`] rather than being
/// silently omitted. A basis whose `assumption_set` does not match any loaded
/// bundle is logged and omitted.
///
/// `file_hashes` is the map from [`hash_directory`] (relative path → hash).
/// Products are walked in filename order, bases in declaration order, so
/// the output is deterministic.
pub fn resolve_product_bundles(
    data_dir: &Path,
    file_hashes: &BTreeMap<String, String>,
) -> ActuarialResult<Vec<ResolvedProductBundle>> {
    let products = load_product_configs(data_dir)?;
    resolve_product_bundles_from_products(data_dir, &products, file_hashes)
}

fn resolve_product_bundles_from_products(
    data_dir: &Path,
    products: &[(String, ProductConfigFile)],
    file_hashes: &BTreeMap<String, String>,
) -> ActuarialResult<Vec<ResolvedProductBundle>> {
    // 1. Index every bundle in use-cases/ by its bundle_id.
    let mut by_id: HashMap<String, (AssumptionBundle, String, String)> = HashMap::new();
    let uc_dir = data_dir.join("assumptions").join("use-cases");
    if uc_dir.is_dir() {
        let mut sorted = Vec::new();
        for entry in std::fs::read_dir(&uc_dir)? {
            sorted.push(entry?);
        }
        sorted.sort_by_key(|e| e.file_name());
        for entry in sorted {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "toml") {
                let bundle = AssumptionBundle::from_file(&path).map_err(|e| {
                    ActuarialError::Validation(format!(
                        "Failed to load assumption bundle '{}': {e}",
                        path.display()
                    ))
                })?;
                let file_name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                let rel = format!("assumptions/use-cases/{file_name}");
                let hash = file_hashes.get(&rel).cloned().unwrap_or_default();
                by_id.insert(bundle.bundle_id.clone(), (bundle, rel, hash));
            }
        }
    }

    // 2. Walk already-parsed products; resolve each non-binding basis to its bundle.
    let mut out = Vec::new();
    for (product_file_name, config) in products {
        let product_id = config.product.product_id.clone();
        for basis in &config.valuation_bases {
            if basis.is_binding_only() {
                continue;
            }
            let Some(set) = basis.assumption_set.as_ref() else {
                continue;
            };
            match by_id.get(set) {
                Some((bundle, rel, hash)) => out.push(ResolvedProductBundle {
                    product_id: product_id.clone(),
                    product_file_name: product_file_name.clone(),
                    basis_name: basis.name.clone(),
                    bundle_id: set.clone(),
                    bundle_rel_path: rel.clone(),
                    bundle_file_hash: hash.clone(),
                    bundle: bundle.clone(),
                }),
                None => tracing::warn!(
                    bundle_id = %set,
                    product = %product_id,
                    basis = %basis.name,
                    "resolve_product_bundles: assumption bundle not found; basis omitted"
                ),
            }
        }
    }
    Ok(out)
}

/// Build a `TableLineage` for a single `(group, basis)` from an
/// [`AssumptionBundle`](crate::assumption_bundle::AssumptionBundle).
pub fn build_lineage_for_bundle(
    group: &str,
    basis_name: &str,
    bundle: &crate::assumption_bundle::AssumptionBundle,
    base_table_file_hash: Option<&str>,
) -> TableLineage {
    let adjustments = bundle.effective_mortality_adjustments();
    build_lineage_from_parts(
        group,
        basis_name,
        &bundle.mortality.table,
        &adjustments,
        bundle.mortality.adjustment_order,
        base_table_file_hash,
    )
}

fn build_lineage_from_parts(
    group: &str,
    basis_name: &str,
    mortality_table: &str,
    mortality_adjustments: &[MortalityAdjustmentConfig],
    adjustment_order: crate::valuation_assumptions::AdjustmentOrderConfig,
    base_table_file_hash: Option<&str>,
) -> TableLineage {
    let lineage_name = format!("{}:{}", group, basis_name);
    let mut builder = TableLineageBuilder::new(&lineage_name);

    // Base table reference with file content hash as metadata
    let mut base_ref = ComponentReference::new(mortality_table, mortality_table, None);
    if let Some(hash) = base_table_file_hash {
        base_ref = base_ref.with_metadata("file_hash", hash);
    }
    builder = builder.base(base_ref);

    // Add mortality adjustments in order
    for adj in mortality_adjustments {
        let adj_ref = build_adjustment_reference(adj);
        match adj.adj_type {
            AdjustmentTypeConfig::OverallFactor
            | AdjustmentTypeConfig::AgeGroupFactors
            | AdjustmentTypeConfig::PolicyYearFactors => {
                builder = builder.add_multiplicative(adj_ref);
            }
            AdjustmentTypeConfig::AdditiveConstant | AdjustmentTypeConfig::PolicyYearOffsets => {
                builder = builder.add_additive(adj_ref);
            }
        }
    }

    // Set adjustment order
    builder = builder.adjustment_order(adjustment_order.to_adjustment_order());

    builder.build()
}

/// Build a `ComponentReference` from a `MortalityAdjustmentConfig`.
pub fn build_adjustment_reference(adj: &MortalityAdjustmentConfig) -> ComponentReference {
    let id = format!("adj:{}", adj.name.to_lowercase().replace(' ', "_"));
    let mut comp = ComponentReference::new(&id, &adj.name, None);

    match adj.adj_type {
        AdjustmentTypeConfig::OverallFactor => {
            comp = comp.with_metadata("type", "overall_factor");
            if let Some(v) = adj.value {
                comp = comp.with_metadata("value", format!("{}", v));
            }
        }
        AdjustmentTypeConfig::AdditiveConstant => {
            comp = comp.with_metadata("type", "additive_constant");
            if let Some(v) = adj.value {
                comp = comp.with_metadata("value", format!("{}", v));
            }
        }
        AdjustmentTypeConfig::AgeGroupFactors => {
            comp = comp.with_metadata("type", "age_group_factors");
            if let Some(ref ranges) = adj.ranges {
                comp = comp.with_metadata("range_count", format!("{}", ranges.len()));
            }
        }
        AdjustmentTypeConfig::PolicyYearOffsets => {
            comp = comp.with_metadata("type", "policy_year_offsets");
            if let Some(ref offsets) = adj.offsets {
                comp = comp.with_metadata("offset_count", format!("{}", offsets.len()));
            }
        }
        AdjustmentTypeConfig::PolicyYearFactors => {
            comp = comp.with_metadata("type", "policy_year_factors");
            if let Some(ref factors) = adj.factors {
                comp = comp.with_metadata("factor_count", format!("{}", factors.len()));
            }
        }
    }

    comp
}

// ============================================================================
// Run manifest
// ============================================================================

impl From<AssumptionSource> for BundleSourceTag {
    fn from(src: AssumptionSource) -> Self {
        match src {
            AssumptionSource::Production => Self::Production,
            AssumptionSource::Local => Self::Local,
        }
    }
}

/// Hash only the manifest-relevant subdirectories of `data_dir`
/// (`products/`, `tables/`, and `assumptions/use-cases/`) so large unrelated
/// directories such as `data/contracts/` and `data/calculation_formulas/` are
/// not read and SHA-256 hashed on every run.
fn hash_manifest_subdirs(data_dir: &Path) -> ActuarialResult<BTreeMap<String, String>> {
    let mut all_hashes = BTreeMap::new();
    for subdir in ["products", "tables", "assumptions/use-cases"] {
        let dir = data_dir.join(subdir);
        if dir.is_dir() {
            let sub_hashes = hash_directory(&dir)?;
            for (rel, hash) in sub_hashes {
                all_hashes.insert(format!("{subdir}/{rel}"), hash);
            }
        }
    }
    Ok(all_hashes)
}

/// Scan a data directory, compute all hashes and lineage fingerprints.
///
/// Expects the standard layout: `data_dir/products/*.toml`, `data_dir/assumptions/*.toml`,
/// `data_dir/tables/<subdir>/*.csv`.
pub fn build_manifest_inputs(data_dir: &Path) -> ActuarialResult<ManifestInputs> {
    let all_hashes = hash_manifest_subdirs(data_dir)?;

    // Parse product TOMLs once and reuse across product_hashes + bundle resolution.
    let parsed_products = load_product_configs(data_dir)?;
    let mut product_hashes = BTreeMap::new();
    for (product_file_name, config) in &parsed_products {
        let rel_key = format!("products/{product_file_name}");
        if let Some(hash) = all_hashes.get(&rel_key) {
            product_hashes.insert(config.product.product_id.clone(), hash.clone());
        }
    }

    // Assumption hashes + lineage fingerprints
    let mut assumption_hashes = BTreeMap::new();
    let mut lineage_fingerprints = BTreeMap::new();

    // Rate table hashes (needed for lineage base table file hash lookup)
    let mut rate_table_hashes = BTreeMap::new();
    // Also build a map from table logical name -> file hash for lineage
    let mut table_name_to_hash: BTreeMap<String, String> = BTreeMap::new();

    let tables_dir = data_dir.join("tables");
    if tables_dir.is_dir()
        && let Ok(subdirs) = std::fs::read_dir(&tables_dir)
    {
        let mut subdirs: Vec<_> = subdirs.filter_map(|e| e.ok()).collect();
        subdirs.sort_by_key(|e| e.file_name());

        for subdir in subdirs {
            if !subdir.path().is_dir() {
                continue;
            }
            let subdir_name = subdir.file_name().to_string_lossy().to_string();

            if let Ok(csvs) = std::fs::read_dir(subdir.path()) {
                let mut csvs: Vec<_> = csvs
                    .filter_map(|e| e.ok())
                    .filter(|e| e.path().extension().is_some_and(|ext| ext == "csv"))
                    .collect();
                csvs.sort_by_key(|e| e.file_name());

                for csv_entry in csvs {
                    let csv_path = csv_entry.path();
                    let file_name = csv_path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    let table_name = csv_path
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();

                    let rel_key = format!("tables/{}/{}", subdir_name, file_name);
                    if let Some(hash) = all_hashes.get(&rel_key) {
                        rate_table_hashes.insert(rel_key, hash.clone());
                        table_name_to_hash.insert(table_name, hash.clone());
                    }
                }
            }
        }
    }

    // Assumption-bundle hashes + lineage fingerprints (Step 6: sourced from
    // product → use-cases bundle resolution rather than legacy multi-basis
    // files). `assumption_hashes` is keyed by bundle_id; `lineage_fingerprints`
    // by "{product_id}:{basis}". A bundle shared by two products resolves to
    // the same id+hash, so the repeated insert is idempotent.
    for rpb in resolve_product_bundles_from_products(data_dir, &parsed_products, &all_hashes)? {
        assumption_hashes.insert(rpb.bundle_id.clone(), rpb.bundle_file_hash.clone());

        let base_hash = table_name_to_hash.get(&rpb.bundle.mortality.table);
        let lineage = build_lineage_for_bundle(
            &rpb.product_id,
            &rpb.basis_name,
            &rpb.bundle,
            base_hash.map(|s| s.as_str()),
        );
        let key = format!("{}:{}", rpb.product_id, rpb.basis_name);
        lineage_fingerprints.insert(key, lineage.fingerprint().to_string());
    }

    Ok(ManifestInputs {
        product_hashes,
        assumption_hashes,
        rate_table_hashes,
        lineage_fingerprints,
    })
}

/// Build [`ManifestInputs`] directly from already-read open-time bytes so
/// `EngineCache` computes hashes and lineage fingerprints without rescanning
/// disk. Paths must be slash-delimited and relative to `data_dir`
/// (`products/<file>.toml`, `tables/<subdir>/<file>.csv`,
/// `assumptions/use-cases/<file>.toml`).
pub fn build_manifest_inputs_from_bytes(
    product_files: &[(String, &[u8])],
    table_files: &[(String, &[u8])],
    assumption_files: &[(String, &[u8])],
) -> ActuarialResult<ManifestInputs> {
    let mut sorted_products: Vec<&(String, &[u8])> = product_files.iter().collect();
    sorted_products.sort_by(|a, b| a.0.cmp(&b.0));

    let mut parsed_products = Vec::new();
    let mut product_hashes = BTreeMap::new();
    for (rel_path, bytes) in sorted_products {
        if !rel_path.ends_with(".toml") {
            continue;
        }
        let product_file_name = rel_path
            .rsplit('/')
            .next()
            .unwrap_or(rel_path.as_str())
            .to_string();
        let text = std::str::from_utf8(bytes).map_err(|e| {
            ActuarialError::Validation(format!("Failed to load product config '{rel_path}': {e}"))
        })?;
        let config = ProductConfigFile::from_toml(text).map_err(|e| {
            ActuarialError::Validation(format!("Failed to load product config '{rel_path}': {e}"))
        })?;
        product_hashes.insert(config.product.product_id.clone(), sha256_hex(bytes));
        parsed_products.push((product_file_name, config));
    }

    let mut sorted_tables: Vec<&(String, &[u8])> = table_files.iter().collect();
    sorted_tables.sort_by(|a, b| a.0.cmp(&b.0));

    let mut rate_table_hashes = BTreeMap::new();
    let mut table_name_to_hash: BTreeMap<String, String> = BTreeMap::new();
    for (rel_path, bytes) in sorted_tables {
        // Match `build_manifest_inputs`: only direct `tables/<subdir>/<file>.csv` entries.
        if !rel_path.starts_with("tables/")
            || !rel_path.ends_with(".csv")
            || rel_path.split('/').count() != 3
        {
            continue;
        }
        let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path.as_str());
        let table_name = file_name
            .strip_suffix(".csv")
            .unwrap_or(file_name)
            .to_string();
        let hash = sha256_hex(bytes);
        rate_table_hashes.insert(rel_path.clone(), hash.clone());
        table_name_to_hash.insert(table_name, hash);
    }

    let mut sorted_assumptions: Vec<&(String, &[u8])> = assumption_files.iter().collect();
    sorted_assumptions.sort_by(|a, b| a.0.cmp(&b.0));

    let mut by_id: HashMap<String, (AssumptionBundle, String)> = HashMap::new();
    for (rel_path, bytes) in sorted_assumptions {
        if !rel_path.starts_with("assumptions/use-cases/")
            || !rel_path.ends_with(".toml")
            || rel_path.split('/').count() != 3
        {
            continue;
        }
        let text = std::str::from_utf8(bytes).map_err(|e| {
            ActuarialError::Validation(format!(
                "Failed to load assumption bundle '{rel_path}': {e}"
            ))
        })?;
        let bundle = AssumptionBundle::from_toml(text).map_err(|e| {
            ActuarialError::Validation(format!(
                "Failed to load assumption bundle '{rel_path}': {e}"
            ))
        })?;
        by_id.insert(bundle.bundle_id.clone(), (bundle, sha256_hex(bytes)));
    }

    let mut assumption_hashes = BTreeMap::new();
    let mut lineage_fingerprints = BTreeMap::new();
    for (_product_file_name, config) in &parsed_products {
        let product_id = &config.product.product_id;
        for basis in &config.valuation_bases {
            if basis.is_binding_only() {
                continue;
            }
            let Some(set) = basis.assumption_set.as_ref() else {
                continue;
            };
            let Some((bundle, bundle_hash)) = by_id.get(set) else {
                tracing::warn!(
                    bundle_id = %set,
                    product = %product_id,
                    basis = %basis.name,
                    "build_manifest_inputs_from_bytes: assumption bundle not found; basis omitted"
                );
                continue;
            };
            assumption_hashes.insert(set.clone(), bundle_hash.clone());
            let base_hash = table_name_to_hash.get(&bundle.mortality.table);
            let lineage = build_lineage_for_bundle(
                product_id,
                &basis.name,
                bundle,
                base_hash.map(|s| s.as_str()),
            );
            let key = format!("{product_id}:{}", basis.name);
            lineage_fingerprints.insert(key, lineage.fingerprint().to_string());
        }
    }

    Ok(ManifestInputs {
        product_hashes,
        assumption_hashes,
        rate_table_hashes,
        lineage_fingerprints,
    })
}

/// Build a manifest-friendly reference for a resolved bundle id.
pub fn resolved_bundle_ref_from_registry(
    set_name: &str,
    issue_date: NaiveDate,
    registry: &crate::valuation_assumptions::ValuationAssumptionRegistry,
) -> Option<ResolvedBundleRef> {
    let b = registry.resolve_bundle(set_name, issue_date)?;
    Some(ResolvedBundleRef {
        bundle_id: b.bundle_id.clone(),
        effective_start: b.effective_start,
        effective_end: b.effective_end,
        source_path: b.source_path.as_ref().map(|p| p.display().to_string()),
        source_tag: b
            .source
            .map(BundleSourceTag::from)
            .unwrap_or(BundleSourceTag::Production),
        discount_mode: b.discount.mode_label(),
        earned_rate_mode: b
            .earned_rate
            .as_ref()
            .map(|e| e.mode_label())
            .unwrap_or_default(),
        outer_loop_source: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_adjustment_reference() {
        let adj = MortalityAdjustmentConfig {
            name: "Company Experience".to_string(),
            adj_type: AdjustmentTypeConfig::OverallFactor,
            value: Some(0.92),
            ranges: None,
            offsets: None,
            factors: None,
        };

        let comp = build_adjustment_reference(&adj);
        assert_eq!(comp.id, "adj:company_experience");
        assert_eq!(comp.name, "Company Experience");
        assert_eq!(
            comp.metadata.get("type"),
            Some(&"overall_factor".to_string())
        );
        assert_eq!(comp.metadata.get("value"), Some(&"0.92".to_string()));
    }

    #[test]
    fn test_build_lineage_from_parts_basic() {
        let adjustments = vec![MortalityAdjustmentConfig {
            name: "Margin".to_string(),
            adj_type: AdjustmentTypeConfig::OverallFactor,
            value: Some(1.05),
            ranges: None,
            offsets: None,
            factors: None,
        }];

        let lineage = build_lineage_from_parts(
            "ul_standard",
            "statutory",
            "2024_CSO_ANB",
            &adjustments,
            Default::default(),
            Some("abc123"),
        );

        assert_eq!(lineage.name, "ul_standard:statutory");
        assert!(lineage.base.is_some());
        let base = lineage.base.as_ref().unwrap();
        assert_eq!(base.metadata.get("file_hash"), Some(&"abc123".to_string()));
        assert_eq!(lineage.multiplicative_adjustments.len(), 1);

        // Fingerprint should be stable
        let fp1 = lineage.fingerprint();
        let fp2 = lineage.fingerprint();
        assert_eq!(fp1, fp2);
    }

    #[test]
    fn resolve_product_bundles_and_manifest_inputs_fail_on_malformed_tomls() {
        let base = std::env::temp_dir().join(format!(
            "rips_manifest_inputs_malformed_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);

        // Case 1: malformed assumption bundle TOML
        let dir1 = base.join("bad_bundle");
        std::fs::create_dir_all(dir1.join("assumptions/use-cases")).unwrap();
        std::fs::write(
            dir1.join("assumptions/use-cases/broken.toml"),
            "this is = [not valid toml",
        )
        .unwrap();
        let err1 = resolve_product_bundles(&dir1, &BTreeMap::new())
            .err()
            .expect("malformed bundle TOML must fail resolve_product_bundles");
        assert_matches!(err1, ActuarialError::Validation(_));
        let err1_manifest = build_manifest_inputs(&dir1)
            .expect_err("malformed bundle TOML must fail build_manifest_inputs");
        assert_matches!(err1_manifest, ActuarialError::Validation(_));

        // Case 2: malformed product config TOML
        let dir2 = base.join("bad_product");
        std::fs::create_dir_all(dir2.join("products")).unwrap();
        std::fs::write(
            dir2.join("products/broken.toml"),
            "this is = [not valid toml",
        )
        .unwrap();
        let err2 = resolve_product_bundles(&dir2, &BTreeMap::new())
            .err()
            .expect("malformed product TOML must fail resolve_product_bundles");
        assert_matches!(err2, ActuarialError::Validation(_));
        let err2_manifest = build_manifest_inputs(&dir2)
            .expect_err("malformed product TOML must fail build_manifest_inputs");
        assert_matches!(err2_manifest, ActuarialError::Validation(_));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn build_manifest_inputs_from_bytes_matches_disk_scan() {
        let data_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../starter/data");
        let expected = build_manifest_inputs(&data_dir).expect("disk manifest inputs");

        let mut product_files = Vec::new();
        let mut p_entries: Vec<_> = std::fs::read_dir(data_dir.join("products"))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        p_entries.sort_by_key(|e| e.file_name());
        for entry in p_entries {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "toml") {
                let rel = format!("products/{}", entry.file_name().to_string_lossy());
                product_files.push((rel, std::fs::read(&path).unwrap()));
            }
        }

        let mut table_files = Vec::new();
        fn walk_dir(base: &Path, dir: &Path, prefix: &str, out: &mut Vec<(String, Vec<u8>)>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(Result::unwrap)
                .collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let path = entry.path();
                if path.is_dir() {
                    walk_dir(base, &path, prefix, out);
                } else {
                    let rel = path
                        .strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push((format!("{prefix}/{rel}"), std::fs::read(&path).unwrap()));
                }
            }
        }
        walk_dir(
            &data_dir.join("tables"),
            &data_dir.join("tables"),
            "tables",
            &mut table_files,
        );

        let mut assumption_files = Vec::new();
        walk_dir(
            &data_dir.join("assumptions"),
            &data_dir.join("assumptions"),
            "assumptions",
            &mut assumption_files,
        );

        let p_refs: Vec<(String, &[u8])> = product_files
            .iter()
            .map(|(p, b)| (p.clone(), b.as_slice()))
            .collect();
        let t_refs: Vec<(String, &[u8])> = table_files
            .iter()
            .map(|(p, b)| (p.clone(), b.as_slice()))
            .collect();
        let a_refs: Vec<(String, &[u8])> = assumption_files
            .iter()
            .map(|(p, b)| (p.clone(), b.as_slice()))
            .collect();

        let actual =
            build_manifest_inputs_from_bytes(&p_refs, &t_refs, &a_refs).expect("byte manifest");

        assert_eq!(actual.product_hashes, expected.product_hashes);
        assert_eq!(actual.assumption_hashes, expected.assumption_hashes);
        assert_eq!(actual.rate_table_hashes, expected.rate_table_hashes);
        assert_eq!(actual.lineage_fingerprints, expected.lineage_fingerprints);
    }
}
