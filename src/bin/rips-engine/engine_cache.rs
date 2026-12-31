//! Cross-job static asset cache for `rips-engine` (`perf/warm-engine-table-cache`).
//!
//! Avoids reloading rate tables (`data/tables/`), valuation assumption bundles
//! (`data/assumptions/` + `data/assumption-components/`), valuation methods
//! (`RIPS_METHODS_DIR` or `data/valuation-methods/`), resolved/prebaked
//! mortality & lapse curves, and manifest input hashes across repeated jobs
//! targeting the same `--data-dir`.
//!
//! Used once for single-shot CLI runs and persisted across jobs inside
//! `rips-engine serve-jobs`. Uses a SHA-256 content digest over every file in the
//! watched directories (plus resolved `method_library_dir_for` and sibling
//! `../config/product_mappings.toml`) so even same-size edits with preserved
//! timestamps invalidate the cache cleanly. Captures `ManifestInputs` alongside
//! the loaded tables in Stage 1 so mid-job edits cannot desync provenance from
//! execution data.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use actuarial_math::common::manifest::ManifestInputs;
use actuarial_math::common::{ArtifactRole, RateTableRegistry, Sha256Hasher};
use anyhow::anyhow;
use flexible_engine::assumptions::AssumptionResolver;
use flexible_engine::valuation_assumptions::ValuationAssumptionRegistry;
use flexible_engine::valuation_method::{
    ValuationMethodLibrary, load_method_library_for_with_bytes,
    load_method_library_strict_in_dir_with_bytes, method_library_dir_for,
};

use insurance_core::ChartOfAccounts;

use crate::alm_setup::load_valuation_assumption_registry_with_bytes;

const WATCHED_SUBDIRS: &[&str] = &[
    "tables",
    "assumptions",
    "assumptions-local",
    "assumption-components",
    "valuation-methods",
    "products",
];

/// Open-time snapshot of a static asset file for content-addressed replay pinning.
#[derive(Debug, Clone)]
pub(crate) struct RecordedStaticBlob {
    pub artifact_id: String,
    pub role: ArtifactRole,
    pub logical_path: String,
    pub bytes: Arc<[u8]>,
}

/// Indexed open-time catalog of static valuation files so replay capture pins
/// only dependencies reachable by the current run without rescanning disk (`#856`).
#[derive(Debug, Default)]
pub(crate) struct StaticReplayCatalog {
    pub products_by_id: BTreeMap<String, RecordedStaticBlob>,
    pub assumptions_by_id: BTreeMap<String, Vec<RecordedStaticBlob>>,
    pub components_by_key: BTreeMap<(String, String), RecordedStaticBlob>,
    pub method_files: Vec<RecordedStaticBlob>,
    pub methods_by_name: BTreeMap<String, usize>,
    pub tables_by_name: BTreeMap<String, Vec<RecordedStaticBlob>>,
}

impl StaticReplayCatalog {
    #[cfg(test)]
    pub(crate) fn all_blobs(&self) -> Vec<&RecordedStaticBlob> {
        let mut out = Vec::new();
        out.extend(self.products_by_id.values());
        for blobs in self.assumptions_by_id.values() {
            out.extend(blobs.iter());
        }
        out.extend(self.components_by_key.values());
        out.extend(self.method_files.iter());
        for blobs in self.tables_by_name.values() {
            out.extend(blobs.iter());
        }
        out
    }
}

pub(crate) type ProductFileSnapshot = BTreeMap<String, (PathBuf, Vec<u8>)>;

struct CachedDataDir {
    canonical_dir: PathBuf,
    fingerprint: [u8; 32],
    registry: Arc<RateTableRegistry>,
    assumption_registry: Arc<ValuationAssumptionRegistry>,
    method_library: Arc<ValuationMethodLibrary>,
    manifest_inputs: Result<Arc<ManifestInputs>, String>,
    product_files: Arc<ProductFileSnapshot>,
    static_replay_catalog: Arc<StaticReplayCatalog>,
    resolver: AssumptionResolver,
}

/// Stage-1 static asset discovery and load counters (`#856`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct StaticAssetLoadMetrics {
    pub cache_hit: bool,
    pub files_visited: u64,
    pub bytes_read: u64,
    pub wall_ms: u64,
}

/// Static asset bundle returned by [`EngineCache::get_or_load`].
pub(crate) struct LoadedStaticAssets {
    pub registry: Arc<RateTableRegistry>,
    pub assumption_registry: Arc<ValuationAssumptionRegistry>,
    pub method_library: Arc<ValuationMethodLibrary>,
    pub manifest_inputs: Result<Arc<ManifestInputs>, String>,
    pub product_files: Arc<ProductFileSnapshot>,
    pub static_replay_catalog: Arc<StaticReplayCatalog>,
    pub cache_hit: bool,
    pub load_metrics: StaticAssetLoadMetrics,
}

/// Process-lifetime cache of immutable data-directory tables, assumptions,
/// methods, resolved prebaked tables, and manifest hashes.
pub(crate) struct EngineCache {
    entry: Option<CachedDataDir>,
    chart: Arc<ChartOfAccounts>,
    /// When `true` (one-shot CLI commands), skip SHA-256 directory
    /// fingerprinting because the cache will never be queried a second time.
    single_shot: bool,
    /// When `true` (isolated replay workspace), load valuation methods strictly
    /// from `<data_dir>/valuation-methods/` without consulting `RIPS_METHODS_DIR`
    /// or CWD fallbacks (`#856`).
    isolated_replay: bool,
    hits: u64,
    misses: u64,
    last_hit: bool,
}

impl Default for EngineCache {
    fn default() -> Self {
        Self::new()
    }
}

impl EngineCache {
    pub(crate) fn new() -> Self {
        Self {
            entry: None,
            chart: Arc::new(ChartOfAccounts::from_standard_accounts()),
            single_shot: false,
            isolated_replay: false,
            hits: 0,
            misses: 0,
            last_hit: false,
        }
    }

    /// Create a cache for a single-shot CLI run that skips directory
    /// fingerprinting on the initial load while still sharing the
    /// `AssumptionResolver` and `ChartOfAccounts` across stages.
    pub(crate) fn new_single_shot() -> Self {
        Self {
            single_shot: true,
            ..Self::new()
        }
    }

    /// Create a single-shot cache for isolated replay execution that resolves
    /// valuation methods strictly inside `<data_dir>/valuation-methods/` (`#856`).
    pub(crate) fn new_isolated_replay() -> Self {
        Self {
            single_shot: true,
            isolated_replay: true,
            ..Self::new()
        }
    }

    pub(crate) fn chart(&self) -> Arc<ChartOfAccounts> {
        Arc::clone(&self.chart)
    }

    pub(crate) fn reset_last_hit(&mut self) {
        self.last_hit = false;
    }

    pub(crate) fn last_hit(&self) -> bool {
        self.last_hit
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> (u64, u64) {
        (self.hits, self.misses)
    }

    /// Return cached registries, method library, and Stage-1 `ManifestInputs`
    /// snapshot for `data_dir`, reloading from disk only when `data_dir` or its
    /// watched-directory SHA-256 content fingerprint changes.
    pub(crate) fn get_or_load(&mut self, data_dir: &Path) -> anyhow::Result<LoadedStaticAssets> {
        let load_start = std::time::Instant::now();
        let canonical = canonical_or_owned(data_dir);
        let (fingerprint, fp_files, fp_bytes) = if self.single_shot {
            ([0u8; 32], 0, 0)
        } else {
            compute_data_dir_fingerprint(&canonical)
        };

        if !self.single_shot
            && let Some(cached) = self.entry.as_ref()
            && cached.canonical_dir == canonical
            && cached.fingerprint == fingerprint
        {
            self.hits += 1;
            self.last_hit = true;
            let load_metrics = StaticAssetLoadMetrics {
                cache_hit: true,
                files_visited: fp_files,
                bytes_read: fp_bytes,
                wall_ms: load_start.elapsed().as_millis() as u64,
            };
            return Ok(LoadedStaticAssets {
                registry: Arc::clone(&cached.registry),
                assumption_registry: Arc::clone(&cached.assumption_registry),
                method_library: Arc::clone(&cached.method_library),
                manifest_inputs: cached.manifest_inputs.clone(),
                product_files: Arc::clone(&cached.product_files),
                static_replay_catalog: Arc::clone(&cached.static_replay_catalog),
                cache_hit: true,
                load_metrics,
            });
        }

        let tables_dir = data_dir.join("tables");
        let (raw_registry, read_table_files) =
            RateTableRegistry::from_directory_with_bytes(&tables_dir)
                .map_err(|e| anyhow!("Failed to load rate tables: {}", e))?;
        let registry = Arc::new(raw_registry);

        let (raw_assumption_registry, component_files, assumption_files) =
            load_valuation_assumption_registry_with_bytes(data_dir).map_err(|e| anyhow!("{e}"))?;
        let assumption_registry = Arc::new(raw_assumption_registry);
        let resolver = AssumptionResolver::with_shared_registry(Arc::clone(&assumption_registry));

        let (raw_method_library, resolved_methods_dir, method_files) = if self.isolated_replay {
            load_method_library_strict_in_dir_with_bytes(data_dir)
        } else {
            load_method_library_for_with_bytes(data_dir)
        }
        .map_err(|e| anyhow!("Failed to load valuation-method library: {}", e))?;
        let method_library = Arc::new(raw_method_library);

        // Read every `products/*.toml` file once at open time so product loading,
        // reinsurance catalog validation, ManifestInputs, and replay capture all
        // consume the exact same bytes without rescanning disk.
        let product_files = Arc::new(read_product_toml_files(data_dir)?);
        let loaded_files = (read_table_files.len()
            + component_files.len()
            + assumption_files.len()
            + method_files.len()
            + product_files.len()) as u64;
        let loaded_bytes: u64 = read_table_files
            .iter()
            .map(|f| f.bytes.len() as u64)
            .sum::<u64>()
            + component_files
                .iter()
                .map(|c| c.bytes.len() as u64)
                .sum::<u64>()
            + assumption_files
                .iter()
                .map(|a| a.bytes.len() as u64)
                .sum::<u64>()
            + method_files
                .iter()
                .map(|m| m.bytes.len() as u64)
                .sum::<u64>()
            + product_files
                .values()
                .map(|(_, b)| b.len() as u64)
                .sum::<u64>();

        let assumptions_dir = data_dir.join("assumptions");
        let assumptions_local_dir = data_dir.join("assumptions-local");
        let components_dir = data_dir.join("assumption-components");

        let manifest_products: Vec<(String, &[u8])> = product_files
            .iter()
            .map(|(file_name, (_, bytes))| (format!("products/{file_name}"), bytes.as_slice()))
            .collect();
        let manifest_tables: Vec<(String, &[u8])> = read_table_files
            .iter()
            .filter_map(|f| {
                rel_slash_path(&f.path, &tables_dir)
                    .map(|rel| (format!("tables/{rel}"), f.bytes.as_slice()))
            })
            .collect();
        let manifest_assumptions: Vec<(String, &[u8])> = assumption_files
            .iter()
            .filter_map(|a| {
                rel_slash_path(&a.path, &assumptions_dir)
                    .map(|rel| (format!("assumptions/{rel}"), a.bytes.as_slice()))
            })
            .collect();

        let manifest_inputs = flexible_engine::manifest_inputs::build_manifest_inputs_from_bytes(
            &manifest_products,
            &manifest_tables,
            &manifest_assumptions,
        )
        .map(Arc::new)
        .map_err(|e| e.to_string());

        let mut static_catalog = StaticReplayCatalog::default();
        for (file_name, (_, bytes)) in product_files.iter() {
            let lp = format!("products/{file_name}");
            let pid = file_name
                .strip_suffix(".toml")
                .unwrap_or(file_name.as_str())
                .to_string();
            static_catalog.products_by_id.insert(
                pid,
                RecordedStaticBlob {
                    artifact_id: lp.clone(),
                    role: ArtifactRole::ProductDefinition,
                    logical_path: lp,
                    bytes: Arc::from(bytes.as_slice()),
                },
            );
        }
        for a in assumption_files {
            let lp = if let Some(rel) = rel_slash_path(&a.path, &assumptions_dir) {
                format!("assumptions/{rel}")
            } else if let Some(rel) = rel_slash_path(&a.path, &assumptions_local_dir) {
                format!("assumptions-local/{rel}")
            } else {
                continue;
            };
            static_catalog
                .assumptions_by_id
                .entry(a.bundle_id)
                .or_default()
                .push(RecordedStaticBlob {
                    artifact_id: lp.clone(),
                    role: ArtifactRole::AssumptionBundle,
                    logical_path: lp,
                    bytes: Arc::from(a.bytes),
                });
        }
        for c in component_files {
            if let Some(rel) = rel_slash_path(&c.path, &components_dir) {
                let lp = format!("assumption-components/{rel}");
                static_catalog.components_by_key.insert(
                    (c.category.to_string(), c.name),
                    RecordedStaticBlob {
                        artifact_id: lp.clone(),
                        role: ArtifactRole::AssumptionComponent,
                        logical_path: lp,
                        bytes: Arc::from(c.bytes),
                    },
                );
            }
        }
        if let Some(ref mdir) = resolved_methods_dir {
            for m in method_files {
                if let Some(rel) = rel_slash_path(&m.path, mdir) {
                    let lp = format!("valuation-methods/{rel}");
                    let idx = static_catalog.method_files.len();
                    static_catalog.method_files.push(RecordedStaticBlob {
                        artifact_id: lp.clone(),
                        role: ArtifactRole::ValuationMethod,
                        logical_path: lp,
                        bytes: Arc::from(m.bytes),
                    });
                    for mname in m.method_names {
                        static_catalog.methods_by_name.insert(mname, idx);
                    }
                }
            }
        }
        for f in read_table_files {
            if !f.loaded {
                continue;
            }
            let Some(table_name) = f.table_name else {
                continue;
            };
            if let Some(rel) = rel_slash_path(&f.path, &tables_dir) {
                let lp = format!("tables/{rel}");
                static_catalog
                    .tables_by_name
                    .entry(table_name)
                    .or_default()
                    .push(RecordedStaticBlob {
                        artifact_id: lp.clone(),
                        role: ArtifactRole::RateTable,
                        logical_path: lp,
                        bytes: Arc::from(f.bytes),
                    });
            }
        }
        let static_replay_catalog = Arc::new(static_catalog);
        let load_metrics = StaticAssetLoadMetrics {
            cache_hit: false,
            files_visited: fp_files + loaded_files,
            bytes_read: fp_bytes + loaded_bytes,
            wall_ms: load_start.elapsed().as_millis() as u64,
        };

        let result = LoadedStaticAssets {
            registry: Arc::clone(&registry),
            assumption_registry: Arc::clone(&assumption_registry),
            method_library: Arc::clone(&method_library),
            manifest_inputs: manifest_inputs.clone(),
            product_files: Arc::clone(&product_files),
            static_replay_catalog: Arc::clone(&static_replay_catalog),
            cache_hit: false,
            load_metrics,
        };

        self.entry = Some(CachedDataDir {
            canonical_dir: canonical,
            fingerprint,
            registry,
            assumption_registry,
            method_library,
            manifest_inputs,
            product_files,
            static_replay_catalog,
            resolver,
        });
        self.misses += 1;
        self.last_hit = false;

        Ok(result)
    }

    /// Mutable reference to the cached [`AssumptionResolver`] for the active
    /// `data_dir` entry (populated after [`Self::get_or_load`]).
    pub(crate) fn resolver_mut(&mut self) -> Option<&mut AssumptionResolver> {
        self.entry.as_mut().map(|e| &mut e.resolver)
    }
}

fn rel_slash_path(path: &Path, base: &Path) -> Option<String> {
    path.strip_prefix(base)
        .ok()
        .map(|r| r.to_string_lossy().replace('\\', "/"))
}

fn read_product_toml_files(data_dir: &Path) -> anyhow::Result<ProductFileSnapshot> {
    let mut out = ProductFileSnapshot::new();
    let products_dir = data_dir.join("products");
    if !products_dir.is_dir() {
        return Ok(out);
    }
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&products_dir)
        .map_err(|e| anyhow!("Failed to read products directory {:?}: {e}", products_dir))?
    {
        let entry = entry.map_err(|e| {
            anyhow!(
                "Failed to read entry in products directory {:?}: {e}",
                products_dir
            )
        })?;
        entries.push(entry);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "toml") {
            let file_name = entry.file_name().to_string_lossy().to_string();
            let bytes = std::fs::read(&path)
                .map_err(|e| anyhow!("Failed to read product TOML {:?}: {e}", path))?;
            out.insert(file_name, (path, bytes));
        }
    }
    Ok(out)
}

fn canonical_or_owned(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Deterministic SHA-256 content digest over sorted `(logical_rel_path, bytes)`
/// entries across static table, assumption, method (both `<data_dir>/valuation-methods`
/// and resolved `method_library_dir_for(data_dir)` such as `RIPS_METHODS_DIR`), and
/// product directories plus sibling `../config/product_mappings.toml` (when present).
pub(crate) fn compute_data_dir_fingerprint(data_dir: &Path) -> ([u8; 32], u64, u64) {
    let resolved_methods = method_library_dir_for(data_dir);
    compute_data_dir_fingerprint_with_methods(data_dir, resolved_methods.as_deref())
}

fn compute_data_dir_fingerprint_with_methods(
    data_dir: &Path,
    resolved_methods_dir: Option<&Path>,
) -> ([u8; 32], u64, u64) {
    let mut records: Vec<(String, PathBuf)> = Vec::new();
    for subdir in WATCHED_SUBDIRS {
        let root = data_dir.join(subdir);
        if root.is_dir() {
            collect_file_paths(&root, &root, subdir, &mut records);
        }
    }
    if let Some(methods_dir) = resolved_methods_dir
        && methods_dir.is_dir()
    {
        let canonical_default = canonical_or_owned(&data_dir.join("valuation-methods"));
        let canonical_resolved = canonical_or_owned(methods_dir);
        if canonical_resolved != canonical_default {
            collect_file_paths(
                methods_dir,
                methods_dir,
                "resolved-valuation-methods",
                &mut records,
            );
        }
    }
    if let Some(parent) = data_dir.parent() {
        let mappings = parent.join("config/product_mappings.toml");
        if mappings.is_file() {
            records.push(("../config/product_mappings.toml".to_string(), mappings));
        }
    }

    records.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256Hasher::new();
    let mut files_visited = 0u64;
    let mut bytes_read = 0u64;
    for (rel_path, abs_path) in records {
        files_visited += 1;
        hasher.update(rel_path.as_bytes());
        hasher.update(b"\0");
        match std::fs::File::open(&abs_path) {
            Ok(mut f) => {
                let len = hasher.update_reader(&mut f).unwrap_or(0);
                bytes_read += len;
                hasher.update(&len.to_le_bytes());
            }
            Err(_) => {
                hasher.update(&u64::MAX.to_le_bytes());
            }
        }
    }
    (hasher.finalize(), files_visited, bytes_read)
}

fn collect_file_paths(dir: &Path, root: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_file_paths(&path, root, prefix, out);
        } else if path.is_file() {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let key = format!("{prefix}/{}", rel.to_string_lossy().replace('\\', "/"));
            out.push((key, path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_minimal_data_dir(root: &Path) {
        std::fs::create_dir_all(root.join("tables/mortality")).unwrap();
        std::fs::create_dir_all(root.join("assumptions/use-cases")).unwrap();
        std::fs::create_dir_all(root.join("assumption-components")).unwrap();
        std::fs::create_dir_all(root.join("valuation-methods")).unwrap();
        std::fs::create_dir_all(root.join("products")).unwrap();
        std::fs::write(
            root.join("tables/mortality/mort_test.csv"),
            "Issue_Age,Duration,Rate\n30,1,0.001\n",
        )
        .unwrap();
    }

    #[test]
    fn engine_cache_hits_on_unchanged_dir_and_invalidates_on_edit() {
        let dir = tempfile::tempdir().expect("tempdir");
        create_minimal_data_dir(dir.path());

        let mut cache = EngineCache::new();
        let first = cache.get_or_load(dir.path()).expect("first load");
        assert!(!first.cache_hit);
        assert!(!cache.last_hit());
        assert_eq!(cache.stats(), (0, 1));
        assert!(!first.load_metrics.cache_hit);
        assert!(first.load_metrics.files_visited > 0);
        assert!(first.load_metrics.bytes_read > 0);

        let second = cache.get_or_load(dir.path()).expect("second load");
        assert!(second.cache_hit);
        assert!(cache.last_hit());
        assert!(second.load_metrics.cache_hit);
        assert!(second.load_metrics.files_visited > 0);
        assert!(second.load_metrics.bytes_read > 0);
        assert!(Arc::ptr_eq(&first.registry, &second.registry));
        assert!(Arc::ptr_eq(
            &first.assumption_registry,
            &second.assumption_registry
        ));
        assert!(Arc::ptr_eq(&first.method_library, &second.method_library));
        assert_eq!(cache.stats(), (1, 1));

        // Same-byte-length edit with preserved mtime must STILL invalidate (SHA-256 content hash).
        let csv_path = dir.path().join("tables/mortality/mort_test.csv");
        let orig_mtime = std::fs::metadata(&csv_path).unwrap().modified().unwrap();
        std::fs::write(&csv_path, "Issue_Age,Duration,Rate\n30,1,0.009\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&csv_path)
            .unwrap()
            .set_modified(orig_mtime)
            .unwrap();

        let third = cache.get_or_load(dir.path()).expect("third load");
        assert!(!third.cache_hit);
        assert!(!cache.last_hit());
        assert!(!third.load_metrics.cache_hit);
        assert!(third.load_metrics.files_visited > 0);
        assert!(third.load_metrics.bytes_read > 0);
        assert!(!Arc::ptr_eq(&first.registry, &third.registry));
        assert_eq!(cache.stats(), (1, 2));
    }

    #[test]
    fn fingerprint_watches_external_methods_dir() {
        let data = tempfile::tempdir().expect("data");
        create_minimal_data_dir(data.path());
        let ext_methods = tempfile::tempdir().expect("ext_methods");
        std::fs::write(ext_methods.path().join("library.toml"), "[[methods]]\n").unwrap();

        let (fp1, f1, b1) =
            compute_data_dir_fingerprint_with_methods(data.path(), Some(ext_methods.path()));
        std::fs::write(
            ext_methods.path().join("library.toml"),
            "[[methods]]\n# changed\n",
        )
        .unwrap();
        let (fp2, f2, b2) =
            compute_data_dir_fingerprint_with_methods(data.path(), Some(ext_methods.path()));
        assert_ne!(
            fp1, fp2,
            "external methods dir edits (e.g. RIPS_METHODS_DIR) must change fingerprint"
        );
        assert_eq!(f1, f2);
        assert!(b2 > b1);
    }

    #[test]
    fn mid_job_edit_does_not_mutate_stage1_manifest_inputs_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        create_minimal_data_dir(dir.path());

        let mut cache = EngineCache::new();
        let loaded = cache.get_or_load(dir.path()).expect("first load");
        let m1 = loaded
            .manifest_inputs
            .as_ref()
            .expect("manifest inputs")
            .clone();
        let hash_before = m1.rate_table_hashes.clone();

        // Simulate an assumption/table edit happening mid-job on disk.
        std::fs::write(
            dir.path().join("tables/mortality/mort_test.csv"),
            "Issue_Age,Duration,Rate\n30,1,0.009\n",
        )
        .unwrap();

        // Stage 4 reads the Stage 1 snapshot attached to LoadedStaticAssets.
        assert_eq!(m1.rate_table_hashes, hash_before);
        // The next job sees the updated directory and reloads.
        let next_job = cache.get_or_load(dir.path()).expect("next job load");
        assert!(!next_job.cache_hit);
        assert_ne!(
            next_job.manifest_inputs.as_ref().unwrap().rate_table_hashes,
            hash_before
        );
    }

    #[test]
    fn static_replay_blobs_stay_pinned_after_concurrent_replacement() {
        let dir = tempfile::tempdir().expect("tempdir");
        create_minimal_data_dir(dir.path());

        let prod_path = dir.path().join("products/p_test.toml");
        let prod_orig = b"[product]\nproduct_id = \"p_test\"\n";
        std::fs::write(&prod_path, prod_orig).unwrap();

        let method_path = dir.path().join("valuation-methods/library.toml");
        let method_orig = b"[[methods]]\nname = \"m\"\n[methods.recipe]\nreserve_formula = \"pv_benefits_minus_pv_premiums\"\nprojection_basis = \"guaranteed\"\n[methods.recipe.valuation_premium]\nkind = \"paid_up\"\n";
        std::fs::write(&method_path, method_orig).unwrap();

        let mort_path = dir.path().join("tables/mortality/mort_test.csv");
        let mort_orig = b"Issue_Age,Duration,Rate\n30,1,0.001\n";
        std::fs::write(&mort_path, mort_orig).unwrap();

        let comp_dir = dir.path().join("assumption-components/mortality");
        std::fs::create_dir_all(&comp_dir).unwrap();
        let comp_path = comp_dir.join("m_comp.toml");
        let comp_orig = b"name = \"m_comp\"\ntable = \"mort_test\"\n";
        std::fs::write(&comp_path, comp_orig).unwrap();

        let mut cache = EngineCache::new_single_shot();
        let loaded = cache.get_or_load(dir.path()).expect("load static assets");

        // Atomically overwrite every static file with invalid TOML / mutated CSV.
        for (target, replacement) in [
            (&prod_path, b"not = [valid toml".as_slice()),
            (&method_path, b"not = [valid toml".as_slice()),
            (&comp_path, b"not = [valid toml".as_slice()),
            (
                &mort_path,
                b"Issue_Age,Duration,Rate\n30,1,0.999\n".as_slice(),
            ),
        ] {
            let tmp = target.with_extension("tmp");
            std::fs::write(&tmp, replacement).unwrap();
            std::fs::rename(&tmp, target).unwrap();
        }

        let all_blobs = loaded.static_replay_catalog.all_blobs();
        let find_blob = |lp: &str| {
            all_blobs
                .iter()
                .find(|b| b.logical_path == lp)
                .unwrap_or_else(|| panic!("missing static blob {lp}"))
                .bytes
                .as_ref()
        };
        assert_eq!(find_blob("products/p_test.toml"), prod_orig);
        assert_eq!(find_blob("valuation-methods/library.toml"), method_orig);
        assert_eq!(
            find_blob("assumption-components/mortality/m_comp.toml"),
            comp_orig
        );
        assert_eq!(find_blob("tables/mortality/mort_test.csv"), mort_orig);
        assert_eq!(loaded.product_files["p_test.toml"].1.as_slice(), prod_orig);
    }
}
